//! Provisionamento automático de servidores remotos por SSH.
//!
//! O Master usa o OpenSSH do sistema (`ssh`) com argumentos fixos e validação
//! estrita de host/usuário/porta. Senhas e chaves são usadas apenas em
//! arquivos temporários 0600 em tmpfs (removidos ao final) e nunca são persistidas nem
//! colocadas em `argv`. O token de enrollment vai pelo `stdin` do SSH, nunca
//! pela linha de comando.
//!
//! O host remoto é confiado na primeira conexão (TOFU) em
//! `DATA_DIR/infrastructure_known_hosts`; uma chave diferente interrompe a
//! conexão. Antes de instalar, o script remoto detecta um CobaltDeck já
//! existente e devolve apenas metadados não secretos para importação.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::Engine as _;
use rand::RngCore;
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use super::model::{
    clean_address, clean_name, clean_platform, ImportedNode, ProvisionInfo,
};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub const PROBE_MARKER: &str = "__CD_PROBE_";
const AGENT_UPLOAD_PREFIX: &str = "/tmp/.cobaltdeck-agent-";
const MAX_KEY_BYTES: usize = 32 * 1024;
const MAX_SECRET_CHARS: usize = 1024;
const MAX_PROBE_FILE_BYTES: usize = 1024 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(45);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(240);

const AGENT_UNIT: &str = r#"[Unit]
Description=CobaltDeck Agent (monitoramento por push HTTPS)
Documentation=https://github.com/SavioDesenvolver/CobaltDeck
Wants=network-online.target
After=network-online.target

[Service]
Type=simple
User=cobaltdeck-agent
Group=cobaltdeck-agent
ExecStart=/opt/painel/cobaltdeck-agent
Restart=on-failure
RestartSec=10s
TimeoutStopSec=20s

NoNewPrivileges=true
PrivateTmp=true
PrivateDevices=true
ProtectSystem=strict
ProtectHome=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
RestrictSUIDSGID=true
LockPersonality=true
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
ReadWritePaths=/var/lib/cobaltdeck-agent /etc/cobaltdeck-agent

[Install]
WantedBy=multi-user.target
"#;

#[derive(Clone, Debug)]
pub struct ProvisionContext {
    pub data_dir: PathBuf,
    pub master_url: String,
    pub fingerprint: String,
    pub agent_binary: PathBuf,
    pub ssh_bin: PathBuf,
}

impl ProvisionContext {
    pub fn default_ssh_bin() -> PathBuf {
        std::env::var("PANEL_SSH_BINARY")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("ssh"))
    }
}

/// Pedido validado de provisionamento. Não implementa `Debug` de propósito
/// para evitar que credenciais apareçam em logs ou mensagens de erro.
pub struct ProvisionRequest {
    pub node_id: Option<String>,
    pub name: Option<String>,
    pub address: String,
    pub ssh_port: u16,
    pub ssh_user: String,
    pub password: String,
    pub private_key: String,
    pub key_passphrase: String,
    pub sudo_password: String,
    pub platform: Option<String>,
}

impl ProvisionRequest {
    pub fn uses_key(&self) -> bool {
        !self.private_key.trim().is_empty()
    }
}

/// Valida o corpo JSON da rota `POST /api/v1/infrastructure/nodes/provision`.
pub fn parse_request(body: &Value) -> Result<ProvisionRequest, String> {
    let obj = body
        .as_object()
        .ok_or_else(|| "Corpo JSON inválido.".to_string())?;
    let address = clean_ssh_host(
        obj.get("address")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )?;
    let ssh_port = match obj.get("ssh_port") {
        None | Some(Value::Null) => 22u16,
        Some(value) => {
            let port = value
                .as_u64()
                .ok_or_else(|| "Porta SSH inválida.".to_string())?;
            if !(1..=65535).contains(&port) {
                return Err("Porta SSH deve estar entre 1 e 65535.".into());
            }
            port as u16
        }
    };
    let ssh_user = clean_ssh_user(
        obj.get("ssh_user")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )?;
    let password = obj
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let private_key = obj
        .get("private_key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let key_passphrase = obj
        .get("key_passphrase")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let sudo_password = obj
        .get("sudo_password")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    validate_secret_line(&password, "Senha SSH")?;
    validate_secret_line(&key_passphrase, "Senha da chave SSH")?;
    validate_secret_line(&sudo_password, "Senha sudo")?;
    if password.is_empty() && private_key.trim().is_empty() {
        return Err("Informe a senha SSH ou uma chave privada.".into());
    }
    if !private_key.trim().is_empty()
        && (private_key.len() > MAX_KEY_BYTES
            || private_key.contains('\0')
            || !private_key.contains("PRIVATE KEY"))
    {
        return Err("Chave privada inválida ou muito grande (máximo 32 KiB).".into());
    }
    let name = match obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(raw) => Some(clean_name(raw)?),
        None => None,
    };
    let platform = match obj
        .get("platform")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(raw) => Some(clean_platform(raw)?),
        None => None,
    };
    let node_id = match obj
        .get("node_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(id) => {
            if !valid_node_id(id) {
                return Err("Identificador de servidor inválido.".into());
            }
            Some(id.to_string())
        }
        None => None,
    };
    Ok(ProvisionRequest {
        node_id,
        name,
        address,
        ssh_port,
        ssh_user,
        password,
        private_key,
        key_passphrase,
        sudo_password,
        platform,
    })
}

pub fn clean_ssh_host(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(trimmed);
    let address = clean_address(unbracketed)?;
    if address.starts_with('-') || address.len() > 253 {
        return Err("address: host SSH inválido.".into());
    }
    let valid = if address.contains(':') {
        address.parse::<std::net::Ipv6Addr>().is_ok()
    } else {
        address
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            && !address.starts_with('.')
            && !address.ends_with('.')
    };
    if !valid {
        return Err("address: use somente hostname ou IP, sem caracteres especiais.".into());
    }
    Ok(address)
}

pub fn clean_ssh_user(raw: &str) -> Result<String, String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err("ssh_user: informe o usuário SSH.".into());
    }
    let mut chars = value.chars();
    let first = chars.next().unwrap_or('-');
    let valid_first = first.is_ascii_alphabetic() || first == '_';
    let valid_rest = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if !valid_first || !valid_rest || value.len() > 32 {
        return Err("ssh_user: usuário SSH inválido (use letras, números, '.', '_' e '-').".into());
    }
    Ok(value.to_string())
}

fn validate_secret_line(value: &str, label: &str) -> Result<(), String> {
    if value.chars().count() > MAX_SECRET_CHARS
        || value.chars().any(char::is_control)
    {
        return Err(format!(
            "{label} inválida (máximo {MAX_SECRET_CHARS} caracteres, sem caracteres de controle)."
        ));
    }
    Ok(())
}

pub fn valid_node_id(value: &str) -> bool {
    value.starts_with("nd_")
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

/// Resolve a URL pública do Master a partir de `PANEL_PUBLIC_URL` ou do
/// cabeçalho `Host` da requisição autenticada. Nunca aceita path/query.
pub fn resolve_master_url(
    headers: &axum::http::HeaderMap,
    tls: bool,
) -> Result<String, String> {
    if let Ok(raw) = std::env::var("PANEL_PUBLIC_URL") {
        if !raw.trim().is_empty() {
            return super::model::clean_api_url(&raw, "PANEL_PUBLIC_URL");
        }
    }
    if !tls {
        return Err(
            "Ative HTTPS no CobaltDeck antes de instalar o Agent automaticamente (o Agent exige TLS)."
                .into(),
        );
    }
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Não foi possível determinar o endereço público do Master.".to_string())?;
    super::model::clean_api_url(&format!("https://{host}"), "endereço do Master")
}

/// Fingerprint SHA-256 do certificado TLS do Master. `PANEL_AGENT_MASTER_FINGERPRINT`
/// permite uso atrás de proxy reverso; caso contrário lê `PANEL_TLS_CERT`.
pub fn master_fingerprint() -> Result<String, String> {
    if let Ok(raw) = std::env::var("PANEL_AGENT_MASTER_FINGERPRINT") {
        let normalized: String = raw
            .chars()
            .filter(|c| c.is_ascii_hexdigit())
            .flat_map(char::to_lowercase)
            .collect();
        if normalized.len() == 64 {
            return Ok(normalized);
        }
        if !raw.trim().is_empty() {
            return Err("PANEL_AGENT_MASTER_FINGERPRINT deve ser um SHA-256 hexadecimal (64 dígitos).".into());
        }
    }
    let cert = std::env::var("PANEL_TLS_CERT")
        .unwrap_or_else(|_| "/etc/painel/tls/cert.pem".into());
    let pem = fs::read(&cert).map_err(|exc| {
        format!("Não foi possível ler o certificado TLS do Master ({cert}): {exc}")
    })?;
    super::routes::certificate_fingerprint(&pem)
}

/// Localiza o binário do Agent ao lado do Master ou no build de desenvolvimento.
pub fn find_agent_binary() -> Result<PathBuf, String> {
    if let Ok(path) = std::env::var("PANEL_AGENT_BINARY") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!(
            "PANEL_AGENT_BINARY aponta para um arquivo inexistente: {}",
            path.display()
        ));
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("cobaltdeck-agent"));
        }
    }
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/release/cobaltdeck-agent"),
    );
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/debug/cobaltdeck-agent"),
    );
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| {
            "Binário cobaltdeck-agent não encontrado ao lado do Master. Atualize o painel ou compile o Agent."
                .to_string()
        })
}

#[derive(Clone, Debug, Default)]
pub struct ProbeResult {
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub systemd: bool,
    pub openssl: bool,
    pub base64: bool,
    pub panel_found: bool,
    pub panel_binary: bool,
    pub panel_service: Option<String>,
    pub panel_path: Option<String>,
    pub panel_data_dir: Option<String>,
    pub panel_settings: Option<Value>,
    pub panel_infrastructure: Option<Value>,
    pub warnings: Vec<String>,
}

impl ProbeResult {
    pub fn validate_environment(&self) -> Result<(), String> {
        if !self.os.eq_ignore_ascii_case("linux") {
            return Err(format!(
                "O provisionamento automático só suporta servidores Linux (detectado: {}).",
                if self.os.is_empty() { "desconhecido" } else { &self.os }
            ));
        }
        if !self.systemd {
            return Err(
                "O servidor remoto não está usando systemd; instale o Agent manualmente ou use um sistema com systemd."
                    .into(),
            );
        }
        let master_arch = std::env::consts::ARCH;
        let compatible = match master_arch {
            "x86_64" => matches!(self.arch.as_str(), "x86_64" | "amd64"),
            "aarch64" => matches!(self.arch.as_str(), "aarch64" | "arm64"),
            other => self.arch == other,
        };
        if !self.arch.is_empty() && !compatible {
            return Err(format!(
                "O Agent deste Master é para {master_arch}, mas o servidor remoto é {}.",
                self.arch
            ));
        }
        Ok(())
    }

    pub fn panel_info(
        &self,
        ssh_user: &str,
        ssh_port: u16,
        exclude_address: &str,
        now: i64,
    ) -> ProvisionInfo {
        let imported = self
            .panel_infrastructure
            .as_ref()
            .map(|value| extract_imported_nodes(value, exclude_address))
            .unwrap_or_default();
        ProvisionInfo {
            method: Some("ssh".into()),
            ssh_user: Some(ssh_user.to_string()),
            ssh_port: Some(ssh_port),
            provisioned_at: Some(now),
            panel_found: self.panel_found,
            panel_path: self.panel_path.clone(),
            panel_service: self.panel_service.clone(),
            imported_nodes: imported.len() as u32,
            panel_settings: self
                .panel_settings
                .as_ref()
                .and_then(extract_panel_settings),
            agent_installed: false,
            last_error: None,
        }
    }

    pub fn imported_nodes(&self, exclude_address: &str) -> Vec<ImportedNode> {
        self.panel_infrastructure
            .as_ref()
            .map(|value| extract_imported_nodes(value, exclude_address))
            .unwrap_or_default()
    }
}

pub fn extract_imported_nodes(infra: &Value, exclude_address: &str) -> Vec<ImportedNode> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let exclude = exclude_address.trim().to_ascii_lowercase();
    let Some(nodes) = infra.get("nodes").and_then(Value::as_array) else {
        return out;
    };
    for item in nodes {
        if out.len() >= 100 {
            break;
        }
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.get("id").and_then(Value::as_str) == Some("local")
            || obj.get("kind").and_then(Value::as_str) == Some("master")
        {
            continue;
        }
        let Some(raw_name) = obj.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(raw_address) = obj.get("address").and_then(Value::as_str) else {
            continue;
        };
        let Ok(name) = clean_name(raw_name) else {
            continue;
        };
        let Ok(address) = clean_address(raw_address) else {
            continue;
        };
        let key = address.to_ascii_lowercase();
        if key == exclude || !seen.insert(key) {
            continue;
        }
        let platform = clean_platform(
            obj.get("platform")
                .and_then(Value::as_str)
                .unwrap_or("linux"),
        )
        .unwrap_or_else(|_| "linux".into());
        let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let source_id = obj.get("id").and_then(Value::as_str).map(str::to_string);
        out.push(ImportedNode {
            name,
            address,
            platform,
            enabled,
            source_id,
        });
    }
    out
}

pub fn extract_panel_settings(settings: &Value) -> Option<Value> {
    let obj = settings.as_object()?;
    let mut out = Map::new();
    for key in ["power_idle_w", "power_max_w", "energy_price_per_kwh"] {
        if let Some(value) = obj.get(key).and_then(Value::as_f64) {
            if value.is_finite() && value >= 0.0 {
                out.insert(key.to_string(), Value::from(value));
            }
        }
    }
    for key in ["resolve_dns", "beta_media_drives"] {
        if let Some(value) = obj.get(key).and_then(Value::as_bool) {
            out.insert(key.to_string(), Value::from(value));
        }
    }
    if let Some(value) = obj.get("energy_currency").and_then(Value::as_str) {
        let value = value.trim();
        if (1..=6).contains(&value.chars().count())
            && !value.chars().any(char::is_control)
        {
            out.insert("energy_currency".to_string(), Value::from(value));
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

pub fn parse_probe_output(stdout: &str) -> Result<ProbeResult, String> {
    let mut map = HashMap::new();
    for line in stdout.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix(PROBE_MARKER) {
            if let Some((key, value)) = rest.split_once('=') {
                map.insert(key.trim().to_string(), value.to_string());
            }
        }
    }
    let hostname = map
        .get("HOST")
        .map(|value| sanitize_line(value, 128))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            "O servidor remoto não respondeu ao diagnóstico (verifique bash e permissões).".to_string()
        })?;
    let os = map
        .get("OS")
        .map(|value| sanitize_line(value, 64))
        .unwrap_or_default();
    let arch = map
        .get("ARCH")
        .map(|value| sanitize_line(value, 64))
        .unwrap_or_default();
    let flag = |key: &str| {
        map.get(key)
            .map(|value| value.trim() == "1")
            .unwrap_or(false)
    };
    let panel_found = flag("PANEL_FOUND");
    let panel_service = map
        .get("PANEL_SERVICE")
        .map(|value| sanitize_line(value, 64))
        .filter(|value| !value.is_empty());
    let panel_path = map
        .get("PANEL_PATH")
        .map(|value| sanitize_line(value, 256))
        .filter(|value| !value.is_empty());
    let panel_data_dir = map
        .get("PANEL_DATA_DIR")
        .map(|value| sanitize_line(value, 256))
        .filter(|value| !value.is_empty());
    let mut warnings = Vec::new();
    let (panel_settings, panel_infrastructure) = if panel_found {
        let mut decode = |key: &str, label: &str| -> Option<Value> {
            let raw = map.get(key)?;
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(raw.trim())
                .ok()?;
            if decoded.len() > MAX_PROBE_FILE_BYTES {
                warnings.push(format!("{label} do painel existente excede o limite de leitura."));
                return None;
            }
            match serde_json::from_slice::<Value>(&decoded) {
                Ok(value) => Some(value),
                Err(_) => {
                    warnings.push(format!(
                        "Não foi possível interpretar {label} do painel existente."
                    ));
                    None
                }
            }
        };
        (
            decode("SETTINGS", "settings.json"),
            decode("INFRA", "infrastructure.json"),
        )
    } else {
        (None, None)
    };
    Ok(ProbeResult {
        hostname,
        os,
        arch,
        systemd: flag("SYSTEMD"),
        openssl: flag("OPENSSL"),
        base64: flag("BASE64"),
        panel_found,
        panel_binary: flag("PANEL_BINARY"),
        panel_service,
        panel_path,
        panel_data_dir,
        panel_settings,
        panel_infrastructure,
        warnings,
    })
}

fn sanitize_line(value: &str, max: usize) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .chars()
        .take(max)
        .collect()
}

/// Sessão SSH de uma operação de provisionamento.
pub struct SshProvisioner {
    ctx: ProvisionContext,
    request: ProvisionRequest,
    _work_dir: tempfile::TempDir,
    askpass_dir: Option<tempfile::TempDir>,
    key_path: Option<PathBuf>,
    secret_path: Option<PathBuf>,
}

impl SshProvisioner {
    pub fn new(ctx: ProvisionContext, request: ProvisionRequest) -> Result<Self, String> {
        fs::create_dir_all(&ctx.data_dir).map_err(|exc| {
            format!(
                "Não foi possível acessar o diretório de dados do Master ({}): {exc}",
                ctx.data_dir.display()
            )
        })?;
        let runtime = Path::new("/dev/shm");
        let mut fs_info = std::mem::MaybeUninit::<libc::statfs>::uninit();
        if unsafe { libc::statfs(c"/dev/shm".as_ptr(), fs_info.as_mut_ptr()) } != 0
            || unsafe { fs_info.assume_init() }.f_type != libc::TMPFS_MAGIC
        {
            return Err("O provisionamento SSH requer /dev/shm em tmpfs para as credenciais temporárias.".into());
        }
        let work_dir = tempfile::Builder::new().prefix("cobaltdeck-ssh-").tempdir_in(runtime)
            .map_err(|exc| format!("Não foi possível preparar as credenciais temporárias: {exc}"))?;
        set_mode(work_dir.path(), 0o700)?;

        let known_hosts = ctx.data_dir.join("infrastructure_known_hosts");
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        options.mode(0o600);
        options
            .open(&known_hosts)
            .map_err(|exc| format!("Não foi possível preparar o known_hosts do painel: {exc}"))?;
        let _ = set_mode(&known_hosts, 0o600);

        let mut key_path = None;
        let mut secret_value: Option<String> = None;
        if request.uses_key() {
            let path = work_dir.path().join("id_key");
            let mut content = request.private_key.clone();
            if !content.ends_with('\n') {
                content.push('\n');
            }
            write_private_file(&path, content.as_bytes())?;
            key_path = Some(path);
            if !request.key_passphrase.is_empty() {
                secret_value = Some(request.key_passphrase.clone());
            }
        } else {
            secret_value = Some(request.password.clone());
        }
        let (askpass_dir, secret_path) = if let Some(secret) = secret_value {
            let secret_path = work_dir.path().join("secret");
            let mut content = secret;
            if !content.ends_with('\n') {
                content.push('\n');
            }
            write_private_file(&secret_path, content.as_bytes())?;
            // /dev/shm pode estar com noexec. O helper em disco só contém código.
            let helper = tempfile::Builder::new().prefix(".provision-helper-").tempdir_in(&ctx.data_dir)
                .map_err(|exc| format!("Não foi possível preparar o helper SSH: {exc}"))?;
            set_mode(helper.path(), 0o700)?;
            let askpass = helper.path().join("askpass.sh");
            write_private_file(&askpass, b"#!/bin/sh\nexec cat -- \"$CD_SSH_SECRET_FILE\"\n")?;
            set_mode(&askpass, 0o700)?;
            (Some(helper), Some(secret_path))
        } else {
            (None, None)
        };

        Ok(Self {
            ctx,
            request,
            _work_dir: work_dir,
            key_path,
            askpass_dir,
            secret_path,
        })
    }

    #[cfg(test)]
    pub fn work_dir(&self) -> &Path {
        self._work_dir.path()
    }

    pub fn request(&self) -> &ProvisionRequest {
        &self.request
    }

    fn ssh_command(&self, remote_command: &str) -> Command {
        let known_hosts = self.ctx.data_dir.join("infrastructure_known_hosts");
        let mut cmd = Command::new(&self.ctx.ssh_bin);
        cmd.arg("-F")
            .arg("/dev/null")
            .arg("-T")
            .arg("-o")
            .arg("BatchMode=no")
            .arg("-o")
            .arg("ConnectTimeout=10")
            .arg("-o")
            .arg("ServerAliveInterval=5")
            .arg("-o")
            .arg("ServerAliveCountMax=3")
            .arg("-o")
            .arg("StrictHostKeyChecking=accept-new")
            .arg("-o")
            .arg(format!("UserKnownHostsFile={}", known_hosts.display()))
            .arg("-o")
            .arg("GlobalKnownHostsFile=/dev/null")
            .arg("-o")
            .arg("UpdateHostKeys=no")
            .arg("-o")
            .arg("HashKnownHosts=no")
            .arg("-o")
            .arg("LogLevel=ERROR")
            .arg("-o")
            .arg("NumberOfPasswordPrompts=1")
            .arg("-o")
            .arg("IdentityAgent=none")
            .arg("-o")
            .arg("ForwardAgent=no")
            .arg("-o")
            .arg("ForwardX11=no")
            .arg("-o")
            .arg("ClearAllForwardings=yes")
            .arg("-o")
            .arg("PermitLocalCommand=no");
        if let Some(key_path) = &self.key_path {
            cmd.arg("-i")
                .arg(key_path)
                .arg("-o")
                .arg("IdentitiesOnly=yes")
                .arg("-o")
                .arg("PreferredAuthentications=publickey")
                .arg("-o")
                .arg("PubkeyAuthentication=yes")
                .arg("-o")
                .arg("PasswordAuthentication=no")
                .arg("-o")
                .arg("KbdInteractiveAuthentication=no");
        } else {
            cmd.arg("-o")
                .arg("PubkeyAuthentication=no")
                .arg("-o")
                .arg("PreferredAuthentications=password,keyboard-interactive")
                .arg("-o")
                .arg("PasswordAuthentication=yes")
                .arg("-o")
                .arg("KbdInteractiveAuthentication=yes");
        }
        cmd.arg("-p")
            .arg(self.request.ssh_port.to_string())
            .arg("-l")
            .arg(&self.request.ssh_user)
            .arg(&self.request.address)
            .arg(remote_command)
            .env_remove("SSH_AUTH_SOCK")
            .env_remove("SSH_ASKPASS")
            .env("LC_ALL", "C")
            .env("LANG", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let (Some(helper), Some(secret_path)) = (&self.askpass_dir, &self.secret_path) {
            cmd.env("SSH_ASKPASS", helper.path().join("askpass.sh"))
                .env("CD_SSH_SECRET_FILE", secret_path)
                .env("SSH_ASKPASS_REQUIRE", "force")
                .env("DISPLAY", ":0");
        }
        cmd
    }

    async fn run_ssh(
        &self,
        remote_command: &str,
        input: &[u8],
        timeout: Duration,
    ) -> Result<SshOutput, String> {
        let mut cmd = self.ssh_command(remote_command);
        let mut child = cmd.spawn().map_err(|exc| {
            format!("Não foi possível executar o OpenSSH (ssh): {exc}")
        })?;
        let mut stdin = child.stdin.take().expect("stdin do SSH redirecionado");
        let stdout = child.stdout.take().expect("stdout do SSH redirecionado");
        let stderr = child.stderr.take().expect("stderr do SSH redirecionado");
        let future = async {
            let write = async {
                let result = stdin.write_all(input).await;
                drop(stdin);
                // O SSH pode recusar a conexão antes de consumir o script.
                // Nesse caso, use o status e o diagnóstico do processo.
                match result {
                    Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => Err(error),
                    _ => Ok(()),
                }
            };
            let (status, _, stdout, stderr) = tokio::try_join!(
                child.wait(), write, read_ssh_output(stdout, 3 * 1024 * 1024),
                read_ssh_output(stderr, 64 * 1024),
            ).map_err(|exc| format!("Falha na comunicação por SSH: {exc}"))?;
            Ok(SshOutput { code: status.code(), ok: status.success(), stdout, stderr })
        };
        match tokio::time::timeout(timeout, future).await {
            Ok(result) => result,
            Err(_) => Err("Tempo limite excedido na operação SSH.".into()),
        }
    }

    async fn run_root_script(&self, script: &str, timeout: Duration) -> Result<SshOutput, String> {
        // Usuário comum com sudo: na falta de uma senha sudo separada, usa a
        // mesma senha informada para o SSH (o caso mais comum).
        let sudo_password = if self.request.sudo_password.is_empty() {
            &self.request.password
        } else {
            &self.request.sudo_password
        };
        let wrapped = wrap_root_script(script, sudo_password);
        self.run_ssh("bash -s", wrapped.as_bytes(), timeout).await
    }

    pub async fn probe(&self) -> Result<ProbeResult, String> {
        let output = self.run_root_script(PROBE_SCRIPT, PROBE_TIMEOUT).await?;
        if !output.ok {
            return Err(friendly_ssh_error(&output.stderr, output.code));
        }
        parse_probe_output(&output.stdout)
    }

    async fn upload_agent(&self) -> Result<String, String> {
        let bytes = fs::read(&self.ctx.agent_binary).map_err(|exc| {
            format!(
                "Binário do Agent não encontrado em {}: {exc}",
                self.ctx.agent_binary.display()
            )
        })?;
        if bytes.is_empty() || bytes.len() > 64 * 1024 * 1024 {
            return Err("Binário do Agent inválido ou muito grande.".into());
        }
        let remote_path = format!("{}{}", AGENT_UPLOAD_PREFIX, random_hex(12));
        let path = shell_quote(&remote_path);
        let command = format!("umask 077; set -C; cat > {path}");
        match self.run_ssh(&command, &bytes, UPLOAD_TIMEOUT).await {
            Ok(output) if output.ok => Ok(remote_path),
            result => {
                self.cleanup_upload(&remote_path).await;
                Err(match result {
                    Ok(output) => friendly_ssh_error(&output.stderr, output.code),
                    Err(error) => error,
                })
            }
        }
    }

    async fn cleanup_upload(&self, remote_path: &str) {
        let command = format!("rm -f -- {}", shell_quote(remote_path));
        let _ = self
            .run_ssh(&command, b"", Duration::from_secs(15))
            .await;
    }

    pub async fn install_agent(&self, node_id: &str, token: &str) -> Result<(), String> {
        let remote_path = self.upload_agent().await?;
        let script = build_install_script(&self.ctx, node_id, token, &remote_path);
        let result = self.run_root_script(&script, INSTALL_TIMEOUT).await;
        let error = match result {
            Ok(output) if output.ok && output.stdout.lines().any(|line| line == "__CD_INSTALL_OK=1") => return Ok(()),
            Ok(output) if output.ok => Some("O servidor remoto não confirmou a instalação do Agent.".into()),
            Ok(output) => Some(friendly_ssh_error(&output.stderr, output.code)),
            Err(error) => Some(error),
        };
        self.cleanup_upload(&remote_path).await;
        Err(error.unwrap_or_else(|| "Falha ao instalar o Agent no servidor remoto.".into()))
    }
}

async fn read_ssh_output(stream: impl AsyncRead + Unpin, limit: u64) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    stream.take(limit + 1).read_to_end(&mut bytes).await?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::other("saída do servidor remoto excedeu o limite"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

struct SshOutput {
    ok: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|exc| format!("Falha ao ajustar permissões de {}: {exc}", path.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

fn write_private_file(path: &Path, content: &[u8]) -> Result<(), String> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(path)
        .map_err(|exc| format!("Falha ao criar arquivo temporário: {exc}"))?;
    file.write_all(content)
        .map_err(|exc| format!("Falha ao gravar arquivo temporário: {exc}"))?;
    Ok(())
}

fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buffer);
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn wrap_root_script(script: &str, sudo_password: &str) -> String {
    let password = shell_quote(sudo_password);
    let mut out = String::new();
    out.push_str(
        "#!/bin/bash\n\
         set -euo pipefail\n\
         umask 077\n\
         if [ \"$(stat -f -c %T /dev/shm)\" != tmpfs ]; then\n\
           echo 'CobaltDeck requer /dev/shm em tmpfs' >&2; exit 1\n\
         fi\n\
         TMP=\"$(mktemp /dev/shm/.cobaltdeck-XXXXXX)\"\n\
         cleanup() { rm -f \"$TMP\"; }\n\
         trap cleanup EXIT\n\
         cat > \"$TMP\" <<'CD_ROOT_SCRIPT_EOF'\n",
    );
    out.push_str(script);
    if !script.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("CD_ROOT_SCRIPT_EOF\n");
    out.push_str("if [ \"$(id -u)\" -eq 0 ]; then\n  bash \"$TMP\"\n");
    out.push_str("elif [ -n ");
    out.push_str(&password);
    out.push_str(" ]; then\n  printf '%s\\n' ");
    out.push_str(&password);
    out.push_str(" | sudo -S -p '' bash \"$TMP\"\n");
    out.push_str("else\n  sudo -n bash \"$TMP\"\nfi\n");
    out
}

const PROBE_SCRIPT: &str = r#"set -u
host="$(hostname 2>/dev/null || uname -n 2>/dev/null || true)"
printf '__CD_PROBE_HOST=%s\n' "$host"
printf '__CD_PROBE_OS=%s\n' "$(uname -s 2>/dev/null || true)"
printf '__CD_PROBE_ARCH=%s\n' "$(uname -m 2>/dev/null || true)"
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
  printf '__CD_PROBE_SYSTEMD=1\n'
else
  printf '__CD_PROBE_SYSTEMD=0\n'
fi
if command -v openssl >/dev/null 2>&1; then
  printf '__CD_PROBE_OPENSSL=1\n'
else
  printf '__CD_PROBE_OPENSSL=0\n'
fi
if command -v base64 >/dev/null 2>&1; then
  printf '__CD_PROBE_BASE64=1\n'
else
  printf '__CD_PROBE_BASE64=0\n'
fi
DATA_DIR=/var/lib/painel
if [ -f /etc/painel/painel.env ]; then
  raw="$(sed -n 's/^[[:space:]]*PANEL_DATA_DIR[[:space:]]*=[[:space:]]*//p' /etc/painel/painel.env 2>/dev/null | tail -n 1 | tr -d '\r')"
  raw="${raw%\"}"; raw="${raw#\"}"; raw="${raw%\'}"; raw="${raw#\'}"
  case "$raw" in
    /*) case "$raw" in *..*|*[[:space:]]*) ;; *) DATA_DIR="$raw" ;; esac ;;
  esac
fi
PANEL_BINARY=0
if [ -x /opt/painel/cobaltdeck ] || [ -f /opt/painel/cobaltdeck ]; then
  PANEL_BINARY=1
fi
PANEL_DATA=0
if [ -f "$DATA_DIR/settings.json" ] || [ -f "$DATA_DIR/infrastructure.json" ]; then
  PANEL_DATA=1
fi
PANEL_SERVICE=""
if command -v systemctl >/dev/null 2>&1; then
  PANEL_SERVICE="$(systemctl is-active painel.service 2>/dev/null || true)"
fi
if [ -z "$PANEL_SERVICE" ] && [ -f /etc/systemd/system/painel.service ]; then
  PANEL_SERVICE="installed"
fi
PANEL_FOUND=0
if [ "$PANEL_BINARY" -eq 1 ] || [ "$PANEL_DATA" -eq 1 ] || [ -n "$PANEL_SERVICE" ]; then
  PANEL_FOUND=1
fi
printf '__CD_PROBE_PANEL_FOUND=%s\n' "$PANEL_FOUND"
printf '__CD_PROBE_PANEL_BINARY=%s\n' "$PANEL_BINARY"
printf '__CD_PROBE_PANEL_DATA_DIR=%s\n' "$DATA_DIR"
printf '__CD_PROBE_PANEL_SERVICE=%s\n' "$PANEL_SERVICE"
if [ -d /opt/painel ]; then
  printf '__CD_PROBE_PANEL_PATH=/opt/painel\n'
elif [ -d "$DATA_DIR" ]; then
  printf '__CD_PROBE_PANEL_PATH=%s\n' "$DATA_DIR"
fi
if [ "$PANEL_FOUND" -eq 1 ] && command -v base64 >/dev/null 2>&1; then
  if [ -f "$DATA_DIR/settings.json" ]; then
    printf '__CD_PROBE_SETTINGS=%s\n' "$(head -c 1048576 "$DATA_DIR/settings.json" 2>/dev/null | base64 | tr -d '\n')"
  fi
  if [ -f "$DATA_DIR/infrastructure.json" ]; then
    printf '__CD_PROBE_INFRA=%s\n' "$(head -c 1048576 "$DATA_DIR/infrastructure.json" 2>/dev/null | base64 | tr -d '\n')"
  fi
fi
exit 0
"#;

fn build_install_script(
    ctx: &ProvisionContext,
    node_id: &str,
    token: &str,
    agent_tmp_path: &str,
) -> String {
    let template = r#"set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
DEST=/opt/painel
DATA=/var/lib/cobaltdeck-agent
ETC=/etc/cobaltdeck-agent
AGENT_USER=cobaltdeck-agent
MASTER_CERT="$ETC/master.pem"
MASTER=@@MASTER@@
NODE_ID=@@NODE_ID@@
FINGERPRINT=@@FINGERPRINT@@
ENROLL_TOKEN=@@TOKEN@@
AGENT_SRC=@@AGENT_SRC@@
if [ ! -f "$AGENT_SRC" ]; then
  echo "O binário enviado do Agent não foi encontrado no servidor." >&2
  exit 1
fi
if ! command -v openssl >/dev/null 2>&1; then
  if command -v apt-get >/dev/null 2>&1; then
    apt-get update -qq
    apt-get install -y -qq openssl ca-certificates
  else
    echo "openssl não está instalado no servidor e não há apt-get disponível." >&2
    exit 1
  fi
fi
if ! command -v systemctl >/dev/null 2>&1; then
  echo "systemctl não encontrado no servidor." >&2
  exit 1
fi
install -d -m 755 "$DEST" /var/backups
install -m 755 "$AGENT_SRC" "$DEST/cobaltdeck-agent"
rm -f "$AGENT_SRC"
"$DEST/cobaltdeck-agent" --help >/dev/null 2>&1 || {
  echo "O binário do Agent não executou corretamente no servidor." >&2
  exit 1
}
install -d -m 700 "$DATA" "$ETC"
AUTHORITY="${MASTER#https://}"
AUTHORITY="${AUTHORITY%/}"
if [[ "$AUTHORITY" == \[* ]]; then
  if [[ "$AUTHORITY" =~ ^\[([0-9A-Fa-f:]+)\](:([0-9]+))?$ ]]; then
    HOST="${BASH_REMATCH[1]}"
    PORT="${BASH_REMATCH[3]:-443}"
  else
    echo "Endereço IPv6 do Master inválido." >&2
    exit 2
  fi
elif [[ "$AUTHORITY" =~ ^([A-Za-z0-9._-]+)(:([0-9]+))?$ ]]; then
  HOST="${BASH_REMATCH[1]}"
  PORT="${BASH_REMATCH[3]:-443}"
else
  echo "Hostname/porta do Master inválidos." >&2
  exit 2
fi
if (( PORT < 1 || PORT > 65535 )); then
  echo "Porta do Master inválida: $PORT" >&2
  exit 2
fi
if [[ "$HOST" == *:* ]]; then CONNECT="[$HOST]:$PORT"; else CONNECT="$HOST:$PORT"; fi
TMP_CERT="$ETC/.master-download.pem"
if ! timeout 20 openssl s_client -connect "$CONNECT" -servername "$HOST" -showcerts </dev/null 2>/dev/null \
    | openssl x509 -outform PEM > "$TMP_CERT"; then
  rm -f "$TMP_CERT"
  echo "Não foi possível obter o certificado TLS do Master em $MASTER." >&2
  exit 1
fi
ACTUAL="$(openssl x509 -in "$TMP_CERT" -outform DER 2>/dev/null | sha256sum | awk '{print $1}')"
EXPECTED="$(printf '%s' "$FINGERPRINT" | tr -d ':' | tr 'A-F' 'a-f')"
if [[ "$ACTUAL" != "$EXPECTED" ]]; then
  rm -f "$TMP_CERT"
  echo "Fingerprint do Master não confere (esperado $EXPECTED, encontrado $ACTUAL)." >&2
  exit 1
fi
mv "$TMP_CERT" "$MASTER_CERT"
chmod 644 "$MASTER_CERT"
if ! getent group "$AGENT_USER" >/dev/null 2>&1; then
  groupadd --system "$AGENT_USER"
fi
if ! id "$AGENT_USER" >/dev/null 2>&1; then
  useradd --system --gid "$AGENT_USER" --home-dir "$DATA" --shell /usr/sbin/nologin "$AGENT_USER"
fi
ARGS=(--master "$MASTER" --node-id "$NODE_ID" --data-dir "$DATA" --key-file "$ETC/agent.key" --once --reenroll --ca-cert "$MASTER_CERT" --fingerprint "$FINGERPRINT")
printf '%s\n' "$ENROLL_TOKEN" | "$DEST/cobaltdeck-agent" "${ARGS[@]}" --enroll-stdin
unset ENROLL_TOKEN
chown -R "$AGENT_USER:$AGENT_USER" "$DATA" "$ETC"
chmod 700 "$DATA" "$ETC"
chmod 600 "$ETC/agent.key" "$DATA/agent.json"
cat > /etc/systemd/system/cobaltdeck-agent.service <<'CD_AGENT_UNIT_EOF'
@@UNIT@@CD_AGENT_UNIT_EOF
chmod 644 /etc/systemd/system/cobaltdeck-agent.service
systemctl daemon-reload
systemctl enable cobaltdeck-agent.service >/dev/null 2>&1 || true
systemctl restart cobaltdeck-agent.service
sleep 1
if ! systemctl is-active --quiet cobaltdeck-agent.service; then
  systemctl --no-pager --full status cobaltdeck-agent.service | head -20 >&2 || true
  echo "O serviço do Agent não ficou ativo no servidor." >&2
  exit 1
fi
printf '__CD_INSTALL_OK=1\n'
"#;
    template
        .replace("@@MASTER@@", &shell_quote(&ctx.master_url))
        .replace("@@NODE_ID@@", &shell_quote(node_id))
        .replace("@@FINGERPRINT@@", &shell_quote(&ctx.fingerprint))
        .replace("@@TOKEN@@", &shell_quote(token))
        .replace("@@AGENT_SRC@@", &shell_quote(agent_tmp_path))
        .replace("@@UNIT@@", AGENT_UNIT)
}

fn friendly_ssh_error(stderr: &str, code: Option<i32>) -> String {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("host key verification failed")
        || lower.contains("remote host identification has changed")
    {
        return "A chave SSH do servidor mudou desde o último acesso. Verifique o servidor antes de continuar; se a mudança for esperada, remova a entrada antiga de known_hosts do painel.".into();
    }
    if lower.contains("permission denied")
        || lower.contains("no supported authentication methods")
        || lower.contains("authentication failed")
    {
        return "Acesso SSH recusado. Verifique usuário, senha/chave e se o login SSH é permitido nesse servidor.".into();
    }
    if lower.contains("connection refused") {
        return "Conexão SSH recusada. Verifique o endereço e a porta SSH informados.".into();
    }
    if lower.contains("connection timed out")
        || lower.contains("operation timed out")
        || lower.contains("timed out during banner exchange")
    {
        return "Tempo esgotado ao conectar por SSH. Verifique rede, firewall e a porta SSH.".into();
    }
    if lower.contains("could not resolve hostname")
        || lower.contains("name or service not known")
        || lower.contains("nodename nor servname")
    {
        return "Host não encontrado. Verifique o endereço informado.".into();
    }
    if lower.contains("no route to host") || lower.contains("network is unreachable") {
        return "Sem rota de rede até o servidor remoto.".into();
    }
    if lower.contains("sudo:") && lower.contains("password is required")
        || lower.contains("sudo:") && lower.contains("a terminal is required")
    {
        return "O usuário SSH precisa de senha sudo (ou use root / configure sudo sem senha).".into();
    }
    if lower.contains("sudo:") {
        return "Falha ao usar sudo no servidor remoto. Confira a senha e as permissões do usuário.".into();
    }
    for (marker, message) in [
        ("fingerprint do master não confere", "Fingerprint do Master não confere. Confira o endereço e o certificado TLS."),
        ("não foi possível obter o certificado tls", "O servidor remoto não conseguiu obter o certificado TLS do Master."),
        ("cobaltdeck requer /dev/shm em tmpfs", "O servidor remoto precisa de /dev/shm em tmpfs para executar o provisionamento."),
        ("o serviço do agent não ficou ativo", "O serviço do Agent não ficou ativo. Consulte o status do serviço no servidor remoto."),
        ("o binário do agent não executou", "O executável do Agent é incompatível com o servidor remoto."),
    ] {
        if lower.contains(marker) {
            return message.into();
        }
    }
    match code {
        Some(255) => "Não foi possível conectar por SSH ao servidor remoto.".into(),
        Some(value) => format!("A operação remota terminou com código {value}."),
        None => "A operação SSH foi interrompida sem resposta do servidor.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_dir(name: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cobaltdeck-test-provision-{name}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn request_json() -> Value {
        json!({
            "address": "10.0.0.20",
            "ssh_user": "admin",
            "password": "segredo-forte",
            "ssh_port": 2222,
        })
    }

    #[test]
    fn valida_host_usuario_porta_e_credenciais() {
        let request = parse_request(&request_json()).unwrap();
        assert_eq!(request.address, "10.0.0.20");
        assert_eq!(request.ssh_user, "admin");
        assert_eq!(request.ssh_port, 2222);
        assert!(parse_request(&json!({ "address": "-oProxyCommand=id", "ssh_user": "root", "password": "x" })).is_err());
        assert!(parse_request(&json!({ "address": "10.0.0.1; rm -rf /", "ssh_user": "root", "password": "x" })).is_err());
        assert!(parse_request(&json!({ "address": "10.0.0.1", "ssh_user": "-root", "password": "x" })).is_err());
        assert!(parse_request(&json!({ "address": "10.0.0.1", "ssh_user": "root" })).is_err());
        assert!(parse_request(&json!({ "address": "10.0.0.1", "ssh_user": "root", "password": "a\nb" })).is_err());
        assert!(parse_request(&json!({ "address": "10.0.0.1", "ssh_user": "root", "password": "x", "ssh_port": 0 })).is_err());
        assert!(parse_request(&json!({ "address": "10.0.0.1", "ssh_user": "root", "password": "x", "ssh_port": 70000 })).is_err());
        assert!(parse_request(&json!({ "address": "[::1]", "ssh_user": "root", "password": "x" })).is_ok());
        assert!(parse_request(&json!({ "address": "host.exemplo", "ssh_user": "root", "private_key": "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----" })).is_ok());
        assert!(parse_request(&json!({ "address": "host.exemplo", "ssh_user": "root", "private_key": "nao-e-chave" })).is_err());
    }

    #[test]
    fn script_de_instalacao_aceita_binario_temporario_0600() {
        let ctx = ProvisionContext {
            data_dir: PathBuf::from("/tmp/data"),
            master_url: "https://10.0.0.5:9443".into(),
            fingerprint: "a".repeat(64),
            agent_binary: PathBuf::from("/tmp/agent"),
            ssh_bin: PathBuf::from("ssh"),
        };
        let script =
            build_install_script(&ctx, "nd_teste", "token", "/tmp/.cobaltdeck-agent-abc");
        assert!(script.contains("if [ ! -f \"$AGENT_SRC\" ]; then"));
        assert!(!script.contains("if [ ! -x \"$AGENT_SRC\" ]; then"));
        assert!(script.contains("install -m 755 \"$AGENT_SRC\" \"$DEST/cobaltdeck-agent\""));
    }

    #[test]
    fn extrai_nos_e_settings_sem_segredos() {
        let infra = json!({
            "version": 1,
            "nodes": [
                { "id": "nd_a", "kind": "remote", "name": "Servidor A", "address": "10.0.0.10", "platform": "linux", "enabled": true },
                { "id": "nd_dup", "kind": "remote", "name": "Duplicado", "address": "10.0.0.10", "platform": "linux" },
                { "id": "nd_self", "kind": "remote", "name": "Próprio", "address": "10.0.0.20", "platform": "linux" },
                { "id": "local", "kind": "master", "name": "Master", "address": null },
                { "id": "nd_b", "kind": "remote", "name": "Servidor B", "address": "10.0.0.30", "platform": "debian", "enabled": false },
                { "id": "nd_bad", "kind": "remote", "name": "Inválido", "address": "host com espaço" }
            ]
        });
        let imported = extract_imported_nodes(&infra, "10.0.0.20");
        assert_eq!(imported.len(), 2);
        assert_eq!(imported[0].address, "10.0.0.10");
        assert_eq!(imported[1].enabled, false);
        let settings = json!({
            "power_idle_w": 12.5,
            "power_max_w": 80,
            "resolve_dns": true,
            "energy_currency": "R$",
            "token_secreto": "não copiar",
            "energy_price_per_kwh": -1
        });
        let summary = extract_panel_settings(&settings).unwrap();
        assert_eq!(summary["power_idle_w"], json!(12.5));
        assert!(summary.get("token_secreto").is_none());
        assert!(summary.get("energy_price_per_kwh").is_none());
    }

    #[test]
    fn interpreta_saida_do_probe_com_painel_existente() {
        let settings = base64::engine::general_purpose::STANDARD
            .encode(br#"{"power_idle_w":10.0,"resolve_dns":true}"#);
        let infra = base64::engine::general_purpose::STANDARD
            .encode(br#"{"nodes":[{"id":"nd_x","name":"Outro","address":"10.0.0.30","platform":"linux"}]}"#);
        let stdout = format!(
            "banner do ssh\n__CD_PROBE_HOST=node-02\n__CD_PROBE_OS=Linux\n__CD_PROBE_ARCH=x86_64\n__CD_PROBE_SYSTEMD=1\n__CD_PROBE_OPENSSL=1\n__CD_PROBE_BASE64=1\n__CD_PROBE_PANEL_FOUND=1\n__CD_PROBE_PANEL_BINARY=1\n__CD_PROBE_PANEL_PATH=/opt/painel\n__CD_PROBE_PANEL_SERVICE=active\n__CD_PROBE_SETTINGS={settings}\n__CD_PROBE_INFRA={infra}\n"
        );
        let probe = parse_probe_output(&stdout).unwrap();
        assert_eq!(probe.hostname, "node-02");
        assert!(probe.panel_found);
        assert_eq!(probe.panel_path.as_deref(), Some("/opt/painel"));
        assert_eq!(probe.panel_service.as_deref(), Some("active"));
        assert_eq!(probe.imported_nodes("10.0.0.20").len(), 1);
        let info = probe.panel_info("root", 22, "10.0.0.20", 100);
        assert_eq!(info.imported_nodes, 1);
        assert_eq!(info.panel_settings.unwrap()["power_idle_w"], json!(10.0));
        assert!(parse_probe_output("sem marcador").is_err());
    }

    #[test]
    fn valida_ambiente_remoto() {
        let mut probe = ProbeResult {
            hostname: "node".into(),
            os: "Linux".into(),
            arch: std::env::consts::ARCH.into(),
            systemd: true,
            ..ProbeResult::default()
        };
        assert!(probe.validate_environment().is_ok());
        probe.systemd = false;
        assert!(probe.validate_environment().is_err());
        probe.systemd = true;
        probe.os = "FreeBSD".into();
        assert!(probe.validate_environment().is_err());
        probe.os = "Linux".into();
        probe.arch = "arquitetura-estranha".into();
        assert!(probe.validate_environment().is_err());
    }

    #[test]
    fn erro_ssh_vira_mensagem_clara_sem_credencial() {
        assert!(friendly_ssh_error("Permission denied (publickey,password).", Some(255)).contains("Acesso SSH recusado"));
        assert!(friendly_ssh_error("Host key verification failed.", Some(255)).contains("chave SSH do servidor mudou"));
        assert!(friendly_ssh_error("sudo: a password is required", Some(1)).contains("senha sudo"));
        assert!(friendly_ssh_error("Fingerprint do Master não confere.", Some(1)).contains("Fingerprint do Master não confere"));
        assert!(!friendly_ssh_error("erro sudo: segredo de teste", Some(1)).contains("segredo"));
        assert!(!friendly_ssh_error("erro remoto: cde_segredo", Some(1)).contains("segredo"));
    }

    fn fake_ssh(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("ssh-fake.sh");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        set_mode(&path, 0o755).unwrap();
        path
    }

    fn context(dir: &Path, ssh_bin: PathBuf) -> ProvisionContext {
        let agent = dir.join("cobaltdeck-agent");
        fs::write(&agent, b"agent-binario").unwrap();
        ProvisionContext {
            data_dir: dir.join("data"),
            master_url: "https://10.0.0.5:9443".into(),
            fingerprint: "a".repeat(64),
            agent_binary: agent,
            ssh_bin,
        }
    }

    #[tokio::test]
    async fn probe_usa_askpass_e_nao_expoe_senha_em_argv() {
        let dir = temp_dir("probe");
        let args_log = dir.join("args.log");
        let askpass_log = dir.join("askpass.log");
        let ssh = fake_ssh(
            &dir,
            &format!(
                "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > {}\nprintf '%s\\n' \"$SSH_ASKPASS\" > {}\nif [ -n \"$SSH_ASKPASS\" ]; then \"$SSH_ASKPASS\" > {}.out; fi\ncat >/dev/null\nprintf '__CD_PROBE_HOST=node-02\\n__CD_PROBE_OS=Linux\\n__CD_PROBE_ARCH=%s\\n__CD_PROBE_SYSTEMD=1\\n__CD_PROBE_OPENSSL=1\\n__CD_PROBE_BASE64=1\\n__CD_PROBE_PANEL_FOUND=0\\n' \"$(uname -m)\"\n",
                shell_quote(&args_log.to_string_lossy()),
                shell_quote(&askpass_log.to_string_lossy()),
                shell_quote(&askpass_log.to_string_lossy()),
            ),
        );
        let ctx = context(&dir, ssh);
        let request = parse_request(&request_json()).unwrap();
        let session = SshProvisioner::new(ctx, request).unwrap();
        let work_dir = session.work_dir().to_path_buf();
        let probe = session.probe().await.unwrap();
        assert_eq!(probe.hostname, "node-02");
        let args = fs::read_to_string(&args_log).unwrap();
        assert!(args.contains("10.0.0.20"));
        assert!(args.contains("admin"));
        assert!(args.contains("2222"));
        assert!(!args.contains("segredo-forte"), "senha nunca pode ir em argv");
        assert!(args.contains("StrictHostKeyChecking=accept-new"));
        assert!(args.contains("UserKnownHostsFile="));
        assert!(args.contains("IdentityAgent=none"));
        let askpass_path = fs::read_to_string(&askpass_log).unwrap();
        assert!(askpass_path.contains("askpass.sh"));
        let secret = fs::read_to_string(format!("{}.out", askpass_log.to_string_lossy())).unwrap();
        assert_eq!(secret.trim(), "segredo-forte");
        assert!(work_dir.exists());
        drop(session);
        assert!(!work_dir.exists(), "arquivos temporários devem ser removidos");
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn install_envia_binario_e_token_por_stdin() {
        let dir = temp_dir("install");
        let args_log = dir.join("args.log");
        let stdin_log = dir.join("stdin.log");
        let ssh = fake_ssh(
            &dir,
            &format!(
                "for a in \"$@\"; do printf '%s\\n' \"$a\"; done >> {}\nprintf '\\n---CALL---\\n' >> {}\ncat >> {}\nprintf '__CD_INSTALL_OK=1\\n'\n",
                shell_quote(&args_log.to_string_lossy()),
                shell_quote(&stdin_log.to_string_lossy()),
                shell_quote(&stdin_log.to_string_lossy()),
            ),
        );
        let ctx = context(&dir, ssh);
        let request = parse_request(&request_json()).unwrap();
        let session = SshProvisioner::new(ctx, request).unwrap();
        let work_dir = session.work_dir().to_path_buf();
        session
            .install_agent("nd_teste", "cde_token_super_secreto")
            .await
            .unwrap();
        let args = fs::read_to_string(&args_log).unwrap();
        let stdin = fs::read_to_string(&stdin_log).unwrap();
        assert!(!args.contains("cde_token_super_secreto"), "token nunca vai em argv");
        assert!(!args.contains("segredo-forte"), "senha nunca vai em argv");
        assert!(stdin.contains("agent-binario"), "upload envia o binário pelo stdin");
        assert!(stdin.contains("cde_token_super_secreto"), "instalação envia o token pelo stdin");
        assert!(stdin.contains("--enroll-stdin"));
        assert!(stdin.contains("sudo -S -p '' bash"));
        assert!(
            stdin.contains("printf '%s\\n' 'segredo-forte' | sudo -S -p '' bash"),
            "sem senha sudo separada, usa a senha SSH para sudo"
        );
        drop(session);
        assert!(!work_dir.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn falha_do_ssh_limpa_arquivo_enviado_e_mapeia_erro() {
        let dir = temp_dir("cleanup");
        let counter = dir.join("count");
        let ssh = fake_ssh(
            &dir,
            &format!(
                "n=0; [ -f {c} ] && n=$(cat {c}); n=$((n+1)); printf '%s' \"$n\" > {c}\ncat >/dev/null\nif [ \"$n\" -eq 2 ]; then printf 'Permission denied (publickey,password).\\n' >&2; exit 255; fi\nexit 0\n",
                c = shell_quote(&counter.to_string_lossy()),
            ),
        );
        let ctx = context(&dir, ssh);
        let request = parse_request(&request_json()).unwrap();
        let session = SshProvisioner::new(ctx, request).unwrap();
        let error = session.install_agent("nd_teste", "cde_token").await.unwrap_err();
        assert!(error.contains("Acesso SSH recusado"));
        // Terceira chamada é o rm -f de limpeza.
        assert_eq!(fs::read_to_string(&counter).unwrap(), "3");
        let _ = fs::remove_dir_all(dir);
    }
}
