//! Tabela de processos (`app/collectors/procs.py`).
//!
//! O `sysinfo::System` compartilhado é atualizado a cada 1 s pelo amostrador,
//! então `cpu_usage()` aqui já é a média da janela de 1 s — como o psutil.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sysinfo::{ProcessStatus, System};

fn user_cache() -> &'static Mutex<HashMap<u32, String>> {
    static CACHE: OnceLock<Mutex<HashMap<u32, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `pwd.getpwuid()` do Python, via libc (consulta NSS como o módulo pwd).
fn user_name(uid: u32) -> String {
    let mut cache = user_cache().lock().unwrap();
    if let Some(name) = cache.get(&uid) {
        return name.clone();
    }
    let name = unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0i8; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        if libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result) == 0 && !result.is_null() {
            CStr::from_ptr(pwd.pw_name).to_string_lossy().into_owned()
        } else {
            uid.to_string()
        }
    };
    cache.insert(uid, name.clone());
    name
}

/// `$HOME` do usuário (`_user_home()` do Python).
pub fn home_dir(user: &str) -> String {
    let c_user = match CString::new(user) {
        Ok(c) => c,
        Err(_) => return "/".to_string(),
    };
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0i8; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        if libc::getpwnam_r(c_user.as_ptr(), &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result) == 0
            && !result.is_null()
        {
            let dir = CStr::from_ptr(pwd.pw_dir).to_string_lossy().into_owned();
            if std::path::Path::new(&dir).is_dir() {
                return dir;
            }
        }
    }
    if std::path::Path::new("/home").is_dir() { "/home".to_string() } else { "/".to_string() }
}

fn status_name(status: ProcessStatus) -> &'static str {
    match status {
        ProcessStatus::Run => "running",
        ProcessStatus::Sleep => "sleeping",
        ProcessStatus::Idle => "idle",
        ProcessStatus::Zombie => "zombie",
        ProcessStatus::Stop => "stopped",
        ProcessStatus::Tracing => "tracing",
        ProcessStatus::Dead => "dead",
        ProcessStatus::Wakekill => "wakekill",
        ProcessStatus::Waking => "waking",
        ProcessStatus::Parked => "parked",
        ProcessStatus::LockBlocked => "blocked",
        _ => "unknown",
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// `psutil.Process.cmdline()` do Python: lê `/proc/<pid>/cmdline` e replica as
/// regras do psutil (separador `\0` ou espaço; processo sem `\0` final, como
/// os que usam setproctitle, é dividido por espaços).
fn psutil_cmdline(pid: u32) -> Vec<String> {
    let Ok(data) = fs::read_to_string(format!("/proc/{pid}/cmdline")) else {
        return Vec::new();
    };
    if data.is_empty() {
        return Vec::new();
    }
    let sep = if data.ends_with('\0') { '\0' } else { ' ' };
    let data = data.strip_suffix(sep).unwrap_or(&data);
    let mut partes: Vec<String> = data.split(sep).map(str::to_string).collect();
    if sep == '\0' && partes.len() == 1 && data.contains(' ') {
        partes = data.split(' ').map(str::to_string).collect();
    }
    partes
}

/// MemTotal de /proc/meminfo em bytes (o `psutil.virtual_memory().total` do
/// Python). O `System` dos processos não faz refresh de memória, então
/// `sysinfo.total_memory()` voltaria 0 e `mem_pct` ficaria sempre 0.0.
fn total_ram_bytes() -> f64 {
    static CACHE: OnceLock<Mutex<(f64, Instant)>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new((0.0, Instant::now() - Duration::from_secs(60))));
    let mut cache = cache.lock().unwrap();
    if cache.1.elapsed() < Duration::from_secs(30) {
        return cache.0;
    }
    let total = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|txt| {
            txt.lines().find_map(|l| {
                l.strip_prefix("MemTotal:")
                    .and_then(|rest| rest.trim().strip_suffix(" kB"))
                    .and_then(|kb| kb.trim().parse::<f64>().ok())
                    .map(|kb| kb * 1024.0)
            })
        })
        .unwrap_or(0.0);
    cache.0 = total;
    cache.1 = Instant::now();
    total
}

/// Linha leve de processo: tudo que o sysinfo já tem em memória. `cmd` e o
/// nome estendido exigem ler `/proc/<pid>/cmdline`, então são preenchidos
/// DEPOIS da ordenação/truncagem — só as linhas visíveis são lidas (o psutil
/// lê todos, o que explica os ~150 ms do Python).
struct Linha {
    pid: u32,
    comm: String,
    user: String,
    cpu: f64,
    cpu_core: f64,
    rss: u64,
    vms: u64,
    mem_pct: f64,
    threads: usize,
    status: &'static str,
}

/// Linhas de `/api/processes?sort=cpu|mem&limit=N` — mesmas chaves do Python.
pub fn rows(sys: &Arc<Mutex<System>>, sort: &str, limit: usize) -> Vec<Value> {
    let sys = sys.lock().unwrap();
    let ncpu = sys.cpus().len().max(1) as f64;
    let ram_total = total_ram_bytes();

    // O sysinfo trata as *threads* do Linux como processos próprios no mapa.
    // O psutil (Python) lista só processos: coleta os TIDs e os exclui.
    let mut tids: std::collections::HashSet<u32> = std::collections::HashSet::new();
    for p in sys.processes().values() {
        if let Some(tasks) = p.tasks() {
            for t in tasks {
                tids.insert(t.as_u32());
            }
        }
    }

    let mut linhas: Vec<Linha> = sys
        .processes()
        .values()
        .filter(|p| !tids.contains(&p.pid().as_u32()))
        .map(|p| {
            let raw_cpu = p.cpu_usage() as f64;
            let rss = p.memory();
            // `tasks()` não inclui a thread principal (mesmo TID do PID),
            // então somamos 1 para bater com `num_threads()` do psutil.
            let threads = p.tasks().map(|t| t.len()).unwrap_or(0) + 1;
            Linha {
                pid: p.pid().as_u32(),
                comm: p.name().to_string_lossy().into_owned(),
                user: p.user_id().map(|u| user_name(**u)).unwrap_or_else(|| "?".to_string()),
                // O Python ordena pelo valor JÁ arredondado da linha.
                cpu: round1((raw_cpu / ncpu).min(100.0)),
                cpu_core: round1(raw_cpu),
                rss,
                vms: p.virtual_memory(),
                mem_pct: if ram_total > 0.0 { rss as f64 / ram_total * 100.0 } else { 0.0 },
                threads,
                status: status_name(p.status()),
            }
        })
        .collect();
    // Python ordena por (chave, rss) decrescente.
    let por_mem = sort == "mem";
    linhas.sort_by(|a, b| {
        let (av, bv) = if por_mem {
            (a.rss as f64, b.rss as f64)
        } else {
            (a.cpu, b.cpu)
        };
        bv.partial_cmp(&av)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.rss.cmp(&a.rss))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    linhas.truncate(limit);

    linhas
        .into_iter()
        .map(|l| {
            // psutil (`Process.name`): o comm do kernel é truncado em 15
            // caracteres; se bate com o começo de cmdline[0], usa o basename
            // estendido (ex.: "systemd-journal" → "systemd-journald").
            let cmdline = psutil_cmdline(l.pid);
            let mut name = l.comm;
            if name.chars().count() >= 15 {
                if let Some(first) = cmdline.first() {
                    if let Some(base) = std::path::Path::new(first)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                    {
                        if base.starts_with(&name) {
                            name = base;
                        }
                    }
                }
            }
            // psutil: `" ".join(cmdline)[:240] or f"[{name}]"`.
            let cmd = truncate_chars(&cmdline.join(" "), 240);
            let cmd = if cmd.is_empty() { format!("[{name}]") } else { cmd };
            json!({
                "pid": l.pid,
                "name": name,
                "cmd": cmd,
                "user": l.user,
                "cpu": l.cpu,
                "cpu_core": l.cpu_core,
                "rss": l.rss,
                "vms": l.vms,
                "mem_pct": round1(l.mem_pct),
                "threads": l.threads,
                "status": l.status,
            })
        })
        .collect()
}

fn round1(v: f64) -> f64 { (v * 10.0).round() / 10.0 }
