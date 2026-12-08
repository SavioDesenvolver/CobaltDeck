//! Montagens de rede (SMB/CIFS e FTP/FTPS) — port de `app/mounts.py`.
//!
//! - SMB monta em diretório real no sistema (`PANEL_MOUNT_ROOT`/<slug>, padrão
//!   /mnt/painel) via `mount.cifs`.
//! - FTP/FTPS conecta nativamente (suppaftp, sem FUSE) e expõe caminhos
//!   virtuais `ftp://<mount_id>/...` integrados ao gerenciador de arquivos e
//!   às transferências.
//!
//! Paridade de contratos: mesmos JSON de `_public_view`, mesmas mensagens de
//! erro em português e mesma persistência em `DATA_DIR/mounts.json` (inter-
//! operável com o backend Python).

use std::collections::BTreeMap;
use std::io::Read;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use suppaftp::types::FtpError;
use suppaftp::{FtpStream, RustlsConnector, RustlsFtpStream};

pub const NET_FS_TYPES: [&str; 7] = [
    "cifs", "smb3", "nfs", "nfs4", "fuse.sshfs", "fuse.rclone", "fuse.curlftpfs",
];

// ---------------------------------------------------------------------------
// Helpers de URI e slug (iguais ao Python)
// ---------------------------------------------------------------------------

pub fn is_ftp_path(path: &str) -> bool {
    path.starts_with("ftp://")
}

pub fn slugify(text: &str) -> String {
    let mut out = String::new();
    let mut ultimo_traco = true; // equivale ao .strip("-") inicial
    for c in text.trim().to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' {
            out.push(c);
            ultimo_traco = false;
        } else if !ultimo_traco {
            out.push('-');
            ultimo_traco = true;
        }
    }
    let slug = out.trim_matches('-');
    let cortado: String = slug.chars().take(40).collect();
    if cortado.is_empty() {
        "rede".into()
    } else {
        cortado
    }
}

/// Divide 'ftp://<mount_id>/sub/dir' em (mount_id, '/sub/dir').
pub fn parse_ftp_uri(uri: &str) -> Result<(String, String), String> {
    let Some(resto) = uri.strip_prefix("ftp://") else {
        return Err("Caminho FTP inválido".into());
    };
    let (mount_id, rel) = match resto.split_once('/') {
        Some((a, b)) => (a.to_string(), b.to_string()),
        None => (resto.to_string(), String::new()),
    };
    if mount_id.is_empty() {
        return Err("Identificador do servidor FTP ausente".into());
    }
    let norm = format!(
        "/{}",
        rel.split('/')
            .filter(|p| !p.is_empty() && *p != ".")
            .collect::<Vec<_>>()
            .join("/")
    );
    Ok((mount_id, norm))
}

pub fn join_ftp_uri(mount_id: &str, remote_path: &str) -> String {
    let clean = format!(
        "/{}",
        remote_path
            .split('/')
            .filter(|p| !p.is_empty() && *p != ".")
            .collect::<Vec<_>>()
            .join("/")
    );
    format!("ftp://{mount_id}{clean}")
}

fn unescape_proc_mount(text: &str) -> String {
    text.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

/// Lê montagens de rede ativas em /proc/mounts (mesma saída do Python).
pub fn read_proc_mounts() -> Vec<Value> {
    let Ok(texto) = std::fs::read_to_string("/proc/mounts") else {
        return vec![];
    };
    let mut out = vec![];
    for linha in texto.lines() {
        let parts: Vec<&str> = linha.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let fstype = parts[2];
        if NET_FS_TYPES.contains(&fstype) {
            out.push(json!({
                "source": unescape_proc_mount(parts[0]),
                "mountpoint": unescape_proc_mount(parts[1]),
                "fstype": fstype,
            }));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Parsers de listagem FTP (compartilhados por files.rs e transfers.rs)
// ---------------------------------------------------------------------------

/// Entrada de linha MLSD (RFC 3659): fatos separados por ';' e o nome após o
/// primeiro espaço (ftplib do Python faz `partition(' ')`).
#[derive(Debug, Clone, PartialEq)]
pub struct MlsdEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modify: Option<String>,
}

pub fn parse_mlsd_line(line: &str) -> Option<MlsdEntry> {
    let linha = line.trim_end_matches(['\r', '\n']);
    let (fatos, nome) = linha.split_once(' ')?;
    let nome = nome.trim().to_string();
    if nome.is_empty() || nome == "." || nome == ".." {
        return None;
    }
    let mut tipo = String::new();
    let mut size: u64 = 0;
    let mut modify: Option<String> = None;
    for fato in fatos.split(';') {
        let fato = fato.trim();
        if fato.is_empty() {
            continue;
        }
        let Some((chave, valor)) = fato.split_once('=') else { continue };
        match chave.trim().to_lowercase().as_str() {
            "type" => tipo = valor.trim().to_lowercase(),
            "size" => size = valor.trim().parse().unwrap_or(0),
            "modify" => modify = Some(valor.trim().to_string()),
            _ => {}
        }
    }
    let is_dir = matches!(tipo.as_str(), "dir" | "cdir" | "pdir");
    Some(MlsdEntry { name: nome, is_dir, size: if is_dir { 0 } else { size }, modify })
}

/// `_parse_ftp_mlsd_time`: "YYYYMMDDHHMMSS" → timestamp. O Python usa
/// datetime.strptime (naive) + .timestamp(), ou seja, interpreta como hora
/// LOCAL — réplica exata com chrono.
pub fn parse_ftp_mlsd_time(val: &str) -> Option<f64> {
    if val.is_empty() {
        return None;
    }
    let v: String = val.chars().take(14).collect();
    if v.len() < 14 {
        return None;
    }
    use chrono::TimeZone;
    let ano: i32 = v[0..4].parse().ok()?;
    let mes: u32 = v[4..6].parse().ok()?;
    let dia: u32 = v[6..8].parse().ok()?;
    let hora: u32 = v[8..10].parse().ok()?;
    let min: u32 = v[10..12].parse().ok()?;
    let seg: u32 = v[12..14].parse().ok()?;
    let dt = chrono::Local
        .with_ymd_and_hms(ano, mes, dia, hora, min, seg)
        .single()?;
    Some(dt.timestamp() as f64)
}

/// Entrada de linha LIST (fallback para servidores sem MLSD) — port da
/// `_LIST_LINE_RE` de app/files.py: ^([dl\-])([rwxstST\-]{9})\s+\d+\s+(\S+)\s+
/// (\S+)\s+(\d+)\s+([A-Za-z]{3}\s+\d{1,2}\s+(?:\d{2}:\d{2}|\d{4}))\s+(.+)$
#[derive(Debug, Clone, PartialEq)]
pub struct ListLine {
    pub is_dir: bool,
    pub is_link: bool,
    pub owner: String,
    pub group: String,
    pub size: u64,
    pub name: String,
}

pub fn parse_list_line(line: &str) -> Option<ListLine> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"^([dl\-])([rwxstST\-]{9})\s+\d+\s+(\S+)\s+(\S+)\s+(\d+)\s+([A-Za-z]{3}\s+\d{1,2}\s+(?:\d{2}:\d{2}|\d{4}))\s+(.+)$",
        )
        .unwrap()
    });
    let caps = re.captures(line.trim_end_matches(['\r', '\n']))?;
    let ftype = caps.get(1)?.as_str().to_string();
    let mut name = caps.get(7)?.as_str().to_string();
    if name.contains(" -> ") && ftype == "l" {
        name = name.split(" -> ").next().unwrap_or(&name).to_string();
    }
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    Some(ListLine {
        is_dir: ftype == "d",
        is_link: ftype == "l",
        owner: caps.get(3)?.as_str().to_string(),
        group: caps.get(4)?.as_str().to_string(),
        size: caps.get(5)?.as_str().parse().unwrap_or(0),
        name,
    })
}

/// Parser suplementar via `suppaftp::list` (formato Unix) — não usado no
/// caminho de paridade (mantemos a regex idêntica ao Python), mas disponível.

// ---------------------------------------------------------------------------
// Sessão FTP (suppaftp) — nova conexão por operação, como o open_ftp Python
// ---------------------------------------------------------------------------

pub enum FtpSessao {
    Plain(Box<FtpStream>),
    Tls(Box<RustlsFtpStream>),
}

/// Conecta com timeout de socket de 15 s em TODAS as operações (paridade do
/// `ftp.connect(host, port, timeout=15)` do Python, que seta o timeout do
/// socket). `prot_p` do Python ↔ canal de dados seguro do suppaftp.
fn tls_connector() -> Result<RustlsConnector, String> {
    let roots = suppaftp::rustls::RootCertStore::from_iter(
        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
    );
    let config = suppaftp::rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(RustlsConnector::from(Arc::new(config)))
}

impl FtpSessao {
    pub fn conectar(cfg: &Value) -> Result<Self, String> {
        let host = cfg["host"].as_str().unwrap_or("");
        let porta: u16 = cfg["port"].as_u64().unwrap_or(21) as u16;
        let usuario = cfg["username"].as_str().filter(|s| !s.is_empty()).unwrap_or("anonymous");
        let senha = cfg["password"].as_str().unwrap_or("");
        let tls = cfg["tls"].as_bool().unwrap_or(false);
        let resultado = (|| -> Result<Self, String> {
            let addr: SocketAddr = (host, porta)
                .to_socket_addrs()
                .map_err(|e| e.to_string())?
                .next()
                .ok_or_else(|| format!("Endereço inválido: {host}:{porta}"))?;
            let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(15))
                .map_err(|e| e.to_string())?;
            stream.set_read_timeout(Some(Duration::from_secs(15))).map_err(|e| e.to_string())?;
            stream.set_write_timeout(Some(Duration::from_secs(15))).map_err(|e| e.to_string())?;
            if tls {
                let s = RustlsFtpStream::connect_with_stream(stream).map_err(|e| e.to_string())?;
                let mut s = s
                    .into_secure(tls_connector()?, host)
                    .map_err(|e| e.to_string())?;
                s.login(usuario, senha).map_err(|e| e.to_string())?;
                Ok(FtpSessao::Tls(Box::new(s)))
            } else {
                let mut s = FtpStream::connect_with_stream(stream).map_err(|e| e.to_string())?;
                s.login(usuario, senha).map_err(|e| e.to_string())?;
                Ok(FtpSessao::Plain(Box::new(s)))
            }
        })();
        resultado.map_err(|e| format!("Falha ao conectar no FTP {host}:{porta}: {e}"))
    }

    pub fn cwd(&mut self, path: &str) -> Result<(), String> {
        let r = match self {
            FtpSessao::Plain(s) => s.cwd(path),
            FtpSessao::Tls(s) => s.cwd(path),
        };
        r.map_err(|e| e.to_string())
    }

    pub fn pwd(&mut self) -> Result<String, String> {
        let r = match self {
            FtpSessao::Plain(s) => s.pwd(),
            FtpSessao::Tls(s) => s.pwd(),
        };
        r.map_err(|e| e.to_string())
    }

    pub fn mkdir(&mut self, path: &str) -> Result<(), String> {
        let r = match self {
            FtpSessao::Plain(s) => s.mkdir(path),
            FtpSessao::Tls(s) => s.mkdir(path),
        };
        r.map_err(|e| e.to_string())
    }

    pub fn rmdir(&mut self, path: &str) -> Result<(), String> {
        let r = match self {
            FtpSessao::Plain(s) => s.rmdir(path),
            FtpSessao::Tls(s) => s.rmdir(path),
        };
        r.map_err(|e| e.to_string())
    }

    pub fn rm(&mut self, path: &str) -> Result<(), String> {
        let r = match self {
            FtpSessao::Plain(s) => s.rm(path),
            FtpSessao::Tls(s) => s.rm(path),
        };
        r.map_err(|e| e.to_string())
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        let r = match self {
            FtpSessao::Plain(s) => s.rename(from, to),
            FtpSessao::Tls(s) => s.rename(from, to),
        };
        r.map_err(|e| e.to_string())
    }

    pub fn size(&mut self, path: &str) -> Result<u64, String> {
        let r = match self {
            FtpSessao::Plain(s) => s.size(path),
            FtpSessao::Tls(s) => s.size(path),
        };
        r.map(|v| v as u64).map_err(|e| e.to_string())
    }

    pub fn list(&mut self, path: Option<&str>) -> Result<Vec<String>, String> {
        let r = match self {
            FtpSessao::Plain(s) => s.list(path),
            FtpSessao::Tls(s) => s.list(path),
        };
        r.map_err(|e| e.to_string())
    }

    /// MLSD cru (linhas); o parse fica com `parse_mlsd_line` (paridade do
    /// ftplib, que também devolve as linhas cruas para o caller).
    pub fn mlsd(&mut self, path: Option<&str>) -> Result<Vec<String>, String> {
        let r = match self {
            FtpSessao::Plain(s) => s.mlsd(path),
            FtpSessao::Tls(s) => s.mlsd(path),
        };
        r.map_err(|e| e.to_string())
    }

    /// RETR em blocos com callback de progresso (paridade do `retrbinary`).
    pub fn retr(
        &mut self,
        path: &str,
        bloco: usize,
        mut on_chunk: impl FnMut(&[u8]) -> Result<(), std::io::Error>,
    ) -> Result<(), String> {
        let ler = |stream: &mut dyn Read| -> Result<(), FtpError> {
            let mut buf = vec![0u8; bloco];
            loop {
                let n = stream.read(&mut buf).map_err(FtpError::ConnectionError)?;
                if n == 0 {
                    break;
                }
                on_chunk(&buf[..n]).map_err(FtpError::ConnectionError)?;
            }
            Ok(())
        };
        let r = match self {
            FtpSessao::Plain(s) => s.retr(path, ler),
            FtpSessao::Tls(s) => s.retr(path, ler),
        };
        r.map_err(|e| e.to_string())
    }

    /// STOR lendo do reader em blocos com callback de progresso (paridade do
    /// `storbinary` com `_ProgressReader`).
    pub fn stor(
        &mut self,
        path: &str,
        reader: &mut dyn Read,
        bloco: usize,
        mut on_chunk: impl FnMut(&[u8]) -> Result<(), std::io::Error>,
    ) -> Result<u64, String> {
        use std::io::Write;
        fn copiar<W: Read + Write>(
            ds: &mut W,
            reader: &mut dyn Read,
            bloco: usize,
            on_chunk: &mut impl FnMut(&[u8]) -> Result<(), std::io::Error>,
        ) -> Result<u64, FtpError> {
            let mut buf = vec![0u8; bloco];
            let mut total: u64 = 0;
            loop {
                let n = reader.read(&mut buf).map_err(FtpError::ConnectionError)?;
                if n == 0 {
                    break;
                }
                ds.write_all(&buf[..n]).map_err(FtpError::ConnectionError)?;
                on_chunk(&buf[..n]).map_err(FtpError::ConnectionError)?;
                total += n as u64;
            }
            Ok(total)
        }
        let r = match self {
            FtpSessao::Plain(s) => {
                let mut ds = s.put_with_stream(path).map_err(|e| e.to_string())?;
                let r = copiar(&mut ds, reader, bloco, &mut on_chunk);
                if r.is_ok() {
                    s.finalize_put_stream(ds).map_err(|e| e.to_string())?;
                }
                r
            }
            FtpSessao::Tls(s) => {
                let mut ds = s.put_with_stream(path).map_err(|e| e.to_string())?;
                let r = copiar(&mut ds, reader, bloco, &mut on_chunk);
                if r.is_ok() {
                    s.finalize_put_stream(ds).map_err(|e| e.to_string())?;
                }
                r
            }
        };
        r.map_err(|e| e.to_string())
    }

    pub fn quit(&mut self) {
        let _ = match self {
            FtpSessao::Plain(s) => s.quit(),
            FtpSessao::Tls(s) => s.quit(),
        };
    }
}

// ---------------------------------------------------------------------------
// MountManager
// ---------------------------------------------------------------------------

pub struct MountManager {
    path: PathBuf,
    mount_root: PathBuf,
    items: Mutex<BTreeMap<String, Value>>,
}

impl MountManager {
    pub fn new(data_dir: &Path, mount_root: &Path) -> Self {
        let mgr = Self {
            path: data_dir.join("mounts.json"),
            mount_root: mount_root.to_path_buf(),
            items: Mutex::new(BTreeMap::new()),
        };
        mgr.load();
        mgr
    }

    fn load(&self) {
        let Ok(texto) = std::fs::read_to_string(&self.path) else { return };
        let Ok(v) = serde_json::from_str::<Value>(&texto) else { return };
        let Some(obj) = v.as_object() else { return };
        let mut items = self.items.lock().unwrap();
        for (k, val) in obj {
            if k.is_empty() || !val.is_object() {
                continue;
            }
            items.insert(k.clone(), val.clone());
        }
    }

    fn save(&self, items: &BTreeMap<String, Value>) {
        if let Some(pai) = self.path.parent() {
            let _ = std::fs::create_dir_all(pai);
        }
        let texto = serde_json::to_string_pretty(items).unwrap_or_default();
        let tmp = self.path.with_extension("tmp");
        // modo 0600 como os.open(..., 0o600) do Python
        if std::fs::write(&tmp, texto).is_ok() {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }

    /// `_public_view` — mesma forma exata do Python.
    fn public_view(item: &Value, active_mps: &std::collections::HashSet<String>) -> Value {
        let kind = item["kind"].as_str().unwrap_or("");
        if kind == "smb" {
            let mp = item["mountpoint"].as_str().unwrap_or("");
            return json!({
                "id": item["id"],
                "kind": "smb",
                "name": item["name"],
                "host": item["host"],
                "share": item["share"],
                "username": item.get("username").and_then(Value::as_str).unwrap_or(""),
                "path": mp,
                "mounted": active_mps.contains(mp),
                "source": format!("//{}/{}", item["host"].as_str().unwrap_or(""), item["share"].as_str().unwrap_or("")),
            });
        }
        let porta = item.get("port").and_then(Value::as_u64).unwrap_or(21);
        let base = item.get("base_path").and_then(Value::as_str).unwrap_or("/");
        json!({
            "id": item["id"],
            "kind": "ftp",
            "name": item["name"],
            "host": item["host"],
            "port": porta,
            "username": item.get("username").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("anonymous"),
            "tls": item.get("tls").and_then(Value::as_bool).unwrap_or(false),
            "path": join_ftp_uri(item["id"].as_str().unwrap_or(""), base),
            "mounted": true,
            "source": format!(
                "{}://{}:{}",
                if item.get("tls").and_then(Value::as_bool).unwrap_or(false) { "ftps" } else { "ftp" },
                item["host"].as_str().unwrap_or(""),
                porta,
            ),
        })
    }

    pub fn list_mounts(&self) -> Vec<Value> {
        let proc = read_proc_mounts();
        let active_mps: std::collections::HashSet<String> = proc
            .iter()
            .filter_map(|m| m["mountpoint"].as_str().map(str::to_string))
            .collect();
        let items = self.items.lock().unwrap();
        let mut out: Vec<Value> = items.values().map(|i| Self::public_view(i, &active_mps)).collect();
        let known_mps: std::collections::HashSet<String> = out
            .iter()
            .filter(|i| i["kind"] == json!("smb"))
            .filter_map(|i| i["path"].as_str().map(str::to_string))
            .collect();
        for m in &proc {
            let mp = m["mountpoint"].as_str().unwrap_or("");
            if !mp.is_empty() && !known_mps.contains(mp) {
                let nome = Path::new(mp)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| mp.to_string());
                out.push(json!({
                    "id": format!("sys:{mp}"),
                    "kind": m["fstype"],
                    "name": if nome.is_empty() { mp } else { &nome },
                    "host": m["source"],
                    "path": mp,
                    "mounted": true,
                    "external": true,
                    "source": m["source"],
                }));
            }
        }
        out
    }

    pub fn get_ftp_config(&self, mount_id: &str) -> Result<Value, String> {
        let items = self.items.lock().unwrap();
        match items.get(mount_id) {
            Some(item) if item["kind"] == json!("ftp") => Ok(item.clone()),
            _ => Err(format!("Servidor FTP '{mount_id}' não encontrado.")),
        }
    }

    pub fn open_ftp(&self, mount_id: &str) -> Result<FtpSessao, String> {
        let cfg = self.get_ftp_config(mount_id)?;
        FtpSessao::conectar(&cfg)
    }

    /// Novo id com sufixo -2, -3… quando base já existe (como no Python).
    fn proximo_id(items: &BTreeMap<String, Value>, base_id: &str) -> String {
        if !items.contains_key(base_id) {
            return base_id.to_string();
        }
        let mut idx = 2;
        loop {
            let candidato = format!("{base_id}-{idx}");
            if !items.contains_key(&candidato) {
                return candidato;
            }
            idx += 1;
        }
    }

    pub fn add_smb(
        &self,
        name: &str,
        host: &str,
        share: &str,
        username: &str,
        password: &str,
        domain: &str,
        port: u16,
    ) -> Result<Value, String> {
        let host = host.trim().trim_start_matches('/').to_string();
        let share = share.trim().trim_matches('/').to_string();
        let name = if name.trim().is_empty() { format!("{host}/{share}") } else { name.trim().to_string() };
        if host.is_empty() || share.is_empty() {
            return Err("Informe o servidor (host/IP) e o compartilhamento.".into());
        }
        if ["\n", "\r", "\0", ".."].iter().any(|proibido| host.contains(proibido) || share.contains(proibido)) {
            return Err("Servidor ou compartilhamento inválido.".into());
        }

        let mount_id = {
            let items = self.items.lock().unwrap();
            Self::proximo_id(&items, &format!("smb-{}", slugify(&name)))
        };
        let mountpoint = self.mount_root.join(slugify(&mount_id));

        montar_cifs(&host, &share, &mountpoint, username, password, domain, port)?;

        let record = json!({
            "id": mount_id,
            "kind": "smb",
            "name": name,
            "host": host,
            "share": share,
            "username": username,
            "password": password,
            "domain": domain,
            "port": port,
            "mountpoint": mountpoint.display().to_string(),
        });
        let mp_str = mountpoint.display().to_string();
        {
            let mut items = self.items.lock().unwrap();
            items.insert(record["id"].as_str().unwrap_or("").to_string(), record.clone());
            self.save(&items);
        }
        let mut active = std::collections::HashSet::new();
        active.insert(mp_str);
        Ok(Self::public_view(&record, &active))
    }

    pub fn remount_smb(&self, mount_id: &str) -> Result<Value, String> {
        let cfg = {
            let items = self.items.lock().unwrap();
            match items.get(mount_id) {
                Some(item) if item["kind"] == json!("smb") => item.clone(),
                _ => return Err("Compartilhamento SMB não encontrado.".into()),
            }
        };
        montar_cifs(
            cfg["host"].as_str().unwrap_or(""),
            cfg["share"].as_str().unwrap_or(""),
            Path::new(cfg["mountpoint"].as_str().unwrap_or("/")),
            cfg.get("username").and_then(Value::as_str).unwrap_or(""),
            cfg.get("password").and_then(Value::as_str).unwrap_or(""),
            cfg.get("domain").and_then(Value::as_str).unwrap_or(""),
            cfg.get("port").and_then(Value::as_u64).unwrap_or(445) as u16,
        )?;
        let mp = cfg["mountpoint"].as_str().unwrap_or("").to_string();
        let mut active = std::collections::HashSet::new();
        active.insert(mp);
        Ok(Self::public_view(&cfg, &active))
    }

    pub fn add_ftp(
        &self,
        name: &str,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        tls: bool,
        base_path: &str,
    ) -> Result<Value, String> {
        let host = host.trim().to_string();
        let name = if name.trim().is_empty() { host.clone() } else { name.trim().to_string() };
        if host.is_empty() {
            return Err("Informe o endereço (host/IP) do servidor FTP.".into());
        }
        if port == 0 {
            return Err("Porta FTP inválida.".into());
        }
        let base_path = format!(
            "/{}",
            base_path
                .split('/')
                .filter(|p| !p.is_empty() && *p != ".")
                .collect::<Vec<_>>()
                .join("/")
        );

        let mount_id = {
            let items = self.items.lock().unwrap();
            Self::proximo_id(&items, &format!("ftp-{}", slugify(&name)))
        };
        let record = json!({
            "id": mount_id,
            "kind": "ftp",
            "name": name,
            "host": host,
            "port": port,
            "username": if username.trim().is_empty() { "anonymous" } else { username.trim() },
            "password": password,
            "tls": tls,
            "base_path": base_path,
        });
        // Testa a conexão antes de salvar (como o Python)
        {
            let mut ftp = FtpSessao::conectar(&record)?;
            if let Err(e) = ftp.cwd(&base_path) {
                ftp.quit();
                return Err(e);
            }
            ftp.quit();
        }
        {
            let mut items = self.items.lock().unwrap();
            items.insert(record["id"].as_str().unwrap_or("").to_string(), record.clone());
            self.save(&items);
        }
        Ok(Self::public_view(&record, &std::collections::HashSet::new()))
    }

    pub fn remove_mount(&self, mount_id: &str) -> Result<Value, String> {
        let item = {
            let items = self.items.lock().unwrap();
            items.get(mount_id).cloned()
        };
        let Some(item) = item else {
            return Err("Montagem não encontrada.".into());
        };
        if item["kind"] == json!("smb") {
            let mp = item["mountpoint"].as_str().unwrap_or("");
            let active: std::collections::HashSet<String> = read_proc_mounts()
                .iter()
                .filter_map(|m| m["mountpoint"].as_str().map(str::to_string))
                .collect();
            if active.contains(mp) {
                let (rc, _, stderr) = executar_com_timeout(
                    &["umount", mp],
                    Duration::from_secs(15),
                );
                if rc != 0 {
                    let erro = stderr.trim();
                    return Err(if erro.is_empty() {
                        "Não foi possível desmontar (pasta em uso).".into()
                    } else {
                        erro.to_string()
                    });
                }
            }
            let mp_path = Path::new(mp);
            if mp_path.is_dir() {
                let vazia = std::fs::read_dir(mp_path).map(|mut d| d.next().is_none()).unwrap_or(false);
                if vazia {
                    let _ = std::fs::remove_dir(mp_path);
                }
            }
        }
        {
            let mut items = self.items.lock().unwrap();
            items.remove(mount_id);
            self.save(&items);
        }
        Ok(json!({ "ok": true }))
    }
}

// ---------------------------------------------------------------------------
// mount.cifs / umount (subprocessos com timeout, como no Python)
// ---------------------------------------------------------------------------

/// Executa um comando com timeout (mesma semântica do subprocess.run do
/// Python: drena os pipes, mata no estouro) → (rc, stdout, stderr).
pub(crate) fn executar_com_timeout(cmd: &[&str], timeout: Duration) -> (i32, String, String) {
    use std::process::{Command, Stdio};
    let mut child = match Command::new(cmd[0])
        .args(&cmd[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(exc) => return (1, String::new(), exc.to_string()),
    };
    let t_out = crate::ipmi::drena_pipe(child.stdout.take());
    let t_err = crate::ipmi::drena_pipe(child.stderr.take());
    let ini = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                let out = t_out.join().unwrap_or_default();
                let err = t_err.join().unwrap_or_default();
                return (st.code().unwrap_or(-1), out, err);
            }
            Ok(None) => {
                if ini.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return (-1, String::new(), format!("Tempo esgotado ({} s)", timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(exc) => return (1, String::new(), exc.to_string()),
        }
    }
}

fn montar_cifs(
    host: &str,
    share: &str,
    mountpoint: &Path,
    username: &str,
    password: &str,
    domain: &str,
    port: u16,
) -> Result<(), String> {
    let mut opts: Vec<String> =
        vec!["rw".into(), "iocharset=utf8".into(), "file_mode=0664".into(), "dir_mode=0775".into()];
    if port != 0 && port != 445 {
        opts.push(format!("port={port}"));
    }
    let mut cred_path: Option<PathBuf> = None;
    let resultado = (|| -> Result<(), String> {
        if which_mount_cifs().is_err() {
            return Err("O utilitário mount.cifs não está instalado. Execute: apt install cifs-utils".into());
        }
        let _ = std::fs::create_dir_all(mountpoint);
        if !username.is_empty() {
            let tmp = std::env::temp_dir().join(format!("painel-smb-{}", std::process::id() * 1000 + faixa_aleatoria()));
            std::fs::write(&tmp, format!("username={username}\npassword={password}\n{}", if domain.is_empty() { String::new() } else { format!("domain={domain}\n") }))
                .map_err(|e| e.to_string())?;
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            cred_path = Some(tmp.clone());
            opts.push(format!("credentials={}", tmp.display()));
        } else {
            opts.push("guest".into());
        }
        let cmd = [
            "mount",
            "-t",
            "cifs",
            &format!("//{host}/{share}"),
            &mountpoint.display().to_string(),
            "-o",
            &opts.join(","),
        ];
        let (rc, out, err) = executar_com_timeout(&cmd, Duration::from_secs(20));
        if rc != 0 {
            let erro = if !err.trim().is_empty() {
                err.trim().to_string()
            } else if !out.trim().is_empty() {
                out.trim().to_string()
            } else {
                format!("código {rc}")
            };
            return Err(format!("Erro ao montar //{host}/{share}: {erro}"));
        }
        Ok(())
    })();
    if let Some(tmp) = cred_path {
        let _ = std::fs::remove_file(tmp);
    }
    resultado?;
    Ok(())
}

fn which_mount_cifs() -> Result<PathBuf, ()> {
    for dir in std::env::split_paths(&std::env::var("PATH").unwrap_or_default()) {
        let p = dir.join("mount.cifs");
        if p.is_file() {
            return Ok(p);
        }
    }
    for p in ["/sbin/mount.cifs", "/usr/sbin/mount.cifs"] {
        if Path::new(p).is_file() {
            return Ok(PathBuf::from(p));
        }
    }
    Err(())
}

fn faixa_aleatoria() -> u32 {
    // suficiente para exclusividade do arquivo de credenciais
    use std::time::{SystemTime, UNIX_EPOCH};
    (SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0) % 1000) as u32
}

// ---------------------------------------------------------------------------
// Testes
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_igual_ao_python() {
        assert_eq!(slugify("  Servidor de ARQUIVOS! "), "servidor-de-arquivos");
        // Run único de acentos vira um traço só; trim deixa vazio → "rede"
        assert_eq!(slugify("áéíóçã"), "rede");
        assert_eq!(slugify("café com leite"), "caf-com-leite");
        // underscores estão no conjunto permitido e NÃO são descartados
        assert_eq!(slugify("___"), "___");
        assert_eq!(slugify(""), "rede");
        // traços existentes são preservados (a regex só troca o que é PROIBIDO)
        assert_eq!(slugify("--a--b--"), "a--b");
        assert_eq!(slugify("123 456"), "123-456");
        let longo: String = "x".repeat(60);
        assert_eq!(slugify(&longo).len(), 40);
    }

    #[test]
    fn uris_ftp_iguais_ao_python() {
        assert_eq!(parse_ftp_uri("ftp://abc/docs/a.txt"), Ok(("abc".into(), "/docs/a.txt".into())));
        assert_eq!(parse_ftp_uri("ftp://abc"), Ok(("abc".into(), "/".into())));
        assert_eq!(parse_ftp_uri("ftp://abc/./x//y"), Ok(("abc".into(), "/x/y".into())));
        assert_eq!(parse_ftp_uri("http://x"), Err("Caminho FTP inválido".into()));
        assert_eq!(parse_ftp_uri("ftp://"), Err("Identificador do servidor FTP ausente".into()));
        assert_eq!(join_ftp_uri("abc", "/docs/"), "ftp://abc/docs");
        assert_eq!(join_ftp_uri("abc", "docs"), "ftp://abc/docs");
        assert_eq!(join_ftp_uri("abc", "/"), "ftp://abc/");
    }

    #[test]
    fn parse_mlsd_igual_ao_ftplib() {
        let e = parse_mlsd_line("type=dir;size=0;modify=20261205010203;UNIX.mode=0755 docs").unwrap();
        assert_eq!(e.name, "docs");
        assert!(e.is_dir);
        assert_eq!(e.size, 0);
        let f = parse_mlsd_line("type=file;size=128;modify=20261205010203 arquivo com espaco.txt").unwrap();
        assert_eq!(f.name, "arquivo com espaco.txt");
        assert!(!f.is_dir);
        assert_eq!(f.size, 128);
        assert!(parse_mlsd_line("type=file;size=1 .").is_none());
        assert!(parse_mlsd_line("semnome").is_none());
        // tempo interpretado como hora local (como o datetime do Python)
        let t = parse_ftp_mlsd_time("20261205010203").unwrap();
        assert!(t > 1_700_000_000.0);
        assert_eq!(parse_ftp_mlsd_time(""), None);
    }

    #[test]
    fn parse_list_igual_a_regex_do_python() {
        let l = parse_list_line("-rw-r--r-- 1 root root 4096 Dec  5 10:30 arquivo.txt").unwrap();
        assert!(!l.is_dir && !l.is_link);
        assert_eq!(l.owner, "root");
        assert_eq!(l.group, "root");
        assert_eq!(l.size, 4096);
        assert_eq!(l.name, "arquivo.txt");
        let d = parse_list_line("drwxr-xr-x 2 savio users 4096 Jan  1 2024 pasta").unwrap();
        assert!(d.is_dir);
        assert_eq!(d.name, "pasta");
        let link = parse_list_line("lrwxrwxrwx 1 savio users 7 Dec  5 10:30 atalho -> alvo.txt").unwrap();
        assert!(link.is_link);
        assert_eq!(link.name, "atalho");
        // linha sem data no formato reconhecido → None
        assert!(parse_list_line("total 12").is_none());
        assert!(parse_list_line("guarulhos").is_none());
    }

    #[test]
    fn mounts_json_persiste_e_lista_ftp() {
        let base = std::env::temp_dir().join(format!("cobalt-mounts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        // Fixture interoperável com o Python (dict id → record)
        std::fs::write(
            base.join("mounts.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "ftp-servidor-teste": {
                    "id": "ftp-servidor-teste", "kind": "ftp", "name": "Servidor Teste",
                    "host": "127.0.0.1", "port": 2121, "username": "teste",
                    "password": "teste", "tls": false, "base_path": "/docs"
                },
                "ftp-anon": {
                    "id": "ftp-anon", "kind": "ftp", "name": "anon",
                    "host": "127.0.0.1", "port": 21, "username": "",
                    "password": "", "tls": true, "base_path": "/"
                },
                "smb-arquivos": {
                    "id": "smb-arquivos", "kind": "smb", "name": "Arquivos",
                    "host": "nas.local", "share": "publico", "username": "joao",
                    "password": "s3cret", "domain": "CASA", "port": 445,
                    "mountpoint": "/mnt/painel/arquivos"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let mgr = MountManager::new(&base, Path::new("/mnt/painel"));

        let lista = mgr.list_mounts();
        assert_eq!(lista.len(), 3);
        let ftp = lista.iter().find(|m| m["id"] == json!("ftp-servidor-teste")).unwrap();
        assert_eq!(ftp["kind"], json!("ftp"));
        assert_eq!(ftp["path"], json!("ftp://ftp-servidor-teste/docs"));
        assert_eq!(ftp["source"], json!("ftp://127.0.0.1:2121"));
        assert_eq!(ftp["username"], json!("teste"));
        assert_eq!(ftp["mounted"], json!(true));
        let anon = lista.iter().find(|m| m["id"] == json!("ftp-anon")).unwrap();
        assert_eq!(anon["username"], json!("anonymous"), "usuário vazio → anonymous");
        assert_eq!(anon["tls"], json!(true));
        assert_eq!(anon["source"], json!("ftps://127.0.0.1:21"));
        let smb = lista.iter().find(|m| m["id"] == json!("smb-arquivos")).unwrap();
        assert_eq!(smb["source"], json!("//nas.local/publico"));
        assert_eq!(smb["mounted"], json!(false), "não está em /proc/mounts");
        assert_eq!(smb["path"], json!("/mnt/painel/arquivos"));

        // get_ftp_config
        let cfg = mgr.get_ftp_config("ftp-servidor-teste").unwrap();
        assert_eq!(cfg["host"], json!("127.0.0.1"));
        assert_eq!(cfg["base_path"], json!("/docs"));
        assert_eq!(
            mgr.get_ftp_config("inexistente").unwrap_err(),
            "Servidor FTP 'inexistente' não encontrado."
        );
        // config de smb não serve como FTP
        assert_eq!(
            mgr.get_ftp_config("smb-arquivos").unwrap_err(),
            "Servidor FTP 'smb-arquivos' não encontrado."
        );

        // remove ftp (sem umount) e persiste
        assert_eq!(mgr.remove_mount("ftp-servidor-teste").unwrap(), json!({ "ok": true }));
        assert_eq!(
            mgr.remove_mount("ftp-servidor-teste").unwrap_err(),
            "Montagem não encontrada."
        );
        assert_eq!(mgr.list_mounts().len(), 2);
        let disco = std::fs::read_to_string(base.join("mounts.json")).unwrap();
        assert!(!disco.contains("ftp-servidor-teste\""), "removido do disco");

        // SMB: validações sem depender de mount.cifs
        assert_eq!(
            mgr.add_smb("", "", "", "", "", "", 445).unwrap_err(),
            "Informe o servidor (host/IP) e o compartilhamento."
        );
        assert_eq!(
            mgr.add_smb("x", "host\nsujado", "share", "", "", "", 445).unwrap_err(),
            "Servidor ou compartilhamento inválido."
        );
        assert_eq!(
            mgr.add_smb("x", "host", "share/../..", "", "", "", 445).unwrap_err(),
            "Servidor ou compartilhamento inválido."
        );
        // host/share vazios após trim → erro
        assert_eq!(
            mgr.add_smb("x", "  /", "  /", "", "", "", 445).unwrap_err(),
            "Informe o servidor (host/IP) e o compartilhamento."
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn add_ftp_recusa_conexao_inacessivel() {
        let base = std::env::temp_dir().join(format!("cobalt-mounts2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let mgr = MountManager::new(&base, Path::new("/mnt/painel"));
        let erro = mgr.add_ftp("nao-existe", "127.0.0.1", 1, "a", "b", false, "/").unwrap_err();
        assert!(erro.starts_with("Falha ao conectar no FTP 127.0.0.1:1:"), "erro: {erro}");
        // nada foi salvo (o teste de conexão vem antes)
        assert!(mgr.list_mounts().is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn proc_mounts_do_fixture() {
        // read_proc_mounts lê /proc/mounts real; só valida o unescape via
        // string sintética (o filtro de tipos é coberto indiretamente).
        assert_eq!(unescape_proc_mount("/mnt/com\\040espaco"), "/mnt/com espaco");
        assert_eq!(unescape_proc_mount("a\\134b\\011c"), "a\\b\tc");
    }
}
