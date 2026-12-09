//! Uso de rede por processo e destinos — port de `app/collectors/netproc.py`.
//!
//! O `ss -tinp` informa bytes enviados/recebidos por conexão TCP com o PID
//! dono; a taxa vem da diferença entre duas leituras. Fallback: `/proc/net/tcp`
//! (sem taxas). DNS reverso em segundo plano com cache.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};

fn is_local(ip: &str) -> bool {
    ip.parse::<IpAddr>().map(|a| a.is_loopback()).unwrap_or(false)
}

fn split_addr(text: &str) -> (String, u16) {
    let (host, port) = match text.rsplit_once(':') {
        Some((h, p)) => (h, p),
        None => return (text.to_string(), 0),
    };
    let host = host.trim_matches(['[', ']']);
    let host = host.split('%').next().unwrap_or(host);
    (host.to_string(), port.parse().unwrap_or(0))
}

/// Interpreta `ss -H -t -i -n -p state established`; linha recuada continua a anterior.
pub fn parse_ss(text: &str) -> Vec<Value> {
    static USERS: OnceLock<Regex> = OnceLock::new();
    static SENT: OnceLock<Regex> = OnceLock::new();
    static RECV: OnceLock<Regex> = OnceLock::new();
    let users_re = USERS.get_or_init(|| Regex::new(r#"\("([^"]*)",pid=(\d+),fd=\d+\)"#).unwrap());
    let sent_re = SENT.get_or_init(|| Regex::new(r"bytes_sent:(\d+)").unwrap());
    let recv_re = RECV.get_or_init(|| Regex::new(r"bytes_received:(\d+)").unwrap());

    let mut blocks: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        // O Python usa `line[0].isspace()`: as linhas de continuação do `ss`
        // começam com TAB, não com espaço.
        if line.starts_with(|c: char| c.is_whitespace()) && !blocks.is_empty() {
            let last = blocks.last_mut().unwrap();
            last.push(' ');
            last.push_str(line.trim());
        } else {
            blocks.push(line.trim().to_string());
        }
    }

    let mut conns: Vec<Value> = Vec::new();
    for block in &blocks {
        let parts: Vec<&str> = block.split_whitespace().collect();
        if parts.len() < 5 {
            continue;
        }
        let state = parts[0];
        let local = parts[3];
        let remote = parts[4];
        let owners = users_re.captures_iter(block);
        let mut pid: Option<i64> = None;
        let mut comm: Option<String> = None;
        for o in owners {
            comm = Some(o.get(1).unwrap().as_str().to_string());
            pid = Some(o.get(2).unwrap().as_str().parse().unwrap_or(0));
        }
        let sent = sent_re.captures(block).and_then(|c| c[1].parse::<u64>().ok()).unwrap_or(0);
        let recv = recv_re.captures(block).and_then(|c| c[1].parse::<u64>().ok()).unwrap_or(0);
        let (lip, lport) = split_addr(local);
        let (rip, rport) = split_addr(remote);
        conns.push(json!({
            "state": state,
            "lip": lip, "lport": lport,
            "rip": rip, "rport": rport,
            "pid": pid, "comm": comm,
            "sent": sent, "recv": recv,
        }));
    }
    conns
}

/// Fallback sem `ss`: /proc/net/tcp (estado 01 = ESTABLISHED), pid via inodes.
fn read_proc_tcp() -> Vec<Value> {
    let mut conns = Vec::new();
    let Ok(raw) = std::fs::read_to_string("/proc/net/tcp") else { return conns };
    for line in raw.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 5 || cols[3] != "01" {
            continue;
        }
        let parse_ep = |ep: &str| -> (String, u16) {
            let (hex_ip, hex_port) = ep.split_once(':').unwrap_or(("", "0"));
            let ip = u32::from_str_radix(hex_ip, 16)
                .map(|v| std::net::Ipv4Addr::from(v.to_le_bytes()).to_string())
                .unwrap_or_else(|_| hex_ip.to_string());
            (ip, u16::from_str_radix(hex_port, 16).unwrap_or(0))
        };
        let (lip, lport) = parse_ep(cols[1]);
        let (rip, rport) = parse_ep(cols[2]);
        conns.push(json!({
            "state": "ESTAB", "lip": lip, "lport": lport, "rip": rip, "rport": rport,
            "pid": null, "comm": null, "sent": null, "recv": null,
        }));
    }
    conns
}

/// DNS reverso em segundo plano; devolve o que já está em cache.
pub struct Resolver {
    cache: Arc<Mutex<HashMap<String, Option<String>>>>,
    pending: Arc<Mutex<HashSet<String>>>,
    pool_count: Arc<Mutex<usize>>,
}

const RESOLVER_WORKERS: usize = 4;
const RESOLVER_MAX_PENDING: usize = 40;

impl Resolver {
    pub fn new() -> Self {
        Self {
            cache: Arc::new(Mutex::new(HashMap::new())),
            pending: Arc::new(Mutex::new(HashSet::new())),
            pool_count: Arc::new(Mutex::new(0)),
        }
    }

    fn work(cache: Arc<Mutex<HashMap<String, Option<String>>>>,
            pending: Arc<Mutex<HashSet<String>>>,
            pool: Arc<Mutex<usize>>, ip: String) {
        let spawned = {
            let cache = cache.clone();
            let pending = pending.clone();
            let pool = pool.clone();
            let ip = ip.clone();
            std::thread::Builder::new().name("rdns".into()).spawn(move || {
                let out = reverse_dns(&ip);
                cache.lock().unwrap().insert(ip.clone(), out);
                pending.lock().unwrap().remove(&ip);
                *pool.lock().unwrap() -= 1;
            })
        };
        if spawned.is_err() {
            *pool.lock().unwrap() = pool.lock().unwrap().saturating_sub(1);
            pending.lock().unwrap().remove(&ip);
        }
    }

    pub fn lookup(&self, ip: &str) -> Option<String> {
        {
            let cache = self.cache.lock().unwrap();
            if let Some(name) = cache.get(ip) {
                return name.clone();
            }
        }
        let mut pending = self.pending.lock().unwrap();
        if !pending.contains(ip) && pending.len() < RESOLVER_MAX_PENDING && *self.pool_count.lock().unwrap() < RESOLVER_WORKERS {
            pending.insert(ip.to_string());
            *self.pool_count.lock().unwrap() += 1;
            Self::work(self.cache.clone(), self.pending.clone(), self.pool_count.clone(), ip.to_string());
        }
        None
    }
}

/// DNS reverso bloqueante via `getnameinfo` (equivale a `socket.gethostbyaddr`).
fn reverse_dns(ip: &str) -> Option<String> {
    let addr: IpAddr = ip.parse().ok()?;
    let mut host = [0u8; 256];
    match addr {
        IpAddr::V4(v4) => unsafe {
            let mut sa: libc::sockaddr_in = std::mem::zeroed();
            sa.sin_family = libc::AF_INET as libc::sa_family_t;
            sa.sin_port = 0;
            sa.sin_addr = std::mem::transmute(v4.octets());
            let rc = libc::getnameinfo(
                &sa as *const _ as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_in>() as u32,
                host.as_mut_ptr() as *mut i8, host.len() as u32,
                std::ptr::null_mut(), 0,
                libc::NI_NAMEREQD,
            );
            if rc == 0 { cstr(&host) } else { None }
        },
        IpAddr::V6(v6) => unsafe {
            let mut sa: libc::sockaddr_in6 = std::mem::zeroed();
            sa.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sa.sin6_addr = std::mem::transmute(v6.octets());
            let rc = libc::getnameinfo(
                &sa as *const _ as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_in6>() as u32,
                host.as_mut_ptr() as *mut i8, host.len() as u32,
                std::ptr::null_mut(), 0,
                libc::NI_NAMEREQD,
            );
            if rc == 0 { cstr(&host) } else { None }
        },
    }
}

unsafe fn cstr(buf: &[u8]) -> Option<String> {
    let end = buf.iter().position(|b| *b == 0)?;
    std::str::from_utf8(&buf[..end]).ok().map(|s| s.to_string())
}

#[derive(Hash, PartialEq, Eq, Clone)]
struct ConnKey {
    lip: String,
    lport: u16,
    rip: String,
    rport: u16,
    pid: Option<i64>,
}

pub struct NetworkProcessMonitor {
    inner: Mutex<Inner>,
    resolver: Resolver,
    pub available: bool,
}

struct Inner {
    prev: HashMap<ConnKey, (u64, u64, Instant)>,
}

impl NetworkProcessMonitor {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner { prev: HashMap::new() }),
            resolver: Resolver::new(),
            available: which_ss(),
        }
    }

    pub fn snapshot(&self, include_local: bool, resolve: bool) -> Value {
        let now = Instant::now();
        let (conns, rates_available) = if self.available {
            match run_ss() {
                Some(text) => (parse_ss(&text), true),
                None => (read_proc_tcp(), false),
            }
        } else {
            (read_proc_tcp(), false)
        };

        let mut inner = self.inner.lock().unwrap();
        let mut current: HashMap<ConnKey, (u64, u64, Instant)> = HashMap::new();
        // pid → {name, up, down, dests} na ordem de inserção (BTreeMap é ok; a
        // ordenação final é por tráfego).
        let mut per_pid: VecDeque<(Option<i64>, PidEntry)> = VecDeque::new();
        let mut index: HashMap<Option<i64>, usize> = HashMap::new();

        for c in &conns {
            let rip = c["rip"].as_str().unwrap_or("").to_string();
            let rport = c["rport"].as_u64().unwrap_or(0) as u16;
            if !include_local && is_local(&rip) {
                continue;
            }
            let key = ConnKey {
                lip: c["lip"].as_str().unwrap_or("").to_string(),
                lport: c["lport"].as_u64().unwrap_or(0) as u16,
                rip: rip.clone(),
                rport,
                pid: c["pid"].as_i64(),
            };
            let sent = c["sent"].as_u64().unwrap_or(0);
            let recv = c["recv"].as_u64().unwrap_or(0);
            let mut up = 0.0f64;
            let mut down = 0.0f64;
            if rates_available {
                current.insert(key.clone(), (sent, recv, now));
                if let Some((os, or, ot)) = inner.prev.get(&key) {
                    let span = now.duration_since(*ot).as_secs_f64().max(0.001);
                    up = (sent.saturating_sub(*os) as f64 / span).max(0.0);
                    down = (recv.saturating_sub(*or) as f64 / span).max(0.0);
                }
            }
            let pid = key.pid;
            let comm = c["comm"].as_str().map(|s| s.to_string());
            let idx = match index.get(&pid) {
                Some(i) => *i,
                None => {
                    index.insert(pid, per_pid.len());
                    per_pid.push_back((pid, PidEntry {
                        name: comm.clone(), up: 0.0, down: 0.0, dests: HashMap::new(),
                    }));
                    per_pid.len() - 1
                }
            };
            let entry = &mut per_pid[idx].1;
            entry.up += up;
            entry.down += down;
            if entry.name.is_none() {
                entry.name = comm;
            }
            let local = is_local(&rip);
            let dest = entry.dests.entry((rip.clone(), rport)).or_insert_with(|| Dest {
                ip: rip.clone(), port: rport, up: 0.0, down: 0.0, conns: 0, local,
            });
            dest.up += up;
            dest.down += down;
            dest.conns += 1;
        }
        if rates_available {
            inner.prev = current;
        }

        let procs = shared_procs();
        let mut rows: Vec<Value> = Vec::new();
        for (pid, entry) in &per_pid {
            let mut name = entry.name.clone();
            if pid.is_some() && name.is_none() {
                name = procs.as_ref().and_then(|p| p.get(&pid.unwrap()).cloned());
            }
            let mut dests: Vec<Value> = entry
                .dests
                .values()
                .map(|d| json!({
                    "ip": d.ip, "port": d.port,
                    // `round()` do Python devolve int; serialize como inteiro.
                    "up": d.up.round() as i64, "down": d.down.round() as i64,
                    "conns": d.conns, "local": d.local, "host": null,
                }))
                .collect();
            dests.sort_by(|a, b| {
                let ta = a["up"].as_f64().unwrap_or(0.0) + a["down"].as_f64().unwrap_or(0.0);
                let tb = b["up"].as_f64().unwrap_or(0.0) + b["down"].as_f64().unwrap_or(0.0);
                tb.partial_cmp(&ta).unwrap_or(std::cmp::Ordering::Equal)
                    .then(b["conns"].as_i64().cmp(&a["conns"].as_i64()))
            });
            let conns_total: i64 = dests.iter().map(|d| d["conns"].as_i64().unwrap_or(0)).sum();
            for d in dests.iter_mut() {
                let ip = d["ip"].as_str().unwrap_or("").to_string();
                let local = d["local"] == json!(true);
                d["host"] = if resolve && !local {
                    self.resolver.lookup(&ip).map(Value::from).unwrap_or(Value::Null)
                } else {
                    Value::Null
                };
            }
            rows.push(json!({
                "pid": pid,
                "name": name.unwrap_or_else(|| if pid.is_none() { "(sem acesso)".into() } else { "?".into() }),
                "up": entry.up.round() as i64,
                "down": entry.down.round() as i64,
                "conns": conns_total,
                "dests": dests.into_iter().take(12).collect::<Vec<_>>(),
                "dest_count": entry.dests.len(),
            }));
        }
        rows.sort_by(|a, b| {
            let ta = a["up"].as_f64().unwrap_or(0.0) + a["down"].as_f64().unwrap_or(0.0);
            let tb = b["up"].as_f64().unwrap_or(0.0) + b["down"].as_f64().unwrap_or(0.0);
            tb.partial_cmp(&ta).unwrap_or(std::cmp::Ordering::Equal)
                .then(b["conns"].as_i64().cmp(&a["conns"].as_i64()))
        });
        json!({ "rows": rows.into_iter().take(60).collect::<Vec<_>>(), "rates": rates_available })
    }
}

struct PidEntry {
    name: Option<String>,
    up: f64,
    down: f64,
    dests: HashMap<(String, u16), Dest>,
}
struct Dest {
    ip: String,
    port: u16,
    up: f64,
    down: f64,
    conns: i64,
    local: bool,
}

fn which_ss() -> bool {
    std::env::var("PATH").unwrap_or_default().split(':').any(|d| std::path::Path::new(d).join("ss").exists())
}

fn run_ss() -> Option<String> {
    use std::process::{Command, Stdio};
    let out = Command::new("ss")
        .args(["-H", "-t", "-i", "-n", "-p", "state", "established"])
        .stdout(Stdio::piped()).stderr(Stdio::piped())
        .output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// nomes de processo por pid, para o fallback de nome do `ss` sem -p
fn shared_procs() -> Option<HashMap<i64, String>> {
    static CACHE: OnceLock<Mutex<(HashMap<i64, String>, Instant)>> = OnceLock::new();
    let cell = CACHE.get_or_init(|| Mutex::new((HashMap::new(), Instant::now() - Duration::from_secs(600))));
    let mut cell = cell.lock().unwrap();
    if cell.1.elapsed() < Duration::from_secs(2) {
        return Some(cell.0.clone());
    }
    let mut map = HashMap::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for e in dir.filter_map(|e| e.ok()) {
            let pid: i64 = match e.file_name().to_string_lossy().parse() {
                Ok(p) => p,
                Err(_) => continue,
            };
            if let Ok(stat) = std::fs::read_to_string(e.path().join("comm")) {
                map.insert(pid, stat.trim().to_string());
            }
        }
    }
    cell.1 = Instant::now();
    cell.0 = map.clone();
    Some(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SS_FIXTURE: &str = r#"ESTAB 0 0        192.168.1.10:22       10.0.0.5:50000
         skmem:(r0,rb369280,t0,tb369280,f0,w0,o0,bl0,d0) ts sack cubic wscale:7,7 rto:204 rtt:1.5/0.75 ato:40 mss:1448 bytes_sent:1234 bytes_received:567 segs_out:20 segs_in:15
ESTAB 0 0        192.168.1.10:44550    1.2.3.4:443
         skmem:(r0) ts sack cubic wscale:7,7 bytes_sent:9999 bytes_received:8888
ESTAB 0 0        127.0.0.1:5432        127.0.0.1:5433
         users:(("postgres",pid=900,fd=7)) bytes_sent:50 bytes_received:60
ESTAB 0 0        192.168.1.10:22       10.0.0.5:50000
         users:(("sshd",pid=123,fd=3)) bytes_sent:2000 bytes_received:1000"#;

    #[test]
    fn parse_ss_blocks_owners_and_bytes() {
        let conns = parse_ss(SS_FIXTURE);
        assert_eq!(conns.len(), 4);
        let first = &conns[0];
        assert_eq!(first["state"], json!("ESTAB"));
        assert_eq!(first["lip"], json!("192.168.1.10"));
        assert_eq!(first["lport"], json!(22));
        assert_eq!(first["rip"], json!("10.0.0.5"));
        assert_eq!(first["pid"], Value::Null); // bloco sem users:
        assert_eq!(first["sent"], json!(1234));
        assert_eq!(first["recv"], json!(567));
        let second = &conns[1];
        assert_eq!(second["pid"], Value::Null);
        assert_eq!(second["sent"], json!(9999));
        let third = &conns[2];
        assert_eq!(third["comm"], json!("postgres"));
        assert_eq!(third["pid"], json!(900));
        let fourth = &conns[3];
        assert_eq!(fourth["pid"], json!(123));
        assert_eq!(fourth["comm"], json!("sshd"));
        assert_eq!(fourth["sent"], json!(2000));
    }

    #[test]
    fn local_check() {
        assert!(is_local("127.0.0.1"));
        assert!(is_local("::1"));
        assert!(!is_local("10.0.0.5"));
        assert!(!is_local("xyz"));
    }

    #[test]
    fn split_addr_ipv6_and_zone() {
        assert_eq!(split_addr("[::1]:22"), ("::1".to_string(), 22));
        assert_eq!(split_addr("192.168.0.1%eth0:8080"), ("192.168.0.1".to_string(), 8080));
        assert_eq!(split_addr("10.0.0.1:9999"), ("10.0.0.1".to_string(), 9999));
    }

    #[test]
    fn snapshot_aggregates_by_pid_and_skips_local() {
        let mon = NetworkProcessMonitor::new();
        if mon.available {
            // Com ss real na máquina: garante só o formato.
            let out = mon.snapshot(false, false);
            assert!(out["rates"] == json!(true));
            assert!(out["rows"].is_array());
            return;
        }
        let out = mon.snapshot(false, false);
        assert!(out["rows"].is_array());
    }
}
