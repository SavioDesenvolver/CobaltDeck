//! Gerenciador de arquivos — port de `app/files.py`: sistema de arquivos local
//! (e montagens SMB/RAID) + FTP remoto via `crate::mounts::MountManager`.
//!
//! Mesmas mensagens de erro, mesma ordenação (pastas primeiro, nome.minúsculas)
//! e mesmo formato de entrada para o frontend. Nos caminhos `ftp://<id>/...`
//! cada operação abre uma sessão própria (como o `open_ftp` do Python) e o
//! mapeamento entrada→JSON é idêntico (`entrada_ftp_json`).

use std::collections::{BTreeSet, HashMap};
use std::ffi::{CStr, CString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};

use crate::mounts::{
    is_ftp_path, join_ftp_uri, parse_ftp_mlsd_time, parse_ftp_uri, parse_list_line, parse_mlsd_line,
};

const TEXT_EXTS: [&str; 32] = [
    ".txt", ".log", ".conf", ".cfg", ".ini", ".env", ".service", ".timer", ".socket",
    ".sh", ".bash", ".zsh", ".py", ".js", ".ts", ".jsx", ".tsx", ".css", ".html",
    ".htm", ".json", ".xml", ".yml", ".yaml", ".toml", ".md", ".sql", ".csv",
    ".gitignore", ".dockerignore", ".fstab", ".hosts",
];

const VIEWABLE_PREFIXES: [&str; 8] = [
    "text/", "image/", "video/", "audio/",
    "application/pdf", "application/json", "application/xml", "application/javascript",
];

pub fn is_viewable(mime: &str) -> bool {
    VIEWABLE_PREFIXES.iter().any(|p| mime.starts_with(p))
}

pub fn validate_entry_name(name: &str) -> Result<String, String> {
    let clean = name.trim();
    if clean.is_empty() || clean == "." || clean == ".." || clean.contains('/') || clean.contains('\\') || clean.contains('\0') {
        return Err("Nome inválido.".into());
    }
    Ok(clean.to_string())
}

/// `str(OSError)` do Python: `[Errno 2] No such file or directory: '/caminho'`
/// (com caminho) ou `[Errno 2] No such file or directory` (sem).
pub fn py_os_error(exc: &std::io::Error, path: Option<&Path>) -> String {
    let Some(code) = exc.raw_os_error() else { return exc.to_string(); };
    let bruto = exc.to_string();
    let sufixo = format!(" (os error {code})");
    let msg = bruto.strip_suffix(&sufixo).unwrap_or(&bruto);
    match path {
        Some(p) => format!("[Errno {code}] {msg}: '{}'", p.display()),
        None => format!("[Errno {code}] {msg}"),
    }
}

pub fn chown_to_user(path: &Path, user: &str) {
    let Ok(c_user) = CString::new(user) else { return };
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0i8; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        if libc::getpwnam_r(c_user.as_ptr(), &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result) != 0
            || result.is_null()
        {
            return;
        }
        let c_path = match CString::new(path.as_os_str().to_string_lossy().as_bytes()) {
            Ok(c) => c,
            Err(_) => return,
        };
        let _ = libc::chown(c_path.as_ptr(), pwd.pw_uid, pwd.pw_gid);
    }
}

/// Tabela de tipos comuns (subconjunto de `mimetypes` do Python).
fn mime_table() -> &'static HashMap<&'static str, &'static str> {
    static T: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    T.get_or_init(|| {
        HashMap::from([
            (".pdf", "application/pdf"), (".png", "image/png"), (".jpg", "image/jpeg"),
            (".jpeg", "image/jpeg"), (".gif", "image/gif"), (".webp", "image/webp"),
            (".svg", "image/svg+xml"), (".bmp", "image/bmp"), (".ico", "image/vnd.microsoft.icon"),
            (".mp4", "video/mp4"), (".webm", "video/webm"), (".mkv", "video/x-matroska"),
            (".avi", "video/x-msvideo"), (".mov", "video/quicktime"),
            (".mp3", "audio/mpeg"), (".ogg", "audio/ogg"), (".wav", "audio/x-wav"),
            (".flac", "audio/flac"), (".zip", "application/zip"),
            (".gz", "application/gzip"), (".tgz", "application/gzip"),
            (".xz", "application/x-xz"), (".bz2", "application/x-bzip2"),
            (".7z", "application/x-7z-compressed"), (".rar", "application/vnd.rar"),
            (".tar", "application/x-tar"), (".deb", "application/vnd.debian.binary-package"),
            (".iso", "application/x-iso9660-image"), (".bin", "application/octet-stream"),
            (".js", "application/javascript"), (".mjs", "application/javascript"),
            (".json", "application/json"), (".xml", "application/xml"),
            (".wasm", "application/wasm"), (".doc", "application/msword"),
            (".xls", "application/vnd.ms-excel"), (".docx", "application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
            (".xlsx", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        ])
    })
}

pub fn get_mime(path: &str, probe_content: bool) -> String {
    let name = Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = Path::new(&name).extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default();
    if TEXT_EXTS.contains(&ext.as_str()) {
        return "text/plain; charset=utf-8".into();
    }
    if let Some(mime) = mime_table().get(ext.as_str()) {
        return mime.to_string();
    }
    if probe_content {
        if let Some(detected) = file_probe(path) {
            if !detected.is_empty() {
                return detected;
            }
        }
    }
    "application/octet-stream".into()
}

fn file_probe(path: &str) -> Option<String> {
    use std::process::{Command, Stdio};
    let out = Command::new("file")
        .args(["--mime-type", "-b", path])
        .stdout(Stdio::piped()).stderr(Stdio::piped())
        .output().ok()?;
    let detected = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Some(detected).filter(|s| !s.is_empty())
}

// --------------------------------------------------------------------------
// Listagem e operações locais
// --------------------------------------------------------------------------
fn user_name(uid: u32) -> String {
    static CACHE: OnceLock<Mutex<HashMap<u32, String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(n) = cache.lock().unwrap().get(&uid) {
        return n.clone();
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
    cache.lock().unwrap().insert(uid, name.clone());
    name
}

fn group_name(gid: u32) -> String {
    static CACHE: OnceLock<Mutex<HashMap<u32, String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(n) = cache.lock().unwrap().get(&gid) {
        return n.clone();
    }
    let name = unsafe {
        let g = libc::getgrgid(gid);
        if g.is_null() {
            gid.to_string()
        } else {
            CStr::from_ptr((*g).gr_name).to_string_lossy().into_owned()
        }
    };
    cache.lock().unwrap().insert(gid, name.clone());
    name
}

fn stat_entry(p: &Path) -> Value {
    let mut sb: libc::stat = unsafe { std::mem::zeroed() };
    let c = match CString::new(p.as_os_str().to_string_lossy().as_bytes()) {
        Ok(c) => c,
        Err(_) => return json!({ "name": p.file_name().map(|n| n.to_string_lossy()), "path": p.display().to_string(), "is_dir": false, "is_link": false, "size": 0, "mtime": null, "mime": "", "viewable": false, "error": "sem permissão" }),
    };
    let rc = unsafe { libc::lstat(c.as_ptr(), &mut sb) };
    if rc != 0 {
        return json!({
            "name": p.file_name().map(|n| n.to_string_lossy()).unwrap_or_default(),
            "path": p.display().to_string(),
            "is_dir": false, "is_link": false, "size": 0, "mtime": null,
            "mime": "", "viewable": false, "error": "sem permissão",
        });
    }
    let is_link = (sb.st_mode & libc::S_IFMT) == libc::S_IFLNK;
    let mut real_is_dir = false;
    if is_link {
        if let Ok(meta) = fs::metadata(p) {
            real_is_dir = meta.is_dir();
        }
    }
    let is_dir = (sb.st_mode & libc::S_IFMT) == libc::S_IFDIR || real_is_dir;
    let mime = if is_dir { String::new() } else { get_mime(&p.display().to_string(), false) };
    json!({
        "name": p.file_name().map(|n| n.to_string_lossy()).unwrap_or_default(),
        "path": p.display().to_string(),
        "is_dir": is_dir,
        "is_link": is_link,
        "link_target": if is_link { json!(fs::read_link(p).map(|t| t.to_string_lossy().into_owned()).unwrap_or_default()) } else { Value::Null },
        "size": if is_dir { 0 } else { sb.st_size },
        "mtime": sb.st_mtime as f64 + sb.st_mtime_nsec as f64 / 1_000_000_000.0,
        "mode": format!("0o{:o}", sb.st_mode & 0o7777),
        "owner": user_name(sb.st_uid),
        "group": group_name(sb.st_gid),
        "mime": mime,
        "viewable": !is_dir && is_viewable(&mime),
    })
}

pub fn list_dir(path: &str, mounts: &crate::mounts::MountManager) -> Value {
    if is_ftp_path(path) {
        return ftp_list_dir(path, mounts);
    }
    let resolved = match fs::canonicalize(path) {
        Ok(p) => p,
        Err(exc) => {
            let msg = match exc.kind() {
                std::io::ErrorKind::NotFound => "Diretório não encontrado.".to_string(),
                std::io::ErrorKind::NotADirectory => "Não é um diretório.".to_string(),
                std::io::ErrorKind::PermissionDenied => "Sem permissão para listar este diretório.".to_string(),
                _ => py_os_error(&exc, Some(Path::new(path))),
            };
            return json!({ "error": msg, "entries": [] });
        }
    };
    if !resolved.is_dir() {
        return json!({ "error": "Não é um diretório.", "entries": [] });
    }
    let Ok(read) = fs::read_dir(&resolved) else {
        return json!({ "error": "Sem permissão para listar este diretório.", "entries": [] });
    };
    let mut items: Vec<Value> = read.filter_map(|e| e.ok()).map(|e| stat_entry(&e.path())).collect();
    items.sort_by(|a, b| {
        let da = a["is_dir"].as_bool().unwrap_or(false);
        let db = b["is_dir"].as_bool().unwrap_or(false);
        db.cmp(&da).then_with(|| {
            let na = a["name"].as_str().unwrap_or("").to_lowercase();
            let nb = b["name"].as_str().unwrap_or("").to_lowercase();
            na.cmp(&nb)
        })
    });
    let parent = resolved.parent().map(|p| p.display().to_string());
    json!({
        "path": resolved.display().to_string(),
        "parent": parent,
        "remote": false,
        "entries": items,
    })
}

pub fn make_dir(path: &str, name: &str, user: &str, mounts: &crate::mounts::MountManager) -> Value {
    let clean = match validate_entry_name(name) {
        Ok(c) => c,
        Err(msg) => return json!({ "error": msg }),
    };
    if is_ftp_path(path) {
        return ftp_mkdir(path, &clean, mounts);
    }
    let target = Path::new(path).canonicalize().map(|p| p.join(&clean)).unwrap_or_else(|_| Path::new(path).join(&clean));
    // mode 0o755 com umask, como Path.mkdir(mode=0o755) do Python
    let c_target = match CString::new(target.as_os_str().to_string_lossy().as_bytes()) {
        Ok(c) => c,
        Err(msg) => return json!({ "error": msg.to_string() }),
    };
    let rc = unsafe { libc::mkdir(c_target.as_ptr(), 0o755) };
    if rc == 0 {
        chown_to_user(&target, user);
        json!({ "ok": true, "path": target.display().to_string() })
    } else {
        let exc = std::io::Error::last_os_error();
        let msg = match exc.kind() {
            std::io::ErrorKind::AlreadyExists => "Já existe um item com esse nome.".to_string(),
            _ => py_os_error(&exc, Some(&target)),
        };
        json!({ "error": msg })
    }
}

pub fn rename_entry(path: &str, new_name: &str, mounts: &crate::mounts::MountManager) -> Value {
    let clean = match validate_entry_name(new_name) {
        Ok(c) => c,
        Err(msg) => return json!({ "error": msg }),
    };
    if is_ftp_path(path) {
        return ftp_rename(path, &clean, mounts);
    }
    let Ok(p) = Path::new(path).canonicalize() else {
        return json!({ "error": "Diretório não encontrado." });
    };
    if p.parent() == Some(p.as_path()) || p == Path::new("/") {
        return json!({ "error": "Não é possível renomear a raiz." });
    }
    let dest = p.parent().map(|d| d.join(&clean)).unwrap_or_else(|| PathBuf::from(&clean));
    if dest.exists() {
        return json!({ "error": "Já existe um item com esse nome." });
    }
    match fs::rename(&p, &dest) {
        Ok(()) => json!({ "ok": true, "path": dest.display().to_string() }),
        Err(exc) => json!({ "error": py_os_error(&exc, Some(&p)) }),
    }
}

pub fn rmtree(path: &Path) -> std::io::Result<()> {
    if path.is_dir() && !path.is_symlink() {
        for entry in fs::read_dir(path)? {
            let child = entry?.path();
            if child.is_dir() && !child.is_symlink() {
                rmtree(&child)?;
            } else {
                fs::remove_file(&child)?;
            }
        }
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

pub fn delete_entry(path: &str, mounts: &crate::mounts::MountManager) -> Value {
    if is_ftp_path(path) {
        return ftp_delete(path, mounts);
    }
    let Ok(p) = Path::new(path).canonicalize() else {
        return json!({ "error": "Diretório não encontrado." });
    };
    if p == Path::new("/") {
        return json!({ "error": "Não é possível excluir a raiz." });
    }
    match rmtree(&p) {
        Ok(()) => json!({ "ok": true }),
        Err(exc) => json!({ "error": py_os_error(&exc, Some(&p)) }),
    }
}

// --------------------------------------------------------------------------
// FTP remoto (via suppaftp/MountManager) — port das _ftp_* de app/files.py
// --------------------------------------------------------------------------

/// `posixpath.join(remote, name)`: junta com "/" sem duplicar barras.
/// ("/a", "b") → "/a/b"; ("/", "b") → "/b"; ("", "b") → "b".
fn join_remote(remote: &str, name: &str) -> String {
    if remote.is_empty() {
        return name.to_string();
    }
    if remote.ends_with('/') {
        format!("{remote}{name}")
    } else {
        format!("{remote}/{name}")
    }
}

/// `posixpath.dirname`: ("/a/b") → "/a"; ("/a") → "/"; ("a") → ""; ("") → "".
fn posix_dirname(p: &str) -> String {
    match p.rfind('/') {
        Some(0) => "/".into(),
        Some(i) => p[..i].to_string(),
        None => String::new(),
    }
}

/// Monta o JSON de uma entrada de listagem FTP — mesma forma exata do Python
/// (`_ftp_list_dir`, MLSD e fallback LIST). `remote` já é o caminho remoto
/// completo (posixpath.join(remote_dir, name)); `mtime` já vem parseado
/// (None no LIST); `owner`/`group` vazios no MLSD. O mime NUNCA faz probe de
/// `file` (probe_content=false; caminhos ftp:// não existem localmente).
fn entrada_ftp_json(
    name: &str,
    remote: &str,
    mount_id: &str,
    is_dir: bool,
    is_link: bool,
    size: u64,
    mtime: Option<f64>,
    owner: &str,
    group: &str,
) -> Value {
    let mime = if is_dir { String::new() } else { get_mime(name, false) };
    json!({
        "name": name,
        "path": join_ftp_uri(mount_id, remote),
        "is_dir": is_dir,
        "is_link": is_link,
        "size": if is_dir { 0 } else { size },
        "mtime": mtime.map(Value::from).unwrap_or(Value::Null),
        "owner": owner,
        "group": group,
        "mime": mime,
        "viewable": !is_dir && is_viewable(&mime),
    })
}

/// `_ftp_list_dir`: tenta MLSD; em erro de permissão (550 etc.) cai para LIST
/// (`ftp.cwd` + `retrlines("LIST")` no Python ≙ `list(Some(remote))` no
/// suppaftp). Erro de conexão do `open_ftp` vira `{"error": …, "entries": []}`.
fn ftp_list_dir(uri: &str, mounts: &crate::mounts::MountManager) -> Value {
    let (mount_id, remote) = match parse_ftp_uri(uri) {
        Ok(v) => v,
        Err(e) => return json!({ "error": e, "entries": [] }),
    };
    let mut ftp = match mounts.open_ftp(&mount_id) {
        Ok(f) => f,
        Err(e) => return json!({ "error": e, "entries": [] }),
    };
    let resultado = (|| -> Result<Value, String> {
        let mut entries: Vec<Value> = Vec::new();
        match ftp.mlsd(Some(&remote)) {
            Ok(linhas) => {
                for linha in &linhas {
                    let Some(e) = parse_mlsd_line(linha) else { continue };
                    let mtime = parse_ftp_mlsd_time(e.modify.as_deref().unwrap_or(""));
                    entries.push(entrada_ftp_json(
                        &e.name,
                        &join_remote(&remote, &e.name),
                        &mount_id,
                        e.is_dir,
                        false,
                        e.size,
                        mtime,
                        "",
                        "",
                    ));
                }
            }
            Err(_) => {
                for linha in ftp.list(Some(&remote))? {
                    let Some(l) = parse_list_line(&linha) else { continue };
                    entries.push(entrada_ftp_json(
                        &l.name,
                        &join_remote(&remote, &l.name),
                        &mount_id,
                        l.is_dir,
                        l.is_link,
                        l.size,
                        None,
                        &l.owner,
                        &l.group,
                    ));
                }
            }
        }
        // pastas primeiro, depois nome.minúsculas (igual ao local)
        entries.sort_by(|a, b| {
            let da = a["is_dir"].as_bool().unwrap_or(false);
            let db = b["is_dir"].as_bool().unwrap_or(false);
            db.cmp(&da).then_with(|| {
                let na = a["name"].as_str().unwrap_or("").to_lowercase();
                let nb = b["name"].as_str().unwrap_or("").to_lowercase();
                na.cmp(&nb)
            })
        });
        // posixpath.dirname(remote.rstrip("/")) or "/"
        let parent = if remote == "/" {
            Value::Null
        } else {
            let pai = posix_dirname(remote.trim_end_matches('/'));
            json!(join_ftp_uri(&mount_id, if pai.is_empty() { "/" } else { &pai }))
        };
        Ok(json!({
            "path": join_ftp_uri(&mount_id, &remote),
            "parent": parent,
            "remote": true,
            "entries": entries,
        }))
    })();
    ftp.quit();
    resultado.unwrap_or_else(|e| json!({ "error": e, "entries": [] }))
}

/// `_ftp_mkdir`: `ftp.mkd(posixpath.join(remote, name))`; o nome já vem
/// validado pelo despacho em `make_dir`. Sessão fechada com quit nos dois casos.
fn ftp_mkdir(uri: &str, name: &str, mounts: &crate::mounts::MountManager) -> Value {
    let (mount_id, remote) = match parse_ftp_uri(uri) {
        Ok(v) => v,
        Err(e) => return json!({ "error": e }),
    };
    let target = join_remote(&remote, name);
    let mut ftp = match mounts.open_ftp(&mount_id) {
        Ok(f) => f,
        Err(e) => return json!({ "error": e }),
    };
    let out = match ftp.mkdir(&target) {
        Ok(()) => json!({ "ok": true, "path": join_ftp_uri(&mount_id, &target) }),
        Err(e) => json!({ "error": e }),
    };
    ftp.quit();
    out
}

/// `_ftp_rename`: dest = posixpath.join(dirname(remote.rstrip("/")), clean).
fn ftp_rename(uri: &str, new_name: &str, mounts: &crate::mounts::MountManager) -> Value {
    let (mount_id, remote) = match parse_ftp_uri(uri) {
        Ok(v) => v,
        Err(e) => return json!({ "error": e }),
    };
    if remote == "/" {
        return json!({ "error": "Não é possível renomear a raiz." });
    }
    let dest = join_remote(&posix_dirname(remote.trim_end_matches('/')), new_name);
    let mut ftp = match mounts.open_ftp(&mount_id) {
        Ok(f) => f,
        Err(e) => return json!({ "error": e }),
    };
    let out = match ftp.rename(&remote, &dest) {
        Ok(()) => json!({ "ok": true, "path": join_ftp_uri(&mount_id, &dest) }),
        Err(e) => json!({ "error": e }),
    };
    ftp.quit();
    out
}

/// `_ftp_delete`: raiz protegida; pasta é removida recursivamente.
fn ftp_delete(uri: &str, mounts: &crate::mounts::MountManager) -> Value {
    let (mount_id, remote) = match parse_ftp_uri(uri) {
        Ok(v) => v,
        Err(e) => return json!({ "error": e }),
    };
    if remote == "/" {
        return json!({ "error": "Não é possível excluir a raiz." });
    }
    let mut ftp = match mounts.open_ftp(&mount_id) {
        Ok(f) => f,
        Err(e) => return json!({ "error": e }),
    };
    let out = match ftp_rm_recursive(&mut ftp, &remote) {
        Ok(()) => json!({ "ok": true }),
        Err(e) => json!({ "error": e }),
    };
    ftp.quit();
    out
}

/// `_ftp_rm_recursive`: tenta `DELE`; em erro (é diretório) lista os filhos
/// (MLSD → fallback LIST via `parse_list_line`), remove cada filho
/// recursivamente e por fim `RMD`.
fn ftp_rm_recursive(ftp: &mut crate::mounts::FtpSessao, remote: &str) -> Result<(), String> {
    if ftp.rm(remote).is_ok() {
        return Ok(());
    }
    // É diretório: remove filhos primeiro
    let mut items: Vec<(String, bool)> = Vec::new();
    match ftp.mlsd(Some(remote)) {
        Ok(linhas) => {
            for linha in &linhas {
                if let Some(e) = parse_mlsd_line(linha) {
                    items.push((e.name, e.is_dir));
                }
            }
        }
        Err(_) => {
            for linha in ftp.list(Some(remote))? {
                if let Some(l) = parse_list_line(&linha) {
                    items.push((l.name, l.is_dir));
                }
            }
        }
    }
    for (name, is_dir) in items {
        let child = join_remote(remote, &name);
        if is_dir {
            ftp_rm_recursive(ftp, &child)?;
        } else {
            ftp.rm(&child)?;
        }
    }
    ftp.rmdir(remote)
}

/// Nome de temporário no padrão do `tempfile.mkstemp(prefix="painel-ftp-")`.
fn nome_temp_ftp() -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("painel-ftp-{}-{}-{}", std::process::id(), nanos, seq))
}

/// `ftp_download_to_temp`: baixa um arquivo FTP para um temporário para servir
/// via FileResponse. Ok((caminho_temp, nome_arquivo, mime)); em qualquer
/// falha apaga o temporário e devolve Err.
pub fn ftp_download_to_temp(
    uri: &str,
    mounts: &crate::mounts::MountManager,
) -> Result<(std::path::PathBuf, String, String), String> {
    use std::io::Write;
    let (mount_id, remote) = parse_ftp_uri(uri)?;
    let name = Path::new(&remote)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "arquivo".into());
    let mime = get_mime(&name, false);
    let tmp_path = nome_temp_ftp();
    let mut ftp = mounts.open_ftp(&mount_id)?;
    let resultado = (|| -> Result<(), String> {
        let mut fh = std::fs::File::create(&tmp_path).map_err(|e| e.to_string())?;
        // mkstemp do Python cria com 0600
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
        // retrbinary(..., blocksize=65536)
        ftp.retr(&remote, 65536, |chunk| fh.write_all(chunk))?;
        Ok(())
    })();
    ftp.quit();
    if let Err(e) = resultado {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok((tmp_path, name, mime))
}

/// `ftp_upload_file`: STOR do temporário local em blocos de 65536;
/// Ok(uri_final `ftp://<id>/<dir>/<filename>`).
pub fn ftp_upload_file(
    dir_uri: &str,
    filename: &str,
    local_tmp: &std::path::Path,
    mounts: &crate::mounts::MountManager,
) -> Result<String, String> {
    let (mount_id, remote_dir) = parse_ftp_uri(dir_uri)?;
    let remote_file = join_remote(&remote_dir, filename);
    let mut ftp = mounts.open_ftp(&mount_id)?;
    let resultado = (|| -> Result<String, String> {
        let mut fh = std::fs::File::open(local_tmp).map_err(|e| e.to_string())?;
        // storbinary(..., blocksize=65536)
        ftp.stor(&remote_file, &mut fh, 65536, |_chunk: &[u8]| Ok(()))?;
        Ok(join_ftp_uri(&mount_id, &remote_file))
    })();
    ftp.quit();
    resultado
}

/// `/api/files/places`: home, pools montadas, pontos de montagem de discos e
/// os mounts gerenciados (SMB/FTP) do MountManager.
pub fn places(home: &str, inventory: &Value, mounts: Vec<Value>) -> Value {
    let mut pools: Vec<Value> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for p in inventory["pools"].as_array().unwrap_or(&vec![]) {
        let Some(mp) = p["mountpoint"].as_str() else { continue };
        seen.insert(mp.to_string());
        pools.push(json!({
            "name": p["name"], "level": p["level"], "path": mp, "type": p["type_label"],
        }));
    }
    let mut disks: Vec<Value> = Vec::new();
    for d in inventory["disks"].as_array().unwrap_or(&vec![]) {
        if d["pools"].as_array().map(|a| !a.is_empty()).unwrap_or(false) {
            continue;
        }
        for part in d["partitions"].as_array().unwrap_or(&vec![]) {
            for m in part["mounts"].as_array().unwrap_or(&vec![]) {
                let Some(mp) = m["path"].as_str() else { continue };
                if mp.is_empty() || seen.contains(mp) || mp == "/" || mp == "/boot" || mp == "/boot/efi" {
                    continue;
                }
                seen.insert(mp.to_string());
                disks.push(json!({
                    "name": part["label"].as_str().filter(|l| !l.is_empty()).map(Value::from)
                        .unwrap_or_else(|| d["id"].clone()),
                    "path": mp, "kind": d["kind_label"],
                }));
            }
        }
    }
    json!({ "home": home, "pools": pools, "disks": disks, "mounts": mounts })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mounts::MountManager;

    #[test]
    fn validates_entry_names_like_python() {
        assert_eq!(validate_entry_name("  arquivo.txt "), Ok("arquivo.txt".into()));
        assert_eq!(validate_entry_name(".").unwrap_err(), "Nome inválido.");
        assert_eq!(validate_entry_name("..").unwrap_err(), "Nome inválido.");
        assert_eq!(validate_entry_name("a/b").unwrap_err(), "Nome inválido.");
        assert_eq!(validate_entry_name("a\\b").unwrap_err(), "Nome inválido.");
        assert_eq!(validate_entry_name("").unwrap_err(), "Nome inválido.");
    }

    #[test]
    fn mime_by_ext_probe_and_viewable() {
        assert_eq!(get_mime("/x/notas.md", false), "text/plain; charset=utf-8");
        assert_eq!(get_mime("/x/doc.pdf", false), "application/pdf");
        assert_eq!(get_mime("/x/foto.png", false), "image/png");
        // Desconhecida com probe: `file` detecta texto puro
        let tmp = std::env::temp_dir().join(format!("cobalt-mime-{}", std::process::id()));
        std::fs::write(&tmp, "conteúdo qualquer\n").unwrap();
        let mime = get_mime(&tmp.display().to_string(), true);
        assert!(mime.starts_with("text/") || mime == "application/octet-stream", "mime: {mime}");
        std::fs::remove_file(&tmp).ok();
        assert!(is_viewable("text/plain; charset=utf-8"));
        assert!(is_viewable("application/pdf"));
        assert!(!is_viewable("application/octet-stream"));
    }

    #[test]
    fn list_dir_dirs_first_sorted() {
        let dir = std::env::temp_dir().join(format!("cobalt-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mgr = MountManager::new(&dir, Path::new("/mnt/painel"));
        std::fs::create_dir_all(dir.join("zeta")).unwrap();
        std::fs::create_dir_all(dir.join("alpha")).unwrap();
        std::fs::write(dir.join("miolo.txt"), "x").unwrap();
        std::fs::write(dir.join("Beta.TXT"), "x").unwrap();
        let out = list_dir(&dir.display().to_string(), &mgr);
        let names: Vec<&str> = out["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        // pastas primeiro (alpha, zeta), depois arquivos por nome.minúsculas (beta.txt, miolo.txt)
        assert_eq!(names, vec!["alpha", "zeta", "Beta.TXT", "miolo.txt"]);
        assert_eq!(out["entries"][0]["is_dir"], json!(true));
        assert_eq!(out["remote"], json!(false));
        assert!(out["parent"].is_string());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_dir_errors_match_python() {
        let base = std::env::temp_dir().join(format!("cobalt-notdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let mgr = MountManager::new(&base, Path::new("/mnt/painel"));
        let e = list_dir("/diretorio-inexistente-xyz", &mgr);
        assert_eq!(e["error"], json!("Diretório não encontrado."));
        assert_eq!(e["entries"], json!([]));
        let f = base.join("arquivo");
        std::fs::write(&f, "x").unwrap();
        assert_eq!(list_dir(&f.display().to_string(), &mgr)["error"], json!("Não é um diretório."));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mkdir_rename_delete_roundtrip() {
        let dir = std::env::temp_dir().join(format!("cobalt-mrd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mgr = MountManager::new(&dir, Path::new("/mnt/painel"));
        let dir_s = dir.display().to_string();

        let made = make_dir(&dir_s, "nova", "savio", &mgr);
        assert_eq!(made["ok"], json!(true));
        assert_eq!(made["path"], json!(dir.join("nova").display().to_string()));
        // duplicada → mesma mensagem do Python
        assert_eq!(make_dir(&dir_s, "nova", "savio", &mgr)["error"], json!("Já existe um item com esse nome."));

        // renomeia
        let ren = rename_entry(&dir.join("nova").display().to_string(), "renomeada", &mgr);
        assert_eq!(ren["ok"], json!(true));
        assert_eq!(ren["path"], json!(dir.join("renomeada").display().to_string()));
        // destino existe
        assert_eq!(
            rename_entry(&dir.join("renomeada").display().to_string(), "renomeada", &mgr)["error"],
            json!("Já existe um item com esse nome.")
        );

        // cria arquivo e exclui
        std::fs::write(dir.join("arq.txt"), "x").unwrap();
        assert_eq!(delete_entry(&dir.join("arq.txt").display().to_string(), &mgr)["ok"], json!(true));
        // exclui pasta recursivamente
        std::fs::create_dir_all(dir.join("renomeada").join("sub")).unwrap();
        std::fs::write(dir.join("renomeada").join("sub").join("a.txt"), "x").unwrap();
        assert_eq!(delete_entry(&dir.join("renomeada").display().to_string(), &mgr)["ok"], json!(true));
        // raiz protegida
        assert_eq!(delete_entry("/", &mgr)["error"], json!("Não é possível excluir a raiz."));
        assert_eq!(rename_entry("/", "x", &mgr)["error"], json!("Não é possível renomear a raiz."));
        // raiz FTP protegida (sem conexão: os guards disparam antes do open_ftp)
        assert_eq!(
            delete_entry("ftp://qualquer/", &mgr)["error"],
            json!("Não é possível excluir a raiz.")
        );
        assert_eq!(
            rename_entry("ftp://qualquer/", "x", &mgr)["error"],
            json!("Não é possível renomear a raiz.")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn places_from_inventory() {
        let inv = json!({
            "pools": [{"name": "md0", "level": "RAID1", "mountpoint": "/dados", "type_label": "RAID por software (mdadm)"}],
            "disks": [
                {"id": "sda", "kind_label": "HDD SATA", "pools": [{"id": "md:md0"}],
                 "partitions": [{"mounts": [{"path": "/"}]}]},
                {"id": "sde", "kind_label": "USB", "pools": [],
                 "partitions": [{"mounts": [{"path": "/media/usb"}], "label": "pendrive"}]},
            ],
        });
        let out = places("/home/savio", &inv, vec![]);
        assert_eq!(out["home"], json!("/home/savio"));
        assert_eq!(out["pools"][0]["path"], json!("/dados"));
        assert_eq!(out["disks"][0]["path"], json!("/media/usb"));
        assert_eq!(out["disks"][0]["name"], json!("pendrive"));
        assert_eq!(out["mounts"], json!([]));
    }
}
