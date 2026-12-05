//! Gerenciador de arquivos local — port de `app/files.py` (parte local; o FTP
//! entra junto com o MountManager na fase 3b).
//!
//! Mesmas mensagens de erro, mesma ordenação (pastas primeiro, nome.minúsculas)
//! e mesmo formato de entrada para o frontend.

use std::collections::{BTreeSet, HashMap};
use std::ffi::{CStr, CString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};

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
        "mtime": sb.st_mtime as f64,
        "mode": format!("0o{:o}", sb.st_mode & 0o7777),
        "owner": user_name(sb.st_uid),
        "group": group_name(sb.st_gid),
        "mime": mime,
        "viewable": !is_dir && is_viewable(&mime),
    })
}

pub fn list_dir(path: &str) -> Value {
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

pub fn make_dir(path: &str, name: &str, user: &str) -> Value {
    let clean = match validate_entry_name(name) {
        Ok(c) => c,
        Err(msg) => return json!({ "error": msg }),
    };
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

pub fn rename_entry(path: &str, new_name: &str) -> Value {
    let clean = match validate_entry_name(new_name) {
        Ok(c) => c,
        Err(msg) => return json!({ "error": msg }),
    };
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

pub fn delete_entry(path: &str) -> Value {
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

/// `/api/files/places`: home, pools montadas e pontos de montagem de discos.
pub fn places(home: &str, inventory: &Value) -> Value {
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
    json!({ "home": home, "pools": pools, "disks": disks, "mounts": [] })
}

#[cfg(test)]
mod tests {
    use super::*;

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
        std::fs::create_dir_all(dir.join("zeta")).unwrap();
        std::fs::create_dir_all(dir.join("alpha")).unwrap();
        std::fs::write(dir.join("miolo.txt"), "x").unwrap();
        std::fs::write(dir.join("Beta.TXT"), "x").unwrap();
        let out = list_dir(&dir.display().to_string());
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
        let e = list_dir("/diretorio-inexistente-xyz");
        assert_eq!(e["error"], json!("Diretório não encontrado."));
        assert_eq!(e["entries"], json!([]));
        let f = std::env::temp_dir().join(format!("cobalt-notdir-{}", std::process::id()));
        std::fs::write(&f, "x").unwrap();
        assert_eq!(list_dir(&f.display().to_string())["error"], json!("Não é um diretório."));
        std::fs::remove_file(&f).ok();
    }

    #[test]
    fn mkdir_rename_delete_roundtrip() {
        let dir = std::env::temp_dir().join(format!("cobalt-mrd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir_s = dir.display().to_string();

        let made = make_dir(&dir_s, "nova", "savio");
        assert_eq!(made["ok"], json!(true));
        assert_eq!(made["path"], json!(dir.join("nova").display().to_string()));
        // duplicada → mesma mensagem do Python
        assert_eq!(make_dir(&dir_s, "nova", "savio")["error"], json!("Já existe um item com esse nome."));

        // renomeia
        let ren = rename_entry(&dir.join("nova").display().to_string(), "renomeada");
        assert_eq!(ren["ok"], json!(true));
        assert_eq!(ren["path"], json!(dir.join("renomeada").display().to_string()));
        // destino existe
        assert_eq!(
            rename_entry(&dir.join("renomeada").display().to_string(), "renomeada")["error"],
            json!("Já existe um item com esse nome.")
        );

        // cria arquivo e exclui
        std::fs::write(dir.join("arq.txt"), "x").unwrap();
        assert_eq!(delete_entry(&dir.join("arq.txt").display().to_string())["ok"], json!(true));
        // exclui pasta recursivamente
        std::fs::create_dir_all(dir.join("renomeada").join("sub")).unwrap();
        std::fs::write(dir.join("renomeada").join("sub").join("a.txt"), "x").unwrap();
        assert_eq!(delete_entry(&dir.join("renomeada").display().to_string())["ok"], json!(true));
        // raiz protegida
        assert_eq!(delete_entry("/")["error"], json!("Não é possível excluir a raiz."));
        assert_eq!(rename_entry("/", "x")["error"], json!("Não é possível renomear a raiz."));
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
        let out = places("/home/savio", &inv);
        assert_eq!(out["home"], json!("/home/savio"));
        assert_eq!(out["pools"][0]["path"], json!("/dados"));
        assert_eq!(out["disks"][0]["path"], json!("/media/usb"));
        assert_eq!(out["disks"][0]["name"], json!("pendrive"));
        assert_eq!(out["mounts"], json!([]));
    }
}
