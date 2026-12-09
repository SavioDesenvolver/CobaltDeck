//! Mídias removíveis (fitas LTO e CD/DVD) — port de `app/media.py`.
//!
//! Recurso beta (gate `beta_media_drives`): descoberta de unidades, parsers de
//! status (`mt`/udev/lsblk/tar), controles síncronos (montar/ejetar) e a fila de
//! tarefas em segundo plano (`MediaJobManager`), persistida em
//! `DATA_DIR/media_jobs.json` com as mesmas mensagens, limites e quirks do
//! Python. Dois workers, um lock por dispositivo e cancelamento via SIGTERM.
//!
//! O modo `PANEL_MOCK_MEDIA` (fixture JSON) é respeitado para inventário e
//! ferramentas, como no Python.

use std::collections::{BTreeMap, HashMap};
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::files;

const CHUNK_ISO: usize = 256 * 1024;
const WORKERS: usize = 2; // ThreadPoolExecutor(max_workers=2)
const MAX_PERSISTIDOS: usize = 60; // _save/ _load
const LISTA_MAX: usize = 30; // list_jobs
const LOGS_MAX: usize = 60;
const LOG_CHARS: usize = 300;

const MEDIA_TOOLS: [&str; 9] = [
    "mt", "tar", "xorriso", "growisofs", "wodim", "genisoimage", "eject", "mount", "umount",
];

/// Erros com o mesmo mapeamento de status do `_run_media_job` do Python.
#[derive(Debug, Clone)]
pub enum MediaError {
    /// ValueError → 422
    Value(String),
    /// FileNotFoundError → 400
    NotFound(String),
    /// FileExistsError → 400
    Exists(String),
    /// RuntimeError → 400
    Runtime(String),
    /// CancelledError (interno do worker)
    Cancelled,
}

impl MediaError {
    pub fn message(&self) -> String {
        match self {
            MediaError::Value(m)
            | MediaError::NotFound(m)
            | MediaError::Exists(m)
            | MediaError::Runtime(m) => m.clone(),
            MediaError::Cancelled => "Cancelada pelo usuário.".into(),
        }
    }
}

fn agora() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// `round()` do Python para inteiro (half-to-even via formatação decimal).
fn round_int(v: f64) -> u64 {
    format!("{:.0}", v).parse::<u64>().unwrap_or(0)
}

fn re_lto() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^/dev/(n?st\d+)$").unwrap())
}

fn re_optical() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^/dev/(sr\d+)$").unwrap())
}

fn re_tar_line() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^([ldrwxpsbcStT-]{10})\s+(\S+)\s+(\d+)\s+(\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2})\s+(.+)$")
            .unwrap()
    })
}

fn re_pct() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(\d{1,3}(?:[.,]\d+)?)\s*%").unwrap())
}

// --------------------------------------------------------------------------
// Ferramentas externas
// --------------------------------------------------------------------------
fn executavel(p: &Path) -> bool {
    let Ok(c) = CString::new(p.to_string_lossy().as_bytes()) else { return false };
    unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 }
}

pub fn which(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                let p = dir.join(bin);
                p.is_file() && executavel(&p)
            })
        })
        .unwrap_or(false)
}

/// `bool(valor)` do Python (usado no fixture de ferramentas).
fn py_bool(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub fn available_tools() -> Value {
    if let Ok(fixture) = std::env::var("PANEL_MOCK_MEDIA") {
        if let Ok(texto) = fs::read_to_string(&fixture) {
            if let Ok(data) = serde_json::from_str::<Value>(&texto) {
                if let Some(tools) = data.get("tools").and_then(Value::as_object) {
                    let mut out = Map::new();
                    for t in MEDIA_TOOLS {
                        let v = tools.get(t).map(py_bool).unwrap_or(true);
                        out.insert(t.to_string(), json!(v));
                    }
                    return Value::Object(out);
                }
            }
        }
    }
    let mut out = Map::new();
    for t in MEDIA_TOOLS {
        out.insert(t.to_string(), json!(which(t)));
    }
    Value::Object(out)
}

/// `_run`: executa com timeout e devolve (código, stdout, stderr).
fn run(cmd: &[&str], timeout: Duration) -> (i32, String, String) {
    let args: Vec<String> = cmd.iter().map(|s| s.to_string()).collect();
    run_vec(&args, timeout)
}

fn run_vec(cmd: &[String], timeout: Duration) -> (i32, String, String) {
    if cmd.is_empty() {
        return (1, String::new(), "comando vazio".into());
    }
    let mut child = match Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        // `[Errno 2] No such file or directory: 'mt'`, como `str(OSError)`.
        Err(e) => return (1, String::new(), files::py_os_error(&e, Some(Path::new(&cmd[0])))),
    };
    // Drena os dois pipes em paralelo (como `subprocess.run`): sem isso um
    // comando com saída maior que o buffer do pipe bloquearia até o timeout.
    let h_out = child.stdout.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = s.read_to_end(&mut b);
            b
        })
    });
    let h_err = child.stderr.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = s.read_to_end(&mut b);
            b
        })
    });
    let inicio = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {
                if inicio.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    // `str(subprocess.TimeoutExpired)` do Python.
                    let lista = cmd
                        .iter()
                        .map(|s| py_repr(s))
                        .collect::<Vec<_>>()
                        .join(", ");
                    return (
                        1,
                        String::new(),
                        format!(
                            "Command '[{}]' timed out after {:.1} seconds",
                            lista,
                            timeout.as_secs_f64()
                        ),
                    );
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(e);
            }
        }
    };
    // Os leitores terminam no EOF; no timeout os handles são descartados depois
    // do kill (as threads encerram sozinhas).
    let out = h_out.map(|h| h.join().unwrap_or_default()).unwrap_or_default();
    let err = h_err.map(|h| h.join().unwrap_or_default()).unwrap_or_default();
    match status {
        Ok(st) => (
            codigo_saida(st),
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        ),
        Err(e) => (1, String::new(), e.to_string()),
    }
}

fn codigo_saida(status: std::process::ExitStatus) -> i32 {
    if let Some(c) = status.code() {
        c
    } else if let Some(s) = status.signal() {
        -s
    } else {
        0
    }
}

// --------------------------------------------------------------------------
// Validação e parsers puros
// --------------------------------------------------------------------------
pub fn validate_lto_device(device: &str) -> Result<String, MediaError> {
    let mut dev = device.trim().to_string();
    if !dev.is_empty() && !dev.starts_with('/') {
        dev = format!("/dev/{dev}");
    }
    if !re_lto().is_match(&dev) {
        return Err(MediaError::Value(
            "Dispositivo de fita inválido. Use /dev/nst0 ou /dev/st0.".into(),
        ));
    }
    Ok(dev)
}

pub fn validate_optical_device(device: &str) -> Result<String, MediaError> {
    let mut dev = device.trim().to_string();
    if !dev.is_empty() && !dev.starts_with('/') {
        dev = format!("/dev/{dev}");
    }
    if !re_optical().is_match(&dev) {
        return Err(MediaError::Value(
            "Drive óptico inválido. Use /dev/sr0, /dev/sr1, etc.".into(),
        ));
    }
    Ok(dev)
}

/// `parse_mt_status`: interpreta `mt -f /dev/nstX status`.
pub fn parse_mt_status(text: Option<&str>) -> Value {
    let raw = text.unwrap_or("").trim().to_string();
    let upper = raw.to_uppercase();
    let online = upper.contains("ONLINE");
    let bot = upper.contains("BOT");
    let eod = upper.contains("EOD");
    let eof = upper.contains("EOF");
    let write_protected = upper.contains("WR_PROT");
    let no_media = upper.contains("DR_OPEN") || (!raw.is_empty() && upper.contains("NO MEDIUM"));

    let num = |re: &str| -> Value {
        let r = Regex::new(re).unwrap();
        match r.captures(&raw) {
            Some(c) => c.get(1).and_then(|m| m.as_str().parse::<i64>().ok()).map(|n| json!(n)).unwrap_or(Value::Null),
            None => Value::Null,
        }
    };
    let file_number = num(r"(?i)file number\s*=\s*(-?\d+)");
    let block_number = num(r"(?i)block number\s*=\s*(-?\d+)");
    let block_size = num(r"(?i)block size\s+(\d+)\s+bytes");
    let density = Regex::new(r"(?i)density code\s+0x([0-9a-f]+)")
        .unwrap()
        .captures(&raw)
        .and_then(|c| c.get(1))
        .map(|m| json!(format!("0x{}", m.as_str().to_lowercase())))
        .unwrap_or(Value::Null);

    json!({
        "online": online,
        "bot": bot,
        "eod": eod,
        "eof": eof,
        "write_protected": write_protected,
        "no_media": no_media,
        "file_number": file_number,
        "block_number": block_number,
        "block_size": block_size,
        "density": density,
        "raw": raw,
    })
}

/// `parse_cdrom_info`: /proc/sys/dev/cdrom/info → capacidades por nome.
pub fn parse_cdrom_info(text: Option<&str>) -> Value {
    let Some(text) = text else { return json!({}) };
    if text.is_empty() {
        return json!({});
    }
    let mut rows: HashMap<String, Vec<String>> = HashMap::new();
    for line in text.lines() {
        let Some((key, val)) = line.split_once(':') else { continue };
        rows.insert(
            key.trim().to_string(),
            val.trim().split_whitespace().map(str::to_string).collect(),
        );
    }
    let nomes = rows.get("drive name").cloned().unwrap_or_default();
    let flags = [
        ("Can write CD-R", "CD-R"),
        ("Can write CD-RW", "CD-RW"),
        ("Can read DVD", "DVD"),
        ("Can write DVD-R", "DVD-R"),
        ("Can write DVD-RAM", "DVD-RAM"),
        ("Can write MRW", "MRW"),
    ];
    let mut caps: BTreeMap<String, Vec<String>> = nomes.iter().map(|n| (n.clone(), Vec::new())).collect();
    for (campo, rotulo) in flags {
        let vals = rows.get(campo);
        for (idx, nome) in nomes.iter().enumerate() {
            if vals.and_then(|v| v.get(idx)).map(|v| v == "1").unwrap_or(false) {
                caps.entry(nome.clone()).or_default().push(rotulo.to_string());
            }
        }
    }
    let obj: Map<String, Value> = caps
        .into_iter()
        .map(|(k, v)| (k, Value::Array(v.into_iter().map(Value::String).collect())))
        .collect();
    Value::Object(obj)
}

/// `parse_udev_optical`: propriedades do udevadm para um /dev/srX.
pub fn parse_udev_optical(text: Option<&str>) -> Value {
    let mut props: HashMap<String, String> = HashMap::new();
    for line in text.unwrap_or("").lines() {
        if let Some((k, v)) = line.split_once('=') {
            props.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    let media_present = props.get("ID_CDROM_MEDIA").map(|v| v == "1").unwrap_or(false);
    let mut media_type: Option<&str> = None;
    for (key, label) in [
        ("ID_CDROM_MEDIA_BD_RE", "BD-RE"),
        ("ID_CDROM_MEDIA_BD_R", "BD-R"),
        ("ID_CDROM_MEDIA_BD", "BD-ROM"),
        ("ID_CDROM_MEDIA_DVD_PLUS_RW", "DVD+RW"),
        ("ID_CDROM_MEDIA_DVD_PLUS_R_DL", "DVD+R DL"),
        ("ID_CDROM_MEDIA_DVD_PLUS_R", "DVD+R"),
        ("ID_CDROM_MEDIA_DVD_RW", "DVD-RW"),
        ("ID_CDROM_MEDIA_DVD_R", "DVD-R"),
        ("ID_CDROM_MEDIA_DVD_RAM", "DVD-RAM"),
        ("ID_CDROM_MEDIA_DVD", "DVD-ROM"),
        ("ID_CDROM_MEDIA_CD_RW", "CD-RW"),
        ("ID_CDROM_MEDIA_CD_R", "CD-R"),
        ("ID_CDROM_MEDIA_CD", "CD-ROM"),
    ] {
        if props.get(key).map(|v| v == "1").unwrap_or(false) {
            media_type = Some(label);
            break;
        }
    }
    let mut state = props
        .get("ID_CDROM_MEDIA_STATE")
        .filter(|v| !v.is_empty())
        .cloned()
        .unwrap_or_else(|| if media_present { "complete".into() } else { "empty".into() });
    if !media_present {
        state = "empty".into();
    }
    let label = props.get("ID_FS_LABEL").filter(|v| !v.is_empty()).cloned();
    let fstype = props.get("ID_FS_TYPE").filter(|v| !v.is_empty()).cloned();
    let sessions = props
        .get("ID_CDROM_MEDIA_SESSION_COUNT")
        .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()))
        .and_then(|v| v.parse::<i64>().ok());
    let writable = matches!(state.as_str(), "blank" | "appendable")
        || media_type
            .map(|t| t.ends_with("RW") || t.ends_with("RE") || t.ends_with("RAM"))
            .unwrap_or(false);
    json!({
        "media_present": media_present,
        "media_type": media_type.map(|s| json!(s)).unwrap_or(Value::Null),
        "media_state": state,
        "label": label.map(|s| json!(s)).unwrap_or(Value::Null),
        "fstype": fstype.map(|s| json!(s)).unwrap_or(Value::Null),
        "sessions": sessions.map(|n| json!(n)).unwrap_or(Value::Null),
        "writable": writable,
    })
}

/// `parse_tar_listing`: linhas de `tar -tv`.
pub fn parse_tar_listing(text: &str, limit: usize) -> Vec<Value> {
    let mut entries = Vec::new();
    for line in text.lines() {
        if entries.len() >= limit {
            break;
        }
        let Some(c) = re_tar_line().captures(line.trim()) else { continue };
        let mode = c.get(1).map(|m| m.as_str()).unwrap_or("");
        let owner = c.get(2).map(|m| m.as_str()).unwrap_or("");
        let size: u64 = c.get(3).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
        let mtime = c.get(4).map(|m| m.as_str()).unwrap_or("");
        let name = c.get(5).map(|m| m.as_str()).unwrap_or("");
        entries.push(json!({
            "mode": mode,
            "owner": owner,
            "size": size,
            "mtime": mtime,
            "name": name,
            "is_dir": mode.starts_with('d'),
        }));
    }
    entries
}

// --------------------------------------------------------------------------
// Descoberta de hardware
// --------------------------------------------------------------------------
fn read_sys_text(path: &Path) -> String {
    fs::read(path)
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .unwrap_or_default()
}

pub fn list_lto_drives() -> Value {
    let sys_tape = Path::new("/sys/class/scsi_tape");
    if !sys_tape.is_dir() {
        return json!([]);
    }
    let mut nomes: Vec<String> = fs::read_dir(sys_tape)
        .map(|it| it.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    nomes.sort();

    struct Rec {
        non_rewind: Option<String>,
        rewind: Option<String>,
        sys: PathBuf,
    }
    let re = Regex::new(r"^(n?)st(\d+)$").unwrap();
    let mut by_unit: BTreeMap<u32, Rec> = BTreeMap::new();
    for nome in &nomes {
        let Some(c) = re.captures(nome) else { continue };
        let is_non = c.get(1).map(|m| m.as_str() == "n").unwrap_or(false);
        let Some(unit) = c.get(2).and_then(|m| m.as_str().parse::<u32>().ok()) else { continue };
        let rec = by_unit.entry(unit).or_insert_with(|| Rec {
            non_rewind: None,
            rewind: None,
            sys: sys_tape.join(nome),
        });
        if is_non {
            rec.non_rewind = Some(format!("/dev/{nome}"));
            rec.sys = sys_tape.join(nome);
        } else {
            rec.rewind = Some(format!("/dev/{nome}"));
        }
    }

    let has_mt = which("mt");
    let mut drives = Vec::new();
    for (unit, rec) in by_unit {
        let Some(dev) = rec.non_rewind.clone().or_else(|| rec.rewind.clone()) else { continue };
        let dev_dir = rec.sys.join("device");
        let vendor = read_sys_text(&dev_dir.join("vendor"));
        let model = read_sys_text(&dev_dir.join("model"));
        let rev = read_sys_text(&dev_dir.join("rev"));

        let mut status = json!({
            "online": false,
            "no_media": true,
            "write_protected": false,
            "raw": "",
        });
        if has_mt {
            let (rc, out, err) = run(&["mt", "-f", &dev, "status"], Duration::from_secs(4));
            let texto = if out.is_empty() { err.as_str() } else { out.as_str() };
            status = parse_mt_status(Some(texto));
            if rc != 0 && status["raw"].as_str().unwrap_or("").is_empty() {
                status["raw"] = json!(err.trim());
            }
        }
        let nome_modelo = {
            let juntos = [vendor.as_str(), model.as_str()]
                .iter()
                .filter(|s| !s.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" ");
            if juntos.is_empty() { format!("Unidade LTO {unit}") } else { juntos }
        };
        drives.push(json!({
            "id": format!("st{unit}"),
            "device": dev,
            "rewind_device": rec.rewind.clone().unwrap_or_else(|| rec.non_rewind.clone().unwrap_or_default()),
            "vendor": if vendor.is_empty() { Value::Null } else { json!(vendor) },
            "model": nome_modelo,
            "rev": if rev.is_empty() { Value::Null } else { json!(rev) },
            "status": status,
        }));
    }
    Value::Array(drives)
}

fn json_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

pub fn list_optical_drives() -> Value {
    let (rc, raw, _) = run(
        &["lsblk", "-J", "-b", "-o", "NAME,KNAME,PATH,TYPE,SIZE,MODEL,VENDOR,SERIAL,FSTYPE,MOUNTPOINTS,RO,RM"],
        Duration::from_secs(5),
    );
    if rc != 0 || raw.is_empty() {
        return json!([]);
    }
    let Ok(v) = serde_json::from_str::<Value>(&raw) else { return json!([]) };
    let devs = v.get("blockdevices").and_then(Value::as_array).cloned().unwrap_or_default();
    let caps_map = parse_cdrom_info(Some(&read_sys_text(Path::new("/proc/sys/dev/cdrom/info"))));
    let has_udev = which("udevadm");
    let re_sr = Regex::new(r"^sr\d+$").unwrap();

    let mut drives = Vec::new();
    for d in devs {
        let kname = d
            .get("kname")
            .or_else(|| d.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let tipo = d.get("type").and_then(Value::as_str).unwrap_or("");
        if tipo != "rom" && !re_sr.is_match(&kname) {
            continue;
        }
        let path = d
            .get("path")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("/dev/{kname}"));
        let mounts: Vec<String> = d
            .get("mountpoints")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|m| m.as_str()).filter(|m| !m.is_empty()).map(str::to_string).collect())
            .unwrap_or_default();

        let mut media = json!({
            "media_present": false,
            "media_type": Value::Null,
            "media_state": "empty",
            "label": Value::Null,
            "fstype": d.get("fstype").cloned().unwrap_or(Value::Null),
            "sessions": Value::Null,
            "writable": false,
        });
        if has_udev {
            let (urc, uout, _) = run(
                &["udevadm", "info", "--query=property", &format!("--name={path}")],
                Duration::from_secs(4),
            );
            if urc == 0 {
                media = parse_udev_optical(Some(&uout));
                if !py_bool(media.get("fstype").unwrap_or(&Value::Null)) {
                    media["fstype"] = d.get("fstype").cloned().unwrap_or(Value::Null);
                }
            }
        }
        let size = json_i64(d.get("size"));
        if size > 0 && !media["media_present"].as_bool().unwrap_or(false) {
            media["media_present"] = json!(true);
            if media["media_state"].as_str() == Some("empty") {
                media["media_state"] = json!("complete");
            }
        }
        let vendor = d.get("vendor").and_then(Value::as_str).unwrap_or("").trim().to_string();
        let model = d.get("model").and_then(Value::as_str).unwrap_or("").trim().to_string();
        let nome_modelo = {
            let juntos = [vendor.as_str(), model.as_str()]
                .iter()
                .filter(|s| !s.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" ");
            if juntos.is_empty() { format!("Drive óptico {kname}") } else { juntos }
        };
        let serial = d.get("serial").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|s| json!(s)).unwrap_or(Value::Null);
        let caps = caps_map.get(&kname).cloned().unwrap_or(json!([]));
        drives.push(json!({
            "id": kname,
            "device": path,
            "model": nome_modelo,
            "serial": serial,
            "size": size,
            "mountpoint": mounts.first().map(|m| json!(m)).unwrap_or(Value::Null),
            "capabilities": caps,
            "media": media,
        }));
    }
    Value::Array(drives)
}

pub fn list_media_inventory() -> Value {
    if let Ok(fixture) = std::env::var("PANEL_MOCK_MEDIA") {
        match fs::read_to_string(&fixture) {
            Ok(texto) => match serde_json::from_str::<Value>(&texto) {
                Ok(data) => {
                    return json!({
                        "lto": data.get("lto").cloned().unwrap_or(json!([])),
                        "optical": data.get("optical").cloned().unwrap_or(json!([])),
                        "tools": available_tools(),
                        "mock": true,
                    });
                }
                Err(exc) => {
                    return json!({
                        "lto": [],
                        "optical": [],
                        "tools": available_tools(),
                        "error": exc.to_string(),
                    });
                }
            },
            Err(exc) => {
                return json!({
                    "lto": [],
                    "optical": [],
                    "tools": available_tools(),
                    "error": files::py_os_error(&exc, Some(Path::new(&fixture))),
                });
            }
        }
    }
    json!({
        "lto": list_lto_drives(),
        "optical": list_optical_drives(),
        "tools": available_tools(),
        "mock": false,
    })
}

fn mount_root() -> PathBuf {
    std::env::var("PANEL_MOUNT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/mnt/painel"))
}

// --------------------------------------------------------------------------
// Controles síncronos rápidos (montar/ejetar/status)
// --------------------------------------------------------------------------
pub fn optical_control(device: &str, action: &str) -> Result<Value, MediaError> {
    let dev = validate_optical_device(device)?;
    let kname = Path::new(&dev)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    if action == "mount" {
        if let Value::Array(drvs) = list_optical_drives() {
            for drv in drvs {
                let tem_mount = drv["mountpoint"]
                    .as_str()
                    .map(|m| !m.is_empty())
                    .unwrap_or(false);
                if drv["device"].as_str() == Some(&dev) && tem_mount {
                    return Ok(json!({"ok": true, "mountpoint": drv["mountpoint"]}));
                }
            }
        }
        let mp = mount_root().join(format!("media-{kname}"));
        let _ = fs::create_dir_all(&mp);
        let (rc, _, err) = run(&["mount", "-o", "ro", &dev, &mp.to_string_lossy()], Duration::from_secs(15));
        if rc != 0 {
            let msg = err.trim();
            return Err(MediaError::Runtime(if msg.is_empty() {
                format!("Não foi possível montar {dev} (há um disco inserido?).")
            } else {
                msg.to_string()
            }));
        }
        return Ok(json!({"ok": true, "mountpoint": mp.to_string_lossy()}));
    }

    if action == "umount" {
        let (rc, _, err) = run(&["umount", &dev], Duration::from_secs(15));
        if rc != 0 {
            let msg = err.trim();
            return Err(MediaError::Runtime(if msg.is_empty() {
                format!("Falha ao desmontar {dev}.")
            } else {
                msg.to_string()
            }));
        }
        return Ok(json!({"ok": true}));
    }

    if action == "eject" {
        let _ = run(&["umount", &dev], Duration::from_secs(10));
        let cmd: Vec<&str> = if which("eject") {
            vec!["eject", &dev]
        } else {
            vec!["mt", "-f", &dev, "eject"]
        };
        let (rc, _, err) = run(&cmd, Duration::from_secs(15));
        if rc != 0 {
            let msg = err.trim();
            return Err(MediaError::Runtime(if msg.is_empty() {
                format!("Não foi possível ejetar {dev}.")
            } else {
                msg.to_string()
            }));
        }
        return Ok(json!({"ok": true}));
    }

    if action == "close_tray" {
        if !which("eject") {
            return Err(MediaError::Runtime("Comando 'eject' não encontrado no servidor.".into()));
        }
        let (rc, _, err) = run(&["eject", "-t", &dev], Duration::from_secs(15));
        if rc != 0 {
            let msg = err.trim();
            return Err(MediaError::Runtime(if msg.is_empty() {
                format!("Não foi possível fechar a bandeja de {dev}.")
            } else {
                msg.to_string()
            }));
        }
        return Ok(json!({"ok": true}));
    }

    Err(MediaError::Value("Ação óptica inválida.".into()))
}

pub fn lto_quick_status(device: &str) -> Result<Value, MediaError> {
    let dev = validate_lto_device(device)?;
    if !which("mt") {
        return Err(MediaError::Runtime(
            "Pacote 'mt-st' (comando mt) não instalado no servidor.".into(),
        ));
    }
    let (rc, out, err) = run(&["mt", "-f", &dev, "status"], Duration::from_secs(10));
    let texto = if out.is_empty() { err.as_str() } else { out.as_str() };
    let mut status = parse_mt_status(Some(texto));
    if rc != 0 && status["raw"].as_str().unwrap_or("").is_empty() {
        let msg = err.trim();
        return Err(MediaError::Runtime(if msg.is_empty() {
            format!("Falha ao consultar {dev}.")
        } else {
            msg.to_string()
        }));
    }
    // `status` volta com o dispositivo no mesmo objeto do Python.
    let _ = &mut status;
    Ok(json!({"device": dev, "status": status}))
}

// --------------------------------------------------------------------------
// Helpers de enfileiramento
// --------------------------------------------------------------------------
fn resolve_lax(p: &str) -> PathBuf {
    let path = Path::new(p);
    if let Ok(c) = fs::canonicalize(path) {
        return c;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    // Como `Path.resolve()`: resolve o que existe (inclusive link simbólico do
    // diretório pai) e normaliza lexicalmente o restante.
    if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) {
        if let Ok(cp) = fs::canonicalize(parent) {
            return cp.join(name);
        }
    }
    let mut out = PathBuf::from("/");
    for comp in abs.components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    out
}

fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\x00"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn safe_volume_label(label: &str) -> String {
    let limpo = Regex::new(r"[^A-Za-z0-9_-]+")
        .unwrap()
        .replace_all(label.trim(), "_")
        .trim_matches('_')
        .to_string();
    let cortado: String = limpo.chars().take(32).collect();
    if cortado.is_empty() { "COBALTDECK".into() } else { cortado }
}

fn optional_int(v: Option<&Value>, label: &str, low: i64, high: i64) -> Result<Option<i64>, MediaError> {
    let Some(v) = v else { return Ok(None) };
    if v.is_null() {
        return Ok(None);
    }
    // O FastAPI/Pydantic (modo lax) já converteu o JSON antes de chegar ao
    // Python: true→1, "8"→8 e 8.0→8; 8.7, "8.5", "1e3" etc. viram 422.
    let numero = match v {
        Value::Bool(b) => {
            if *b {
                1
            } else {
                0
            }
        }
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                if u <= i64::MAX as u64 {
                    u as i64
                } else {
                    return Err(MediaError::Value(format!("{label} inválido.")));
                }
            } else if let Some(f) = n.as_f64() {
                if f.is_finite()
                    && f.fract() == 0.0
                    && f >= i64::MIN as f64
                    && f <= i64::MAX as f64
                {
                    f as i64
                } else {
                    return Err(MediaError::Value(format!("{label} inválido.")));
                }
            } else {
                return Err(MediaError::Value(format!("{label} inválido.")));
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if let Ok(i) = t.parse::<i64>() {
                i
            } else if let Some((inteiro, frac)) = t.split_once('.') {
                // "8.0"/"-8.00" → 8/-8; "1e3" e "8.5" continuam inválidos.
                if !inteiro.is_empty()
                    && !frac.is_empty()
                    && frac.chars().all(|c| c == '0')
                    && !inteiro.contains(['e', 'E'])
                {
                    match inteiro.parse::<i64>() {
                        Ok(i) => i,
                        Err(_) => return Err(MediaError::Value(format!("{label} inválido."))),
                    }
                } else {
                    return Err(MediaError::Value(format!("{label} inválido.")));
                }
            } else {
                return Err(MediaError::Value(format!("{label} inválido.")));
            }
        }
        _ => return Err(MediaError::Value(format!("{label} inválido."))),
    };
    if !(low..=high).contains(&numero) {
        return Err(MediaError::Value(format!(
            "{label}: use um valor entre {low} e {high}."
        )));
    }
    Ok(Some(numero))
}

fn clean_tape_members(members: &[String]) -> Result<Vec<String>, MediaError> {
    let mut limpos = Vec::new();
    for raw in members {
        let member = raw.trim().to_string();
        let tem_pai = Path::new(&member)
            .components()
            .any(|c| matches!(c, Component::ParentDir));
        if member.is_empty() || member.starts_with('/') || member.contains('\0') || tem_pai {
            return Err(MediaError::Value(format!(
                "Caminho inválido dentro da fita: {}",
                py_repr(raw)
            )));
        }
        limpos.push(member);
    }
    Ok(limpos)
}

fn somar_arvore(dir: &Path, bytes: &mut u64, arquivos: &mut u64) {
    let Ok(entradas) = fs::read_dir(dir) else { return };
    for entrada in entradas.filter_map(|e| e.ok()) {
        let caminho = entrada.path();
        let symlink = entrada.file_type().map(|t| t.is_symlink()).unwrap_or(false);
        let meta = match fs::metadata(&caminho) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_dir() && !symlink {
            somar_arvore(&caminho, bytes, arquivos);
        } else if !meta.is_dir() {
            *bytes += meta.len();
            *arquivos += 1;
        }
    }
}

fn sum_local_sources(sources: &[String]) -> Result<(Vec<String>, u64, u64), MediaError> {
    let mut paths = Vec::new();
    let mut total_bytes = 0u64;
    let mut total_files = 0u64;
    for src in sources {
        let p = resolve_lax(src);
        if !p.exists() {
            return Err(MediaError::NotFound(format!("Caminho não encontrado: {src}")));
        }
        paths.push(p.display().to_string());
        let symlink = fs::symlink_metadata(&p).map(|m| m.file_type().is_symlink()).unwrap_or(false);
        let meta = fs::metadata(&p)
            .map_err(|e| MediaError::Runtime(files::py_os_error(&e, Some(&p))))?;
        if meta.is_dir() && !symlink {
            somar_arvore(&p, &mut total_bytes, &mut total_files);
        } else {
            total_bytes += meta.len();
            total_files += 1;
        }
    }
    Ok((paths, total_bytes, total_files))
}

fn comando_lto_read(device: &str, params: &Value) -> Vec<String> {
    let mut cmd = vec![
        "tar".to_string(),
        "-xvf".to_string(),
        device.to_string(),
        "-C".to_string(),
        params["dst_dir"].as_str().unwrap_or("").to_string(),
        "--no-same-owner".into(),
        "--no-same-permissions".into(),
        "--keep-old-files".into(),
        "--keep-directory-symlink".into(),
    ];
    if let Some(b) = params["block_factor"].as_i64() {
        if b != 0 {
            cmd.push("-b".into());
            cmd.push(b.to_string());
        }
    }
    let members: Vec<String> = params["members"]
        .as_array()
        .map(|a| a.iter().filter_map(|m| m.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    if !members.is_empty() {
        cmd.push("--".into());
        cmd.extend(members);
    }
    cmd
}

fn comando_lto_write_tar(device: &str, sources: &[String], params: &Value) -> Vec<String> {
    let mut cmd = vec!["tar".to_string(), "-cvf".to_string(), device.to_string()];
    if let Some(b) = params["block_factor"].as_i64() {
        if b != 0 {
            cmd.push("-b".into());
            cmd.push(b.to_string());
        }
    }
    for src in sources {
        let sp = Path::new(src);
        let name = sp.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let arcname = if name.starts_with('-') { format!("./{name}") } else { name };
        if let Some(parent) = sp.parent() {
            cmd.push("-C".into());
            cmd.push(parent.display().to_string());
            cmd.push(arcname);
        }
    }
    cmd
}

fn file_name_str(p: &str) -> String {
    Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

// --------------------------------------------------------------------------
// Fila de tarefas (MediaJobManager)
// --------------------------------------------------------------------------
struct Inner {
    jobs: HashMap<String, Map<String, Value>>,
    /// Ordem de inserção (como o `dict` do Python), usada em `_save` e `list_jobs`.
    order: Vec<String>,
    cancels: HashMap<String, Arc<AtomicBool>>,
    procs: HashMap<String, i32>,
    dev_locks: HashMap<String, Arc<Mutex<()>>>,
    last_flush: Option<Instant>,
    path: PathBuf,
}

impl Inner {
    fn new(path: PathBuf) -> Self {
        let mut inner = Self {
            jobs: HashMap::new(),
            order: Vec::new(),
            cancels: HashMap::new(),
            procs: HashMap::new(),
            dev_locks: HashMap::new(),
            last_flush: None,
            path,
        };
        inner.load();
        inner
    }

    /// `_save`: últimos 60 por ordem de criação (throttle de 1 s, atômico).
    fn save(&mut self, force: bool) {
        let t = Instant::now();
        if !force && self.last_flush.map(|f| t.duration_since(f).as_secs_f64() < 1.0).unwrap_or(false) {
            return;
        }
        self.last_flush = Some(t);
        let inicio = self.order.len().saturating_sub(MAX_PERSISTIDOS);
        let lista: Vec<&Map<String, Value>> = self.order[inicio..]
            .iter()
            .filter_map(|id| self.jobs.get(id))
            .collect();
        let Ok(texto) = serde_json::to_string_pretty(&lista) else { return };
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = self.path.with_extension("tmp");
        if fs::write(&tmp, texto).is_ok() {
            let _ = fs::rename(&tmp, &self.path);
        }
    }

    /// `_load`: últimos 60; queued/running viram erro de reinício.
    fn load(&mut self) {
        let Ok(texto) = fs::read_to_string(&self.path) else { return };
        let Ok(entradas) = serde_json::from_str::<Vec<Value>>(&texto) else { return };
        let total = entradas.len();
        let inicio = total.saturating_sub(MAX_PERSISTIDOS);
        for v in entradas.into_iter().skip(inicio) {
            let Some(obj) = v.as_object() else { continue };
            let Some(id) = obj.get("id").and_then(Value::as_str) else { continue };
            if id.is_empty() {
                continue;
            }
            let mut job = obj.clone();
            let status = job.get("status").and_then(Value::as_str).unwrap_or("");
            if status == "queued" || status == "running" {
                job.insert("status".into(), json!("error"));
                job.insert("error".into(), json!("Interrompida pelo reinício do servidor."));
                job.insert("finished_at".into(), json!(agora()));
            }
            if !self.jobs.contains_key(id) {
                self.order.push(id.to_string());
            }
            self.jobs.insert(id.to_string(), job);
        }
    }
}

fn trava(inner: &Arc<Mutex<Inner>>) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(PoisonError::into_inner)
}

fn atualiza(inner: &Arc<Mutex<Inner>>, id: &str, force: bool, campos: &[(&str, Value)]) {
    let mut g = trava(inner);
    if let Some(job) = g.jobs.get_mut(id) {
        for (k, v) in campos {
            job.insert((*k).to_string(), v.clone());
        }
        g.save(force);
    }
}

fn set_campo(inner: &Arc<Mutex<Inner>>, id: &str, key: &str, value: Value, force: bool) {
    atualiza(inner, id, force, &[(key, value)]);
}

fn append_log(inner: &Arc<Mutex<Inner>>, id: &str, line: &str) {
    let clean = line.trim_end_matches(['\r', '\n']);
    if clean.is_empty() {
        return;
    }
    let corte: String = clean.chars().take(LOG_CHARS).collect();
    let mut g = trava(inner);
    let Some(job) = g.jobs.get_mut(id) else { return };
    let logs = job.entry("logs".to_string()).or_insert_with(|| json!([]));
    if let Some(arr) = logs.as_array_mut() {
        arr.push(json!(corte));
        if arr.len() > LOGS_MAX {
            let excesso = arr.len() - LOGS_MAX;
            arr.drain(0..excesso);
        }
    }
    g.save(false);
}

fn device_lock(inner: &Arc<Mutex<Inner>>, device: &str) -> Arc<Mutex<()>> {
    let mut g = trava(inner);
    g.dev_locks
        .entry(device.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn job_snapshot(inner: &Arc<Mutex<Inner>>, id: &str) -> Option<Value> {
    let g = trava(inner);
    g.jobs.get(id).map(|j| Value::Object(j.clone()))
}

fn terminar_pid(pid: i32) {
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
}

fn run_subprocess(
    inner: &Arc<Mutex<Inner>>,
    job_id: &str,
    cmd: &[String],
    cancel: &Arc<AtomicBool>,
    mut on_line: impl FnMut(&str),
) -> Result<Vec<String>, MediaError> {
    if cmd.is_empty() {
        return Err(MediaError::Runtime("comando vazio".into()));
    }
    let (leitor, escritor) = UnixStream::pair()
        .map_err(|e| MediaError::Runtime(files::py_os_error(&e, None)))?;
    let escritor2 = escritor
        .try_clone()
        .map_err(|e| MediaError::Runtime(files::py_os_error(&e, None)))?;
    let w1: OwnedFd = escritor.into();
    let w2: OwnedFd = escritor2.into();
    let mut child = Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdout(Stdio::from(w1))
        .stderr(Stdio::from(w2))
        .spawn()
        .map_err(|e| MediaError::Runtime(files::py_os_error(&e, Some(Path::new(&cmd[0])))))?;
    let pid = child.id() as i32;
    {
        let mut g = trava(inner);
        g.procs.insert(job_id.to_string(), pid);
    }

    let resultado = (|| -> Result<Vec<String>, MediaError> {
        let mut linhas = Vec::new();
        let mut reader = BufReader::new(leitor);
        let mut buf = Vec::new();
        loop {
            if cancel.load(Ordering::Relaxed) {
                terminar_pid(pid);
                let _ = child.wait();
                return Err(MediaError::Cancelled);
            }
            buf.clear();
            let n = match reader.read_until(b'\n', &mut buf) {
                Ok(n) => n,
                Err(e) => {
                    let _ = child.wait();
                    return Err(MediaError::Runtime(files::py_os_error(&e, None)));
                }
            };
            if n == 0 {
                break;
            }
            // `errors="replace"` do Python: bytes inválidos não abortam o job.
            let texto = String::from_utf8_lossy(&buf);
            let linha = texto.trim_end_matches(['\r', '\n']).to_string();
            linhas.push(linha.clone());
            append_log(inner, job_id, &linha);
            on_line(&linha);
        }
        let status = child
            .wait()
            .map_err(|e| MediaError::Runtime(files::py_os_error(&e, None)))?;
        if cancel.load(Ordering::Relaxed) {
            return Err(MediaError::Cancelled);
        }
        let rc = codigo_saida(status);
        if rc != 0 {
            let inicio = linhas.len().saturating_sub(5);
            let cauda = linhas[inicio..].join("\n");
            let cauda = cauda.trim();
            return Err(MediaError::Runtime(if cauda.is_empty() {
                format!("Comando saiu com código {rc}.")
            } else {
                cauda.to_string()
            }));
        }
        Ok(linhas)
    })();

    {
        let mut g = trava(inner);
        g.procs.remove(job_id);
    }
    resultado
}

fn progresso_burn(inner: &Arc<Mutex<Inner>>, id: &str, total: u64, line: &str) {
    let Some(c) = re_pct().captures(line) else { return };
    let valor: f64 = c
        .get(1)
        .map(|m| m.as_str().replace(',', ".").parse().unwrap_or(0.0))
        .unwrap_or(0.0);
    let pct = round_int(valor).min(99);
    let done = if total > 0 {
        round_int(total as f64 * (pct as f64 / 100.0))
    } else {
        0
    };
    let atual: String = line.trim().chars().take(120).collect();
    atualiza(
        inner,
        id,
        false,
        &[
            ("progress", json!(pct)),
            ("bytes_done", json!(done)),
            ("current_file", json!(atual)),
        ],
    );
}

fn finish(inner: &Arc<Mutex<Inner>>, id: &str, status: &str, erro: Option<String>, extras: &[(&str, Value)]) {
    let mut g = trava(inner);
    let Some(job) = g.jobs.get_mut(id) else { return };
    job.insert("status".into(), json!(status));
    job.insert("finished_at".into(), json!(agora()));
    job.insert("speed_bps".into(), json!(0));
    if let Some(e) = erro {
        job.insert("error".into(), json!(e));
    }
    for (k, v) in extras {
        job.insert((*k).to_string(), v.clone());
    }
    g.save(true);
}

fn run_job(inner: Arc<Mutex<Inner>>, id: String) {
    let (kind, device, params, user, cancel) = {
        let g = trava(&inner);
        let Some(cancel) = g.cancels.get(&id).cloned() else { return };
        let Some(job) = g.jobs.get(&id) else { return };
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        (
            job.get("kind").and_then(Value::as_str).unwrap_or("").to_string(),
            job.get("device").and_then(Value::as_str).unwrap_or("").to_string(),
            job.get("params").cloned().unwrap_or_else(|| json!({})),
            job.get("user").and_then(Value::as_str).unwrap_or("").to_string(),
            cancel,
        )
    };

    let lock = device_lock(&inner, &device);
    let _guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    if cancel.load(Ordering::Relaxed) {
        finish(&inner, &id, "cancelled", Some("Cancelada pelo usuário.".into()), &[]);
        return;
    }
    atualiza(
        &inner,
        &id,
        true,
        &[("status", json!("running")), ("started_at", json!(agora()))],
    );

    let resultado = match kind.as_str() {
        "lto_mt" => exec_lto_mt(&inner, &id, &device, &params, &cancel),
        "lto_list" => exec_lto_list(&inner, &id, &device, &params, &cancel),
        "lto_read" => exec_lto_read(&inner, &id, &device, &params, &cancel),
        "lto_write" => exec_lto_write(&inner, &id, &device, &params, &cancel),
        "optical_read_iso" => exec_optical_read_iso(&inner, &id, &device, &params, &user, &cancel),
        "optical_write_iso" => exec_optical_write_iso(&inner, &id, &device, &params, &cancel),
        "optical_write_files" => exec_optical_write_files(&inner, &id, &device, &params, &cancel),
        "optical_blank" => exec_optical_blank(&inner, &id, &device, &params, &cancel),
        _ => Err(MediaError::Runtime(format!("Tipo de tarefa desconhecido: {kind}"))),
    };

    match resultado {
        Ok(()) => finish(
            &inner,
            &id,
            "done",
            None,
            &[("progress", json!(100)), ("current_file", json!(""))],
        ),
        Err(MediaError::Cancelled) => {
            finish(&inner, &id, "cancelled", Some("Cancelada pelo usuário.".into()), &[])
        }
        Err(exc) => finish(&inner, &id, "error", Some(exc.message()), &[]),
    }
}

fn exec_lto_mt(
    inner: &Arc<Mutex<Inner>>,
    id: &str,
    device: &str,
    params: &Value,
    cancel: &Arc<AtomicBool>,
) -> Result<(), MediaError> {
    let action = params["action"].as_str().unwrap_or("");
    let cmd = vec!["mt".into(), "-f".into(), device.to_string(), action.to_string()];
    run_subprocess(inner, id, &cmd, cancel, |_| {}).map(|_| ())
}

fn exec_lto_list(
    inner: &Arc<Mutex<Inner>>,
    id: &str,
    device: &str,
    params: &Value,
    cancel: &Arc<AtomicBool>,
) -> Result<(), MediaError> {
    if params["rewind_first"].as_bool().unwrap_or(true) {
        append_log(inner, id, &format!("Rebobinando {device}…"));
        run_subprocess(
            inner,
            id,
            &["mt".into(), "-f".into(), device.to_string(), "rewind".into()],
            cancel,
            |_| {},
        )?;
    }
    let mut cmd = vec!["tar".into(), "-tvf".into(), device.to_string()];
    if let Some(b) = params["block_factor"].as_i64() {
        if b != 0 {
            cmd.push("-b".into());
            cmd.push(b.to_string());
        }
    }
    let mut contagem = 0usize;
    let linhas = run_subprocess(inner, id, &cmd, cancel, |line| {
        let limpa = line.trim();
        if re_tar_line().is_match(limpa) {
            contagem += 1;
            if contagem % 25 == 0 {
                let atual: String = limpa.chars().take(120).collect();
                atualiza(
                    inner,
                    id,
                    false,
                    &[("files_done", json!(contagem)), ("current_file", json!(atual))],
                );
            }
        }
    })?;
    let entries = parse_tar_listing(&linhas.join("\n"), 2000);
    atualiza(
        inner,
        id,
        true,
        &[
            ("entries", Value::Array(entries.clone())),
            ("files_done", json!(entries.len())),
            ("files_total", json!(entries.len())),
        ],
    );
    Ok(())
}

fn exec_lto_read(
    inner: &Arc<Mutex<Inner>>,
    id: &str,
    device: &str,
    params: &Value,
    cancel: &Arc<AtomicBool>,
) -> Result<(), MediaError> {
    if params["rewind_first"].as_bool().unwrap_or(true) {
        append_log(inner, id, &format!("Rebobinando {device}…"));
        run_subprocess(
            inner,
            id,
            &["mt".into(), "-f".into(), device.to_string(), "rewind".into()],
            cancel,
            |_| {},
        )?;
    }
    let cmd = comando_lto_read(device, params);
    let mut feitos = 0u64;
    run_subprocess(inner, id, &cmd, cancel, |line| {
        let nome = line.trim();
        if !nome.is_empty() {
            feitos += 1;
            atualiza(
                inner,
                id,
                false,
                &[("files_done", json!(feitos)), ("current_file", json!(nome))],
            );
        }
    })?;
    Ok(())
}

fn exec_lto_write(
    inner: &Arc<Mutex<Inner>>,
    id: &str,
    device: &str,
    params: &Value,
    cancel: &Arc<AtomicBool>,
) -> Result<(), MediaError> {
    let mt_op = if params["mode"].as_str() == Some("overwrite") { "rewind" } else { "eod" };
    append_log(inner, id, &format!("Posicionando fita ({mt_op})…"));
    run_subprocess(
        inner,
        id,
        &["mt".into(), "-f".into(), device.to_string(), mt_op.to_string()],
        cancel,
        |_| {},
    )?;

    let sources: Vec<String> = params["sources"]
        .as_array()
        .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let cmd = comando_lto_write_tar(device, &sources, params);
    let mut roots: HashMap<String, PathBuf> = HashMap::new();
    for src in &sources {
        let sp = Path::new(src);
        if let Some(name) = sp.file_name().map(|n| n.to_string_lossy().into_owned()) {
            roots.insert(name, sp.parent().unwrap_or(Path::new("/")).to_path_buf());
        }
    }

    let total = params["bytes_total"].as_u64().unwrap_or(0);
    let mut bytes_done = 0u64;
    let mut files_done = 0u64;
    let mut last_t = Instant::now();
    let mut last_b = 0u64;
    let mut speed = 0u64;

    run_subprocess(inner, id, &cmd, cancel, |line| {
        let nome = line.trim();
        if nome.is_empty() {
            return;
        }
        files_done += 1;
        let arquivado = nome.strip_prefix("./").unwrap_or(nome);
        let head = arquivado.split('/').next().unwrap_or(arquivado);
        if let Some(base) = roots.get(head) {
            let fp = base.join(arquivado.trim_end_matches('/'));
            if fp.is_file() {
                if let Ok(m) = fs::metadata(&fp) {
                    bytes_done += m.len();
                }
            }
        }
        let pct = if total > 0 {
            round_int((bytes_done as f64 / total as f64) * 100.0).min(99)
        } else {
            0
        };
        let agora_m = Instant::now();
        if agora_m.duration_since(last_t).as_secs_f64() >= 0.4 {
            speed = round_int((bytes_done - last_b) as f64 / agora_m.duration_since(last_t).as_secs_f64());
            last_t = agora_m;
            last_b = bytes_done;
        }
        atualiza(
            inner,
            id,
            false,
            &[
                ("files_done", json!(files_done)),
                ("bytes_done", json!(bytes_done)),
                ("progress", json!(pct)),
                ("speed_bps", json!(speed)),
                ("current_file", json!(nome)),
            ],
        );
    })?;
    Ok(())
}

fn exec_optical_read_iso(
    inner: &Arc<Mutex<Inner>>,
    id: &str,
    device: &str,
    params: &Value,
    user: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<(), MediaError> {
    let _ = run(&["umount", device], Duration::from_secs(8));
    let destino = PathBuf::from(params["dst_path"].as_str().unwrap_or(""));
    let mut total = 0u64;
    let (rc, sz_out, _) = run(&["blockdev", "--getsize64", device], Duration::from_secs(4));
    if rc == 0 && !sz_out.trim().is_empty() && sz_out.trim().chars().all(|c| c.is_ascii_digit()) {
        total = sz_out.trim().parse().unwrap_or(0);
    }
    atualiza(
        inner,
        id,
        true,
        &[
            ("bytes_total", json!(total)),
            ("current_file", json!(file_name_str(&destino.to_string_lossy()))),
        ],
    );

    let mut origem = fs::File::open(device)
        .map_err(|e| MediaError::Runtime(files::py_os_error(&e, Some(Path::new(device)))))?;
    let mut saida = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&destino)
        .map_err(|e| MediaError::Runtime(files::py_os_error(&e, Some(&destino))))?;
    let criado = true;

    if total == 0 {
        if let Ok(t) = origem.seek(SeekFrom::End(0)) {
            total = t;
            let _ = origem.seek(SeekFrom::Start(0));
            if total > 0 {
                set_campo(inner, id, "bytes_total", json!(total), true);
            }
        }
    }

    let mut done = 0u64;
    let mut last_t = Instant::now();
    let mut last_b = 0u64;
    let mut chunk = vec![0u8; CHUNK_ISO];
    let resultado = (|| -> Result<(), MediaError> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(MediaError::Cancelled);
            }
            let n = origem
                .read(&mut chunk)
                .map_err(|e| MediaError::Runtime(files::py_os_error(&e, None)))?;
            if n == 0 {
                break;
            }
            saida
                .write_all(&chunk[..n])
                .map_err(|e| MediaError::Runtime(files::py_os_error(&e, Some(&destino))))?;
            done += n as u64;
            let agora_m = Instant::now();
            if agora_m.duration_since(last_t).as_secs_f64() >= 0.4 {
                let speed = round_int((done - last_b) as f64 / agora_m.duration_since(last_t).as_secs_f64());
                let pct = if total > 0 { round_int((done as f64 / total as f64) * 100.0).min(99) } else { 0 };
                last_t = agora_m;
                last_b = done;
                atualiza(
                    inner,
                    id,
                    false,
                    &[
                        ("bytes_done", json!(done)),
                        ("progress", json!(pct)),
                        ("speed_bps", json!(speed)),
                    ],
                );
            }
        }
        Ok(())
    })();

    if let Err(exc) = resultado {
        if criado {
            let _ = fs::remove_file(&destino);
        }
        return Err(exc);
    }
    files::chown_to_user(&destino, user);
    atualiza(
        inner,
        id,
        true,
        &[
            ("bytes_done", json!(done)),
            ("bytes_total", json!(if total == 0 { done } else { total })),
        ],
    );
    Ok(())
}

fn exec_optical_write_iso(
    inner: &Arc<Mutex<Inner>>,
    id: &str,
    device: &str,
    params: &Value,
    cancel: &Arc<AtomicBool>,
) -> Result<(), MediaError> {
    let _ = run(&["umount", device], Duration::from_secs(8));
    let iso = params["iso_path"].as_str().unwrap_or("").to_string();
    let speed = params["speed"].as_i64();
    let eject_after = params["eject_after"].as_bool().unwrap_or(true);
    let total = params["bytes_total"].as_u64().unwrap_or(0);

    let cmd: Vec<String> = if which("xorriso") {
        let mut c = vec![
            "xorriso".into(),
            "-as".into(),
            "cdrecord".into(),
            "-v".into(),
            format!("dev={device}"),
        ];
        if let Some(s) = speed {
            c.push(format!("speed={s}"));
        }
        if eject_after {
            c.push("-eject".into());
        }
        c.push(iso);
        c
    } else if which("wodim") {
        let mut c = vec!["wodim".into(), "-v".into(), format!("dev={device}")];
        if let Some(s) = speed {
            c.push(format!("speed={s}"));
        }
        if eject_after {
            c.push("-eject".into());
        }
        c.push(iso);
        c
    } else if which("growisofs") {
        let mut c = vec!["growisofs".into(), "-dvd-compat".into(), "-Z".into(), format!("{device}={iso}")];
        if let Some(s) = speed {
            c.insert(1, format!("-speed={s}"));
        }
        c
    } else {
        return Err(MediaError::Runtime("Nenhuma ferramenta de gravação encontrada.".into()));
    };

    run_subprocess(inner, id, &cmd, cancel, |line| progresso_burn(inner, id, total, line))?;
    Ok(())
}

fn exec_optical_write_files(
    inner: &Arc<Mutex<Inner>>,
    id: &str,
    device: &str,
    params: &Value,
    cancel: &Arc<AtomicBool>,
) -> Result<(), MediaError> {
    let _ = run(&["umount", device], Duration::from_secs(8));
    let sources: Vec<String> = params["sources"]
        .as_array()
        .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let label = params["volume_label"].as_str().unwrap_or("COBALTDECK");
    let multisession = params["multisession"].as_bool().unwrap_or(false);
    let speed = params["speed"].as_i64();
    let eject_after = params["eject_after"].as_bool().unwrap_or(true);
    let total = params["bytes_total"].as_u64().unwrap_or(0);

    if which("xorriso") {
        let mut cmd: Vec<String> = vec!["xorriso".into(), "-dev".into(), device.to_string()];
        if !multisession {
            cmd.extend(["-blank".into(), "as_needed".into()]);
        }
        cmd.extend(["-volid".into(), label.to_string(), "-rockridge".into(), "on".into(), "-joliet".into(), "on".into()]);
        cmd.extend(["-close".into(), if multisession { "off".into() } else { "on".into() }]);
        if let Some(s) = speed {
            cmd.extend(["-speed".into(), s.to_string()]);
        }
        for src in &sources {
            cmd.extend(["-map".into(), src.clone(), format!("/{}", file_name_str(src))]);
        }
        cmd.push("-commit".into());
        if eject_after {
            cmd.extend(["-eject".into(), "all".into()]);
        }
        run_subprocess(inner, id, &cmd, cancel, |line| progresso_burn(inner, id, total, line))?;
        return Ok(());
    }

    if which("growisofs") {
        let flag = if multisession { "-M" } else { "-Z" };
        let mut cmd: Vec<String> = vec![
            "growisofs".into(),
            flag.into(),
            device.to_string(),
            "-R".into(),
            "-J".into(),
            "-V".into(),
            label.to_string(),
            "-graft-points".into(),
        ];
        if let Some(s) = speed {
            cmd.insert(1, format!("-speed={s}"));
        }
        for src in &sources {
            cmd.push(format!("{}={}", file_name_str(src), src));
        }
        run_subprocess(inner, id, &cmd, cancel, |line| progresso_burn(inner, id, total, line))?;
        if eject_after && which("eject") {
            let _ = run(&["eject", device], Duration::from_secs(10));
        }
        return Ok(());
    }

    // Fallback: genisoimage + wodim, com ISO temporário.
    let tmp = std::env::temp_dir().join(format!(
        "painel-iso-{}.iso",
        (0..8).map(|_| format!("{:02x}", rand::random::<u8>())).collect::<String>()
    ));
    if let Ok(f) = OpenOptions::new().write(true).create_new(true).open(&tmp) {
        drop(f);
    }
    let resultado = (|| -> Result<(), MediaError> {
        let mut mk: Vec<String> = vec![
            "genisoimage".into(),
            "-R".into(),
            "-J".into(),
            "-V".into(),
            label.to_string(),
            "-graft-points".into(),
            "-o".into(),
            tmp.to_string_lossy().into_owned(),
        ];
        for src in &sources {
            mk.push(format!("{}={}", file_name_str(src), src));
        }
        append_log(inner, id, "Gerando imagem ISO temporária…");
        run_subprocess(inner, id, &mk, cancel, |_| {})?;

        let mut burn: Vec<String> = vec!["wodim".into(), "-v".into(), format!("dev={device}")];
        if multisession {
            burn.push("-multi".into());
        }
        if let Some(s) = speed {
            burn.push(format!("speed={s}"));
        }
        if eject_after {
            burn.push("-eject".into());
        }
        burn.push(tmp.to_string_lossy().into_owned());
        let tamanho = fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
        run_subprocess(inner, id, &burn, cancel, |line| progresso_burn(inner, id, tamanho, line))?;
        Ok(())
    })();
    let _ = fs::remove_file(&tmp);
    resultado
}

fn exec_optical_blank(
    inner: &Arc<Mutex<Inner>>,
    id: &str,
    device: &str,
    params: &Value,
    cancel: &Arc<AtomicBool>,
) -> Result<(), MediaError> {
    let _ = run(&["umount", device], Duration::from_secs(8));
    let mode = params["mode"].as_str().unwrap_or("fast");
    let cmd: Vec<String> = if which("xorriso") {
        vec![
            "xorriso".into(),
            "-dev".into(),
            device.to_string(),
            "-blank".into(),
            if mode == "fast" { "fast".into() } else { "all".into() },
        ]
    } else {
        vec!["wodim".into(), "-v".into(), format!("dev={device}"), format!("blank={mode}")]
    };
    run_subprocess(inner, id, &cmd, cancel, |line| progresso_burn(inner, id, 0, line))?;
    Ok(())
}

// --------------------------------------------------------------------------
// Gestor
// --------------------------------------------------------------------------
pub struct MediaManager {
    inner: Arc<Mutex<Inner>>,
    semaforo: Arc<tokio::sync::Semaphore>,
}

impl MediaManager {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::new(data_dir.join("media_jobs.json")))),
            semaforo: Arc::new(tokio::sync::Semaphore::new(WORKERS)),
        }
    }

    pub fn list_jobs(&self) -> Vec<Value> {
        let g = trava(&self.inner);
        let mut jobs: Vec<&Map<String, Value>> = g
            .order
            .iter()
            .filter_map(|id| g.jobs.get(id))
            .collect();
        jobs.sort_by(|a, b| {
            let x = a.get("created_at").and_then(Value::as_f64).unwrap_or(0.0);
            let y = b.get("created_at").and_then(Value::as_f64).unwrap_or(0.0);
            y.partial_cmp(&x).unwrap_or(std::cmp::Ordering::Equal)
        });
        jobs.iter().take(LISTA_MAX).map(|j| Value::Object((*j).clone())).collect()
    }

    pub fn get_job(&self, id: &str) -> Result<Value, MediaError> {
        job_snapshot(&self.inner, id).ok_or_else(|| MediaError::NotFound("Tarefa não encontrada.".into()))
    }

    pub fn clear_finished(&self) -> Value {
        let mut g = trava(&self.inner);
        g.jobs.retain(|_, j| {
            let s = j.get("status").and_then(Value::as_str).unwrap_or("");
            s == "queued" || s == "running"
        });
        let vivos: std::collections::HashSet<String> = g.jobs.keys().cloned().collect();
        g.cancels.retain(|id, _| vivos.contains(id));
        g.save(true);
        json!({"ok": true})
    }

    pub fn cancel(&self, id: &str) -> Result<Value, MediaError> {
        let (pid, snapshot) = {
            let mut g = trava(&self.inner);
            if let Some(ev) = g.cancels.get(id) {
                ev.store(true, Ordering::Relaxed);
            }
            let pid = g.procs.get(id).copied();
            let Some(job) = g.jobs.get_mut(id) else {
                return Err(MediaError::NotFound("Tarefa não encontrada.".into()));
            };
            let mut gravar = false;
            if job.get("status").and_then(Value::as_str) == Some("queued") {
                job.insert("status".into(), json!("cancelled"));
                job.insert("finished_at".into(), json!(agora()));
                gravar = true;
            }
            let snap = Value::Object(job.clone());
            if gravar {
                g.save(true);
            }
            (pid, snap)
        };
        if let Some(pid) = pid {
            // Como `proc.poll() is None`: só termina se ainda estiver vivo.
            unsafe {
                if libc::kill(pid, 0) == 0 {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
        }
        Ok(snapshot)
    }

    fn submit(&self, kind: &str, device: &str, label: &str, user: &str, params: Value) -> Value {
        let id: String = (0..6).map(|_| format!("{:02x}", rand::random::<u8>())).collect();
        let bytes_total = params.get("bytes_total").and_then(Value::as_u64).unwrap_or(0);
        let files_total = params.get("files_total").and_then(Value::as_u64).unwrap_or(0);
        let mut job = Map::new();
        job.insert("id".into(), json!(id));
        job.insert("kind".into(), json!(kind));
        job.insert("device".into(), json!(device));
        job.insert("label".into(), json!(label));
        job.insert("user".into(), json!(user));
        job.insert("params".into(), params);
        job.insert("status".into(), json!("queued"));
        job.insert("progress".into(), json!(0));
        job.insert("bytes_done".into(), json!(0));
        job.insert("bytes_total".into(), json!(bytes_total));
        job.insert("files_done".into(), json!(0));
        job.insert("files_total".into(), json!(files_total));
        job.insert("current_file".into(), json!(""));
        job.insert("speed_bps".into(), json!(0));
        job.insert("logs".into(), json!([]));
        job.insert("entries".into(), json!([]));
        job.insert("created_at".into(), json!(agora()));
        job.insert("started_at".into(), Value::Null);
        job.insert("finished_at".into(), Value::Null);
        job.insert("error".into(), Value::Null);

        {
            let mut g = trava(&self.inner);
            g.jobs.insert(id.clone(), job.clone());
            g.order.push(id.clone());
            g.cancels.insert(id.clone(), Arc::new(AtomicBool::new(false)));
            g.save(true);
        }

        let inner = self.inner.clone();
        let semaforo = self.semaforo.clone();
        tokio::spawn(async move {
            let Ok(_perm) = semaforo.acquire().await else { return };
            let _ = tokio::task::spawn_blocking(move || run_job(inner, id)).await;
        });
        Value::Object(job)
    }

    pub fn enqueue_lto_control(&self, device: &str, action: &str, user: &str) -> Result<Value, MediaError> {
        let dev = validate_lto_device(device)?;
        let permitidas = ["rewind", "eod", "retension", "fsf", "bsf", "erase", "offline"];
        if !permitidas.contains(&action) {
            return Err(MediaError::Value("Ação LTO inválida.".into()));
        }
        if !which("mt") {
            return Err(MediaError::Runtime(
                "Comando 'mt' não encontrado. Instale o pacote 'mt-st'.".into(),
            ));
        }
        let rotulo = match action {
            "rewind" => "Rebobinar fita",
            "eod" => "Ir ao fim dos dados (EOD)",
            "retension" => "Retensionar fita",
            "fsf" => "Avançar 1 marca (FSF)",
            "bsf" => "Voltar 1 marca (BSF)",
            "erase" => "Apagar fita LTO",
            "offline" => "Ejetar fita",
            _ => unreachable!(),
        };
        Ok(self.submit(
            "lto_mt",
            &dev,
            &format!("{rotulo} ({dev})"),
            user,
            json!({"action": action}),
        ))
    }

    pub fn enqueue_lto_list(
        &self,
        device: &str,
        rewind_first: bool,
        block_factor: Option<&Value>,
        user: &str,
    ) -> Result<Value, MediaError> {
        let dev = validate_lto_device(device)?;
        let bf = optional_int(block_factor, "Fator de bloco", 1, 4096)?;
        if !which("tar") {
            return Err(MediaError::Runtime("Comando 'tar' não encontrado no servidor.".into()));
        }
        if rewind_first && !which("mt") {
            return Err(MediaError::Runtime(
                "Comando 'mt' não encontrado. Instale o pacote 'mt-st'.".into(),
            ));
        }
        Ok(self.submit(
            "lto_list",
            &dev,
            &format!("Ler índice da fita ({dev})"),
            user,
            json!({"rewind_first": rewind_first, "block_factor": bf}),
        ))
    }

    pub fn enqueue_lto_read(
        &self,
        device: &str,
        dst_dir: &str,
        rewind_first: bool,
        members: Vec<String>,
        block_factor: Option<&Value>,
        user: &str,
    ) -> Result<Value, MediaError> {
        let dev = validate_lto_device(device)?;
        let bf = optional_int(block_factor, "Fator de bloco", 1, 4096)?;
        let dst = resolve_lax(dst_dir);
        if !dst.is_dir() {
            return Err(MediaError::Value(
                "A pasta de destino precisa existir no servidor.".into(),
            ));
        }
        if !which("tar") {
            return Err(MediaError::Runtime("Comando 'tar' não encontrado no servidor.".into()));
        }
        if rewind_first && !which("mt") {
            return Err(MediaError::Runtime(
                "Comando 'mt' não encontrado. Instale o pacote 'mt-st'.".into(),
            ));
        }
        let membros = clean_tape_members(&members)?;
        Ok(self.submit(
            "lto_read",
            &dev,
            &format!("Ler LTO {dev} → {}", dst.display()),
            user,
            json!({
                "dst_dir": dst.display().to_string(),
                "rewind_first": rewind_first,
                "members": membros,
                "block_factor": bf,
            }),
        ))
    }

    pub fn enqueue_lto_write(
        &self,
        device: &str,
        sources: Vec<String>,
        mode: &str,
        block_factor: Option<&Value>,
        user: &str,
    ) -> Result<Value, MediaError> {
        let dev = validate_lto_device(device)?;
        let bf = optional_int(block_factor, "Fator de bloco", 1, 4096)?;
        if mode != "append" && mode != "overwrite" {
            return Err(MediaError::Value(
                "Modo inválido: use 'append' (anexar) ou 'overwrite' (sobrescrever do início).".into(),
            ));
        }
        if sources.is_empty() {
            return Err(MediaError::Value(
                "Selecione ao menos um arquivo ou pasta para gravar na fita.".into(),
            ));
        }
        if !which("tar") || !which("mt") {
            return Err(MediaError::Runtime(
                "É necessário ter 'tar' e 'mt-st' instalados no servidor.".into(),
            ));
        }
        let (paths, bytes, files) = sum_local_sources(&sources)?;
        let inicio = if mode == "overwrite" { "início" } else { "anexar" };
        Ok(self.submit(
            "lto_write",
            &dev,
            &format!("Gravar {} item(ns) em {dev} ({inicio})", paths.len()),
            user,
            json!({
                "sources": paths,
                "mode": mode,
                "block_factor": bf,
                "bytes_total": bytes,
                "files_total": files,
            }),
        ))
    }

    pub fn enqueue_optical_read_iso(
        &self,
        device: &str,
        dst_dir: &str,
        filename: &str,
        user: &str,
    ) -> Result<Value, MediaError> {
        let dev = validate_optical_device(device)?;
        let dst = resolve_lax(dst_dir);
        if !dst.is_dir() {
            return Err(MediaError::Value(
                "A pasta de destino precisa existir no servidor.".into(),
            ));
        }
        let base = if filename.is_empty() { "disco.iso" } else { filename };
        let mut name = files::validate_entry_name(base).map_err(MediaError::Value)?;
        if !name.to_lowercase().ends_with(".iso") {
            name.push_str(".iso");
        }
        let out = dst.join(&name);
        if out.exists() {
            return Err(MediaError::Exists(format!("Já existe '{name}' na pasta de destino.")));
        }
        Ok(self.submit(
            "optical_read_iso",
            &dev,
            &format!("Extrair ISO de {dev} → {name}"),
            user,
            json!({"dst_path": out.display().to_string()}),
        ))
    }

    pub fn enqueue_optical_write_iso(
        &self,
        device: &str,
        iso_path: &str,
        speed: Option<&Value>,
        eject_after: bool,
        user: &str,
    ) -> Result<Value, MediaError> {
        let dev = validate_optical_device(device)?;
        let sp = optional_int(speed, "Velocidade de gravação", 1, 64)?;
        let iso = resolve_lax(iso_path);
        if !iso.is_file() {
            return Err(MediaError::NotFound("Arquivo .iso não encontrado.".into()));
        }
        if !which("xorriso") && !which("wodim") && !which("growisofs") {
            return Err(MediaError::Runtime(
                "Nenhuma ferramenta de gravação encontrada. Instale 'xorriso' ou 'dvd+rw-tools'.".into(),
            ));
        }
        let tamanho = fs::metadata(&iso).map(|m| m.len()).unwrap_or(0);
        let nome = file_name_str(&iso.to_string_lossy());
        Ok(self.submit(
            "optical_write_iso",
            &dev,
            &format!("Gravar ISO {nome} em {dev}"),
            user,
            json!({
                "iso_path": iso.display().to_string(),
                "speed": sp,
                "eject_after": eject_after,
                "bytes_total": tamanho,
            }),
        ))
    }

    pub fn enqueue_optical_write_files(
        &self,
        device: &str,
        sources: Vec<String>,
        volume_label: &str,
        multisession: bool,
        speed: Option<&Value>,
        eject_after: bool,
        user: &str,
    ) -> Result<Value, MediaError> {
        let dev = validate_optical_device(device)?;
        let sp = optional_int(speed, "Velocidade de gravação", 1, 64)?;
        if sources.is_empty() {
            return Err(MediaError::Value(
                "Selecione ao menos um arquivo ou pasta para gravar no disco.".into(),
            ));
        }
        let tem_xorriso = which("xorriso");
        let tem_grow = which("growisofs");
        let tem_gen_wodim = which("genisoimage") && which("wodim");
        if !(tem_xorriso || tem_grow || tem_gen_wodim) {
            return Err(MediaError::Runtime(
                "Instale 'xorriso' (recomendado) ou 'growisofs' para gravar arquivos em CD/DVD.".into(),
            ));
        }
        let (paths, bytes, files) = sum_local_sources(&sources)?;
        let label = safe_volume_label(volume_label);
        Ok(self.submit(
            "optical_write_files",
            &dev,
            &format!("Gravar {} item(ns) em {dev} [{label}]", paths.len()),
            user,
            json!({
                "sources": paths,
                "volume_label": label,
                "multisession": multisession,
                "speed": sp,
                "eject_after": eject_after,
                "bytes_total": bytes,
                "files_total": files,
            }),
        ))
    }

    pub fn enqueue_optical_blank(&self, device: &str, mode: &str, user: &str) -> Result<Value, MediaError> {
        let dev = validate_optical_device(device)?;
        if mode != "fast" && mode != "all" {
            return Err(MediaError::Value("Modo inválido: use 'fast' ou 'all'.".into()));
        }
        if !which("xorriso") && !which("wodim") {
            return Err(MediaError::Runtime(
                "Instale 'xorriso' ou 'wodim' para apagar mídia regravável.".into(),
            ));
        }
        let rotulo = if mode == "fast" { "rápido" } else { "completo" };
        Ok(self.submit(
            "optical_blank",
            &dev,
            &format!("Apagar mídia regravável ({dev}, {rotulo})"),
            user,
            json!({"mode": mode}),
        ))
    }
}

// --------------------------------------------------------------------------
// Testes
// --------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_tmp(nome: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cobaltdeck-media-test-{}-{}-{nome}",
            std::process::id(),
            (0..6).map(|_| format!("{:02x}", rand::random::<u8>())).collect::<String>()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn validacao_de_dispositivos() {
        assert_eq!(validate_lto_device("/dev/nst0").unwrap(), "/dev/nst0");
        assert_eq!(validate_lto_device("st1").unwrap(), "/dev/st1");
        assert!(validate_lto_device("/dev/sda").is_err());
        assert!(validate_lto_device("/dev/nst0; rm -rf /").is_err());
        assert_eq!(validate_optical_device("/dev/sr0").unwrap(), "/dev/sr0");
        assert_eq!(validate_optical_device("sr1").unwrap(), "/dev/sr1");
        assert!(validate_optical_device("/dev/nvme0n1").is_err());
    }

    #[test]
    fn parsers_iguais_ao_python() {
        let mt_out = "\n    SCSI 2 tape drive:\n    File number=2, block number=0, partition=0.\n    Tape block size 65536 bytes. Density code 0x5c (LTO-7).\n    General status bits on (41010000):\n     EOF ONLINE WR_PROT IM_REP_EN\n    ";
        let st = parse_mt_status(Some(mt_out));
        assert_eq!(st["online"], json!(true));
        assert_eq!(st["eof"], json!(true));
        assert_eq!(st["write_protected"], json!(true));
        assert_eq!(st["file_number"], json!(2));
        assert_eq!(st["block_number"], json!(0));
        assert_eq!(st["block_size"], json!(65536));
        assert_eq!(st["density"], json!("0x5c"));

        let cd_info = "\n    drive name:             sr0\n    Can write CD-R:         1\n    Can write CD-RW:        1\n    Can read DVD:           1\n    Can write DVD-R:        1\n    Can write DVD-RAM:      0\n    ";
        let caps = parse_cdrom_info(Some(cd_info));
        assert_eq!(caps["sr0"], json!(["CD-R", "CD-RW", "DVD", "DVD-R"]));

        let udev_out = "\n    ID_CDROM_MEDIA=1\n    ID_CDROM_MEDIA_DVD_R=1\n    ID_CDROM_MEDIA_STATE=blank\n    ID_FS_LABEL=BACKUP_2026\n    ID_CDROM_MEDIA_SESSION_COUNT=1\n    ";
        let opt = parse_udev_optical(Some(udev_out));
        assert_eq!(opt["media_present"], json!(true));
        assert_eq!(opt["media_type"], json!("DVD-R"));
        assert_eq!(opt["media_state"], json!("blank"));
        assert_eq!(opt["writable"], json!(true));
        assert_eq!(opt["label"], json!("BACKUP_2026"));

        // `props.get(...) or default`: valor vazio também cai no default.
        let sem_estado = parse_udev_optical(Some("ID_CDROM_MEDIA=1\n"));
        assert_eq!(sem_estado["media_state"], json!("complete"));
        let estado_vazio = parse_udev_optical(Some("ID_CDROM_MEDIA_STATE=\n"));
        assert_eq!(estado_vazio["media_state"], json!("empty"));

        let tar_out = "-rw-r--r-- root/root 1048576 2026-11-29 12:30 backups/db.sql\ndrwxr-xr-x root/root 0 2026-11-29 12:29 backups/\n";
        let entries = parse_tar_listing(tar_out, 2000);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["size"], json!(1048576));
        assert_eq!(entries[0]["is_dir"], json!(false));
        assert_eq!(entries[1]["is_dir"], json!(true));
    }

    #[test]
    fn membros_e_limites_de_fita() {
        assert_eq!(
            clean_tape_members(&["pasta/arquivo.txt".into(), "./outro".into()]).unwrap(),
            vec!["pasta/arquivo.txt".to_string(), "./outro".to_string()]
        );
        for ruim in ["../fora", "/etc/passwd", "pasta/../../fora", ""] {
            let err = clean_tape_members(&[ruim.to_string()]).unwrap_err();
            assert!(err.message().starts_with("Caminho inválido dentro da fita: "));
        }
        assert!(optional_int(Some(&json!(0)), "Fator de bloco", 1, 4096).is_err());
        assert!(optional_int(Some(&json!(65)), "Velocidade", 1, 64).is_err());
        assert_eq!(optional_int(None, "x", 1, 64).unwrap(), None);
        assert_eq!(optional_int(Some(&json!(8)), "x", 1, 64).unwrap(), Some(8));
        // Coerção lax do Pydantic no corpo HTTP: true→1, "8"→8, 8.0→8.
        assert_eq!(optional_int(Some(&json!(true)), "x", 1, 64).unwrap(), Some(1));
        assert_eq!(optional_int(Some(&json!(8.0)), "x", 1, 64).unwrap(), Some(8));
        assert_eq!(optional_int(Some(&json!("8.0")), "x", 1, 64).unwrap(), Some(8));
        assert!(optional_int(Some(&json!(8.7)), "x", 1, 64).is_err());
        assert!(optional_int(Some(&json!("8.5")), "x", 1, 64).is_err());
        assert!(optional_int(Some(&json!("1e3")), "x", 1, 64).is_err());
    }

    #[test]
    fn rotulo_de_volume_seguro() {
        assert_eq!(safe_volume_label("Backup 2026/01"), "Backup_2026_01");
        assert_eq!(safe_volume_label("___"), "COBALTDECK");
        assert_eq!(safe_volume_label(""), "COBALTDECK");
        assert_eq!(safe_volume_label(&"a".repeat(40)).len(), 32);
    }

    #[test]
    fn lto_write_escapa_nome_como_opcao() {
        let dir = fixture_tmp("write");
        let source = dir.join("-arquivo");
        fs::write(&source, b"dados").unwrap();
        let params = json!({"mode": "overwrite", "block_factor": Value::Null});
        let cmd = comando_lto_write_tar("/dev/nst0", &[source.display().to_string()], &params);
        assert!(cmd.contains(&"./-arquivo".to_string()));
        assert!(!cmd.contains(&"-arquivo".to_string()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lto_read_usa_flags_seguras() {
        let params = json!({
            "dst_dir": "/tmp",
            "rewind_first": false,
            "members": [],
            "block_factor": Value::Null,
        });
        let cmd = comando_lto_read("/dev/nst0", &params);
        assert!(cmd.contains(&"--no-same-owner".to_string()));
        assert!(cmd.contains(&"--no-same-permissions".to_string()));
        assert!(cmd.contains(&"--keep-old-files".to_string()));
        assert!(cmd.contains(&"--keep-directory-symlink".to_string()));
    }

    #[test]
    fn copia_iso_nao_sobrescreve_e_remove_em_erro() {
        let dir = fixture_tmp("iso");
        let device = dir.join("disc.bin");
        let payload = b"ISO9660-MOCK-DATA-".repeat(1024);
        fs::write(&device, &payload).unwrap();
        let dst = dir.join("backup.iso");

        let inner = Arc::new(Mutex::new(Inner::new(dir.join("jobs.json"))));
        let mut job = Map::new();
        job.insert("logs".into(), json!([]));
        {
            let mut g = trava(&inner);
            g.jobs.insert("job1".into(), job);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let params = json!({"dst_path": dst.display().to_string()});
        exec_optical_read_iso(&inner, "job1", &device.display().to_string(), &params, "root", &cancel)
            .expect("primeira cópia");
        assert_eq!(fs::read(&dst).unwrap(), payload);

        // Segunda cópia com create_new falha e mantém o arquivo original.
        let err = exec_optical_read_iso(&inner, "job1", &device.display().to_string(), &params, "root", &cancel)
            .unwrap_err();
        assert!(err.message().contains("File exists") || err.message().contains("Já existe"));
        assert_eq!(fs::read(&dst).unwrap(), payload);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_drena_saida_maior_que_o_pipe() {
        // 200 KB > buffer típico de pipe (64 KB): sem drenagem paralela o
        // processo bloquearia e o timeout o mataria.
        let (rc, out, _erro) = run(&["sh", "-c", "yes x | head -c 200000"], Duration::from_secs(5));
        assert_eq!(rc, 0);
        assert_eq!(out.len(), 200000);
    }

    #[test]
    fn acao_optical_invalida() {
        let err = optical_control("/dev/sr0", "xpto").unwrap_err();
        assert_eq!(err.message(), "Ação óptica inválida.");
    }

    #[test]
    fn lto_status_valida_dispositivo() {
        let err = lto_quick_status("/dev/sda").unwrap_err();
        assert!(err.message().starts_with("Dispositivo de fita inválido."));
    }
}
