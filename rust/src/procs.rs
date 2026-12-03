//! Tabela de processos (`app/collectors/procs.py`).
//!
//! O `sysinfo::System` compartilhado é atualizado a cada 1 s pelo amostrador,
//! então `cpu_usage()` aqui já é a média da janela de 1 s — como o psutil.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::sync::{Arc, Mutex, OnceLock};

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

/// Linhas de `/api/processes?sort=cpu|mem&limit=N` — mesmas chaves do Python.
pub fn rows(sys: &Arc<Mutex<System>>, sort: &str, limit: usize) -> Vec<Value> {
    let sys = sys.lock().unwrap();
    let ncpu = sys.cpus().len().max(1) as f64;
    let ram_total = sys.total_memory() as f64;
    let mut out: Vec<Value> = sys
        .processes()
        .values()
        .map(|p| {
            let raw_cpu = p.cpu_usage() as f64;
            let rss = p.memory();
            let vms = p.virtual_memory();
            let threads = p.tasks().map(|t| t.len()).unwrap_or(1);
            let user = p.user_id().map(|u| user_name(**u)).unwrap_or_else(|| "?".to_string());
            json!({
                "pid": p.pid().as_u32(),
                "name": truncate_chars(&p.name().to_string_lossy(), 120),
                "cmd": truncate_chars(
                    &p.cmd().iter().map(|c| c.to_string_lossy()).collect::<Vec<_>>().join(" "),
                    240,
                ),
                "user": user,
                "cpu": round1((raw_cpu / ncpu).min(100.0)),
                "cpu_core": round1(raw_cpu),
                "rss": rss,
                "vms": vms,
                "mem_pct": round1(if ram_total > 0.0 { rss as f64 / ram_total * 100.0 } else { 0.0 }),
                "threads": threads,
                "status": status_name(p.status()),
            })
        })
        .collect();
    let key = if sort == "mem" { "rss" } else { "cpu" };
    out.sort_by(|a, b| {
        let (av, bv) = (a[key].as_f64().unwrap_or(0.0), b[key].as_f64().unwrap_or(0.0));
        bv.partial_cmp(&av).unwrap_or(std::cmp::Ordering::Equal)
    });
    out.truncate(limit);
    out
}

fn round1(v: f64) -> f64 { (v * 10.0).round() / 10.0 }
