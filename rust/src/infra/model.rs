//! Modelo e validações do Data Center Mode (Fase 1).
//!
//! Nada aqui altera o modo single-server: o arquivo `infrastructure.json` é
//! separado de `settings.json` e só é consultado pelas rotas
//! `/api/v1/infrastructure/*` (extras Rust-only).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const SCHEMA_VERSION: u32 = 1;
pub const LOCAL_NODE_ID: &str = "local";

/// Tempo atual em segundos desde a época (mesmo relógio usado em `update.rs`).
pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AgentInfo {
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub last_seen: Option<i64>,
    /// Somente o hash SHA-256 do token permanente; removido do JSON público.
    #[serde(default)]
    pub token_hash: Option<String>,
}

fn default_docker_socket() -> String {
    "/var/run/docker.sock".into()
}

fn default_true() -> bool {
    true
}

fn default_libvirt_uri() -> String {
    "qemu:///system".into()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DockerConnection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_docker_socket")]
    pub socket: String,
}

impl Default for DockerConnection {
    fn default() -> Self {
        Self {
            enabled: false,
            socket: default_docker_socket(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProxmoxConnection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub token_id: String,
    #[serde(default)]
    pub token_secret_enc: String,
    #[serde(default)]
    pub ca_cert: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LibvirtConnection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_libvirt_uri")]
    pub uri: String,
}

impl Default for LibvirtConnection {
    fn default() -> Self {
        Self {
            enabled: false,
            uri: default_libvirt_uri(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct IpmiConnection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password_enc: String,
    #[serde(default)]
    pub interface: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RedfishConnection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password_enc: String,
    #[serde(default)]
    pub ca_cert: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WolConnection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub mac: String,
    #[serde(default)]
    pub broadcast: String,
    #[serde(default = "default_true")]
    pub secure_on: bool,
    /// Senha SecureOn (4 ou 6 bytes) cifrada em repouso; nunca exposta.
    #[serde(default)]
    pub secure_password_enc: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NodeConnections {
    #[serde(default)]
    pub docker: DockerConnection,
    #[serde(default)]
    pub proxmox: ProxmoxConnection,
    #[serde(default)]
    pub libvirt: LibvirtConnection,
    #[serde(default)]
    pub ipmi: IpmiConnection,
    #[serde(default)]
    pub redfish: RedfishConnection,
    #[serde(default)]
    pub wol: WolConnection,
}

impl NodeConnections {
    /// Normaliza valores vazios e limita o que pode ir para o JSON público.
    pub fn sanitized(mut self) -> Self {
        if self.docker.socket.trim().is_empty() {
            self.docker.socket = default_docker_socket();
        }
        if self.libvirt.uri.trim().is_empty() {
            self.libvirt.uri = default_libvirt_uri();
        }
        if self.wol.broadcast.trim().is_empty() {
            self.wol.broadcast = "255.255.255.255".into();
        }
        self
    }

    /// Nunca expõe `*_enc`; informa apenas se a credencial está configurada.
    pub fn public_json(&self) -> Value {
        json!({
            "docker": {
                "enabled": self.docker.enabled,
                "socket": self.docker.socket,
            },
            "proxmox": {
                "enabled": self.proxmox.enabled,
                "url": self.proxmox.url,
                "token_id": self.proxmox.token_id,
                "configured": !self.proxmox.token_secret_enc.is_empty(),
                "ca_cert": self.proxmox.ca_cert,
            },
            "libvirt": {
                "enabled": self.libvirt.enabled,
                "uri": self.libvirt.uri,
            },
            "ipmi": {
                "enabled": self.ipmi.enabled,
                "host": self.ipmi.host,
                "username": self.ipmi.username,
                "configured": !self.ipmi.password_enc.is_empty(),
                "interface": self.ipmi.interface,
            },
            "redfish": {
                "enabled": self.redfish.enabled,
                "url": self.redfish.url,
                "username": self.redfish.username,
                "configured": !self.redfish.password_enc.is_empty(),
                "ca_cert": self.redfish.ca_cert,
            },
            "wol": {
                "enabled": self.wol.enabled,
                "mac": self.wol.mac,
                "broadcast": self.wol.broadcast,
                "secure_on": self.wol.secure_on,
                "configured": !self.wol.secure_password_enc.is_empty(),
            },
        })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProvisionInfo {
    /// `ssh` (instalado pelo Master) ou `imported` (metadados vindos de outro
    /// painel). Nenhuma credencial SSH é persistida aqui.
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub ssh_user: Option<String>,
    #[serde(default)]
    pub ssh_port: Option<u16>,
    #[serde(default)]
    pub provisioned_at: Option<i64>,
    #[serde(default)]
    pub panel_found: bool,
    #[serde(default)]
    pub panel_path: Option<String>,
    #[serde(default)]
    pub panel_service: Option<String>,
    #[serde(default)]
    pub imported_nodes: u32,
    /// Resumo não secreto de `settings.json` do painel encontrado no servidor.
    #[serde(default)]
    pub panel_settings: Option<Value>,
    #[serde(default)]
    pub agent_installed: bool,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Metadados não secretos de um servidor encontrado em outro CobaltDeck.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ImportedNode {
    pub name: String,
    pub address: String,
    #[serde(default = "default_platform")]
    pub platform: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub source_id: Option<String>,
}

/// Entrada usada pelo provisionamento SSH para criar/atualizar um servidor e
/// importar metadados de outro painel na mesma operação.
#[derive(Clone, Debug)]
pub struct ProvisionedNodeSpec {
    pub name: String,
    pub address: String,
    pub platform: String,
    pub info: ProvisionInfo,
    pub imported: Vec<ImportedNode>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    /// `master` (Node local sintético) ou `remote`.
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub address: Option<String>,
    #[serde(default = "default_platform")]
    pub platform: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub agent: AgentInfo,
    #[serde(default)]
    pub connections: NodeConnections,
    #[serde(default)]
    pub provisioning: Option<ProvisionInfo>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

fn default_platform() -> String {
    "linux".into()
}

fn default_enabled() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InfraSettings {
    #[serde(default = "default_poll")]
    pub poll_secs: u64,
    #[serde(default = "default_stale")]
    pub stale_after_secs: u64,
    #[serde(default = "default_retention")]
    pub retention_hours: u64,
}

fn default_poll() -> u64 {
    10
}
fn default_stale() -> u64 {
    35
}
fn default_retention() -> u64 {
    168
}

impl Default for InfraSettings {
    fn default() -> Self {
        Self {
            poll_secs: default_poll(),
            stale_after_secs: default_stale(),
            retention_hours: default_retention(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoreFile {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub settings: InfraSettings,
    #[serde(default)]
    pub nodes: Vec<Node>,
    /// Reservado para os tokens de enrollment da Fase 2 (só hashes).
    #[serde(default)]
    pub enrollments: Vec<Value>,
    /// Papéis por usuário: viewer, operator ou admin. Vazio = admin (MVP
    /// anterior), preservando o comportamento de quem já usa o painel.
    #[serde(default)]
    pub roles: BTreeMap<String, String>,
    /// Conectores configurados para o Node local sintético (Docker, libvirt,
    /// IPMI/Redfish/WoL). O Node local continua sem Agent.
    #[serde(default)]
    pub local_connections: NodeConnections,
    /// Regras de exportação configuradas pelo administrador.
    #[serde(default)]
    pub export_jobs: Vec<Value>,
}

fn default_version() -> u32 {
    SCHEMA_VERSION
}

impl Default for StoreFile {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            enabled: false,
            settings: InfraSettings::default(),
            nodes: Vec::new(),
            enrollments: Vec::new(),
            roles: BTreeMap::new(),
            local_connections: NodeConnections::default(),
            export_jobs: Vec::new(),
        }
    }
}

/// Erro tipado para mapear em 400/404/500 sem acoplar o store ao Axum.
#[derive(Debug)]
pub enum InfraError {
    Invalid(String),
    NotFound(String),
    Unauthorized(String),
    Forbidden(String),
    Conflict(String),
    TooMany(String),
    Io(String),
    /// Falha ao falar com um serviço externo (ex.: SSH de provisionamento).
    Upstream(String),
}

impl InfraError {
    pub fn message(&self) -> &str {
        match self {
            InfraError::Invalid(m)
            | InfraError::NotFound(m)
            | InfraError::Unauthorized(m)
            | InfraError::Forbidden(m)
            | InfraError::Conflict(m)
            | InfraError::TooMany(m)
            | InfraError::Io(m)
            | InfraError::Upstream(m) => m,
        }
    }
}

impl From<String> for InfraError {
    fn from(value: String) -> Self {
        InfraError::Invalid(value)
    }
}

// ---------------------------------------------------------------------------
// Validação de campos
// ---------------------------------------------------------------------------

pub fn clean_name(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("name: informe um nome para o Node".into());
    }
    if s.chars().count() > 64 {
        return Err("name: use no máximo 64 caracteres".into());
    }
    if s.chars().any(|c| c.is_control()) {
        return Err("name: não use caracteres de controle".into());
    }
    Ok(s.to_string())
}

pub fn clean_address(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("address: informe o hostname ou IP do Node".into());
    }
    if s.chars().count() > 255 {
        return Err("address: use no máximo 255 caracteres".into());
    }
    if s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("address: não use espaços nem caracteres de controle".into());
    }
    if s.contains("://") {
        return Err("address: informe só o hostname ou IP, sem http:// ou https://".into());
    }
    Ok(s.to_string())
}

pub fn clean_platform(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok("linux".into());
    }
    if s.chars().count() > 32
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err("platform: use letras, números, '.', '_' e '-' (até 32 caracteres)".into());
    }
    Ok(s.to_ascii_lowercase())
}

pub fn clean_settings(value: &Value) -> Result<InfraSettings, String> {
    let obj = value.as_object().ok_or("settings deve ser um objeto.")?;
    let mut out = InfraSettings::default();
    if let Some(v) = obj.get("poll_secs") {
        let n = v
            .as_u64()
            .ok_or("settings.poll_secs deve ser um número inteiro.")?;
        if !(2..=3600).contains(&n) {
            return Err("settings.poll_secs: use um valor entre 2 e 3600 segundos".into());
        }
        out.poll_secs = n;
    }
    if let Some(v) = obj.get("stale_after_secs") {
        let n = v
            .as_u64()
            .ok_or("settings.stale_after_secs deve ser um número inteiro.")?;
        if !(5..=86400).contains(&n) {
            return Err("settings.stale_after_secs: use um valor entre 5 e 86400 segundos".into());
        }
        out.stale_after_secs = n;
    }
    if let Some(v) = obj.get("retention_hours") {
        let n = v
            .as_u64()
            .ok_or("settings.retention_hours deve ser um número inteiro.")?;
        if !(1..=8760).contains(&n) {
            return Err("settings.retention_hours: use um valor entre 1 e 8760 horas".into());
        }
        out.retention_hours = n;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Status derivado
// ---------------------------------------------------------------------------

pub fn node_status(node: &Node, now: i64, stale_after_secs: u64) -> &'static str {
    if node.kind == "master" {
        return "online";
    }
    if !node.enabled {
        return "disabled";
    }
    match node.agent.last_seen {
        None => "unknown",
        Some(seen) => {
            let age = (now - seen).max(0) as u64;
            if age <= stale_after_secs {
                "online"
            } else if age <= stale_after_secs.saturating_mul(3) {
                "degraded"
            } else {
                "offline"
            }
        }
    }
}

/// JSON público de um Node, com status e idade do último contato derivados.
pub fn node_json(node: &Node, now: i64, stale_after_secs: u64) -> Value {
    let mut value = serde_json::to_value(node).unwrap_or_else(|_| json!({}));
    if let Some(obj) = value.as_object_mut() {
        // O hash não é um segredo reversível, mas também não precisa sair do
        // Master. O token cru nunca é serializado pelo StoreFile.
        if let Some(agent) = obj.get_mut("agent").and_then(Value::as_object_mut) {
            agent.remove("token_hash");
        }
        obj.insert("connections".into(), node.connections.public_json());
        obj.insert(
            "connectors".into(),
            json!({
                "docker": node.connections.docker.enabled,
                "proxmox": node.connections.proxmox.enabled,
                "libvirt": node.connections.libvirt.enabled,
                "ipmi": node.connections.ipmi.enabled,
                "redfish": node.connections.redfish.enabled,
                "wol": node.connections.wol.enabled,
                "console": false,
            }),
        );
        obj.insert(
            "status".into(),
            json!(node_status(node, now, stale_after_secs)),
        );
        let age = node.agent.last_seen.map(|seen| (now - seen).max(0));
        obj.insert("last_seen_age_secs".into(), json!(age));
    }
    value
}

/// Node `local` sintético: o Master monitora a si mesmo sem Agent.
pub fn local_node(system_info: &Value, now: i64) -> Node {
    let hostname = system_info
        .get("hostname")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Master local");
    Node {
        id: LOCAL_NODE_ID.into(),
        kind: "master".into(),
        name: hostname.to_string(),
        address: None,
        platform: "linux".into(),
        enabled: true,
        capabilities: vec![
            "monitor".into(),
            "hardware".into(),
            "storage".into(),
            "network".into(),
        ],
        agent: AgentInfo {
            version: Some(env!("CARGO_PKG_VERSION").into()),
            last_seen: Some(now),
            token_hash: None,
        },
        connections: NodeConnections::default(),
        provisioning: None,
        created_at: 0,
        updated_at: now,
    }
}

// ---------------------------------------------------------------------------
// Validação de conexões (Fases 3+)
// ---------------------------------------------------------------------------

pub fn clean_socket(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(default_docker_socket());
    }
    if s.chars().count() > 512 || s.chars().any(char::is_control) {
        return Err("connections.docker.socket inválido (máximo 512 caracteres).".into());
    }
    if !s.starts_with('/') {
        return Err("connections.docker.socket deve ser um caminho absoluto.".into());
    }
    if s.split('/').any(|part| part == "..") {
        return Err("connections.docker.socket não pode conter '..'.".into());
    }
    Ok(s.to_string())
}

/// URL de API: somente HTTPS, sem credenciais, query, fragmento ou path extra.
pub fn clean_api_url(raw: &str, field: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(format!("{field}: informe a URL HTTPS do serviço."));
    }
    if s.chars().count() > 2048 || s.chars().any(char::is_control) {
        return Err(format!("{field}: URL inválida ou muito longa."));
    }
    let url = reqwest::Url::parse(s).map_err(|_| format!("{field}: URL inválida."))?;
    if url.scheme() != "https" {
        return Err(format!("{field}: use https:// (TLS obrigatório)."));
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return Err(format!(
            "{field}: não inclua usuário, senha, path, query ou fragmento."
        ));
    }
    if url.host_str().is_none() {
        return Err(format!("{field}: URL sem hostname."));
    }
    Ok(s.trim_end_matches('/').to_string())
}

pub fn clean_host(raw: &str, field: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(format!("{field}: informe o host."));
    }
    if s.chars().count() > 255
        || s.chars().any(|c| c.is_whitespace() || c.is_control())
        || s.contains("://")
        || s.contains('/')
    {
        return Err(format!("{field}: use somente hostname ou IP."));
    }
    Ok(s.to_string())
}

pub fn clean_secret(raw: &str, field: &str) -> Result<String, String> {
    if raw.chars().count() > 2048 || raw.chars().any(char::is_control) {
        return Err(format!("{field}: segredo inválido (máximo 2048 caracteres)."));
    }
    if raw.is_empty() {
        return Err(format!("{field}: segredo não pode ser vazio."));
    }
    Ok(raw.to_string())
}

pub fn clean_libvirt_uri(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    let allowed = ["qemu:///system", "qemu:///session", "lxc:///", "xen:///"];
    if s.is_empty() {
        return Ok(default_libvirt_uri());
    }
    if !allowed.contains(&s) {
        return Err(
            "connections.libvirt.uri: use qemu:///system, qemu:///session, lxc:/// ou xen:///."
                .into(),
        );
    }
    Ok(s.to_string())
}

pub fn clean_mac(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    let compact: String = s.chars().filter(|c| *c != ':' && *c != '-').collect();
    if compact.len() != 12 || !compact.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("connections.wol.mac: use o formato AA:BB:CC:DD:EE:FF.".into());
    }
    let pairs: Vec<String> = (0..12)
        .step_by(2)
        .map(|i| compact[i..i + 2].to_ascii_uppercase())
        .collect();
    Ok(pairs.join(":"))
}

pub fn clean_broadcast(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok("255.255.255.255".into());
    }
    match s.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => Ok(ip.to_string()),
        _ => Err("connections.wol.broadcast: informe um IPv4 válido.".into()),
    }
}
