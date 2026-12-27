//! Atualização automática da plataforma a partir do GitHub.
//!
//! Recurso NOVO do backend Rust (não existe no Python — não participa da
//! paridade). A plataforma consulta o repositório e se atualiza sozinha:
//!
//! 1. **Release pronta** (preferido): se houver uma release publicada com o
//!    asset `cobaltdeck-<tag>-linux-<arch>.tar.gz` (contendo o binário
//!    `cobaltdeck` e, opcionalmente, `static/`), baixa, verifica o sha256 do
//!    sidecar `<asset>.sha256` quando existir e troca o binário atomicamente.
//! 2. **Código-fonte** (fallback, sem releases): baixa o tarball da branch
//!    configurada, compila com `cargo build --release` e troca o binário.
//!
//! Depois da troca, reinicia: `systemctl restart <unidade>` quando rodando sob
//! systemd, ou processo novo em background (com `PANEL_BIND_RETRY`) e saída
//! graceful do processo antigo.
//!
//! A origem (repositório/branch) e a periodicidade são editáveis em
//! `GET/POST /api/update/config` e persistidas em `DATA_DIR/update.json`; o
//! loop automático consulta o GitHub e, se configurado, instala sozinho.
//!
//! Variáveis (padrões iniciais): PANEL_UPDATE_REPO, PANEL_UPDATE_BRANCH,
//! PANEL_UPDATE_INTERVAL, PANEL_UPDATE_AUTO_APPLY, PANEL_BUILD_VERSION,
//! PANEL_GITHUB_TOKEN, PANEL_CARGO, PANEL_SYSTEMD_UNIT, PANEL_NO_RESTART
//! (testes), PANEL_BIND_RETRY.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::routes::{api_error, ok_json, require_user, SharedState};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;

const DEFAULT_REPO: &str = "SavioDesenvolver/CobaltDeck";
const DEFAULT_GITHUB_API: &str = "https://api.github.com";
const DEFAULT_GITHUB_CODELOAD: &str = "https://codeload.github.com";
const USER_AGENT: &str = "cobaltdeck-updater";
/// Intervalo padrão da verificação automática: 6 horas.
pub const DEFAULT_AUTO_CHECK_SECS: u64 = 6 * 60 * 60;
/// Menor intervalo aceito (5 min) para não martelar a API do GitHub.
pub const MIN_AUTO_CHECK_SECS: u64 = 300;
/// Maior intervalo aceito (7 dias).
pub const MAX_AUTO_CHECK_SECS: u64 = 7 * 24 * 60 * 60;

/// Versão embutida no binário. Releases publicadas pelo workflow definem
/// PANEL_BUILD_VERSION com a tag (ex.: `v2.1.0`); no build local cai para a
/// versão do Cargo.toml. Sem isso, um binário de release continuaria se
/// oferecendo como "atualização" para sempre.
pub fn current_version() -> String {
    option_env!("PANEL_BUILD_VERSION")
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"))
        .to_string()
}

pub fn current_sha() -> String {
    option_env!("PANEL_GIT_SHA").unwrap_or("desconhecido").to_string()
}

pub fn current_branch() -> String {
    option_env!("PANEL_GIT_BRANCH").unwrap_or("desconhecido").to_string()
}

// ---------------------------------------------------------------------------
// Comparação de versões (semver simplificado; aceita prefixo "v")
// ---------------------------------------------------------------------------

fn parse_version(input: &str) -> (Vec<u64>, Option<String>) {
    let raw = input.trim().trim_start_matches(['v', 'V']);
    let (core, pre) = match raw.split_once('-') {
        Some((c, p)) => (c, Some(p.to_string())),
        None => (raw, None),
    };
    let nums = core
        .split('.')
        .map(|p| p.parse::<u64>().unwrap_or(0))
        .collect::<Vec<_>>();
    (nums, pre)
}

/// Ordem de precedência semver 2.0.0 (suficiente para tags do repositório).
pub fn version_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (na, pa) = parse_version(a);
    let (nb, pb) = parse_version(b);
    let len = na.len().max(nb.len());
    for i in 0..len {
        let va = na.get(i).copied().unwrap_or(0);
        let vb = nb.get(i).copied().unwrap_or(0);
        match va.cmp(&vb) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    // Sem pré-release > com pré-release (2.0.0 > 2.0.0-rc1).
    match (pa, pb) {
        (None, None) => Ordering::Equal,
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (Some(x), Some(y)) => cmp_prerelease(&x, &y),
    }
}

fn cmp_prerelease(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let sa = a.split('.').collect::<Vec<_>>();
    let sb = b.split('.').collect::<Vec<_>>();
    for i in 0..sa.len().max(sb.len()) {
        match (sa.get(i), sb.get(i)) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let (na, ny) = (x.parse::<u64>(), y.parse::<u64>());
                let ord = match (na, ny) {
                    (Ok(va), Ok(vb)) => va.cmp(&vb),
                    (Ok(_), Err(_)) => Ordering::Less, // numérico < alfanumérico
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => x.cmp(y),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
    Ordering::Equal
}

/// Escolhe o asset de binário da release para esta plataforma.
pub fn pick_asset<'a>(assets: &'a [Value]) -> Option<&'a Value> {
    let arch = std::env::consts::ARCH; // x86_64 / aarch64
    assets.iter().find(|a| {
        let name = a["name"].as_str().unwrap_or("").to_lowercase();
        name.ends_with(".tar.gz") && name.contains("linux") && name.contains(arch)
    })
}

// ---------------------------------------------------------------------------
// Estado
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum JobStatus {
    Running,
    Done,
    Failed,
}

impl JobStatus {
    fn as_str(&self) -> &'static str {
        match self {
            JobStatus::Running => "running",
            JobStatus::Done => "done",
            JobStatus::Failed => "failed",
        }
    }
}

struct Job {
    status: JobStatus,
    started_at: i64,
    finished_at: Option<i64>,
    target: String,
    steps: Vec<String>,
    downloaded: u64,
    total: Option<u64>,
    error: Option<String>,
}

struct LastCheck {
    at: i64,
    latest: Option<Value>,
    update_available: bool,
    error: Option<String>,
}

/// Configuração editável pelo painel e persistida em `update.json`.
#[derive(Clone)]
struct UpdateConfig {
    repo: String,
    /// Vazio = automática (branch do build → default do GitHub → `main`).
    branch: String,
    /// 0 = verificação automática desligada.
    auto_check_secs: u64,
    auto_apply: bool,
}

fn default_config() -> UpdateConfig {
    let repo = std::env::var("PANEL_UPDATE_REPO")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_REPO.into());
    let branch = std::env::var("PANEL_UPDATE_BRANCH")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_default();
    let auto_check_secs = std::env::var("PANEL_UPDATE_INTERVAL")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_AUTO_CHECK_SECS);
    // Instalação nova já sai aplicando atualizações sozinha; quem preferir
    // aprovar manualmente desliga o toggle no painel ou usa
    // PANEL_UPDATE_AUTO_APPLY=0.
    let auto_apply = std::env::var("PANEL_UPDATE_AUTO_APPLY")
        .ok()
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(true);
    UpdateConfig {
        repo: normalize_repo(&repo).unwrap_or_else(|_| DEFAULT_REPO.into()),
        branch: normalize_branch(&branch).unwrap_or_default(),
        auto_check_secs: normalize_interval(auto_check_secs).unwrap_or(DEFAULT_AUTO_CHECK_SECS),
        auto_apply,
    }
}

/// Aceita `dono/repo`, `github.com/dono/repo` e a URL completa do GitHub.
fn normalize_repo(raw: &str) -> Result<String, String> {
    let mut s = raw.trim().trim_end_matches('/').to_string();
    for prefix in ["https://github.com/", "http://github.com/", "github.com/"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.to_string();
            break;
        }
    }
    if let Some(rest) = s.strip_suffix(".git") {
        s = rest.to_string();
    }
    let parts = s.split('/').collect::<Vec<_>>();
    let valido = parts.len() == 2
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        });
    if !valido {
        return Err("Repositório inválido: use o formato dono/repositório (ex.: SavioDesenvolver/CobaltDeck).".into());
    }
    Ok(s)
}

fn normalize_branch(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(String::new());
    }
    let invalido = s.len() > 200
        || s.chars().any(|c| c.is_whitespace() || matches!(c, '\\' | '?' | '#' | '~' | '^' | ':'))
        || s.contains("..")
        || s.starts_with('/')
        || s.ends_with('/')
        || s.ends_with(".lock");
    if invalido {
        return Err("Branch inválida: use apenas letras, números, '.', '_', '-' e '/'.".into());
    }
    Ok(s.to_string())
}

fn normalize_interval(raw: u64) -> Result<u64, String> {
    if raw == 0 {
        return Ok(0);
    }
    if !(MIN_AUTO_CHECK_SECS..=MAX_AUTO_CHECK_SECS).contains(&raw) {
        return Err(format!(
            "Intervalo inválido: use 0 (desligado) ou de {} a {} horas.",
            MIN_AUTO_CHECK_SECS / 3600,
            MAX_AUTO_CHECK_SECS / 3600
        ));
    }
    Ok(raw)
}

pub struct UpdateManager {
    data_dir: PathBuf,
    api_base: String,
    codeload_base: String,
    inner: Mutex<Inner>,
    restart_flag: AtomicBool,
    /// Impede duas verificações simultâneas (manual + automática).
    checking: AtomicBool,
    /// Alvo que a instalação automática já tentou; evita repetir um job que
    /// falhou em loop até aparecer uma versão nova.
    auto_attempted: Mutex<Option<String>>,
    /// Caminho do binário NOVO para o reinício. Precisa ser capturado ANTES da
    /// troca: depois do rename, `current_exe()` do processo antigo resolve para
    /// o `.bak` (o kernel mostra o caminho atual do inode em execução).
    restart_exe: Mutex<Option<PathBuf>>,
}

struct Inner {
    config: UpdateConfig,
    last_check: Option<LastCheck>,
    job: Option<Job>,
}

fn source_commit(value: &Value) -> Result<&str, String> {
    value["sha"].as_str()
        .filter(|sha| sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| "SHA do commit ausente ou inválido. Verifique as atualizações novamente.".into())
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl UpdateManager {
    pub fn new(data_dir: &Path) -> Self {
        let mgr = Self {
            data_dir: data_dir.to_path_buf(),
            api_base: std::env::var("PANEL_UPDATE_API_BASE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_GITHUB_API.into()),
            codeload_base: std::env::var("PANEL_UPDATE_CODELOAD_BASE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_GITHUB_CODELOAD.into()),
            inner: Mutex::new(Inner {
                config: default_config(),
                last_check: None,
                job: None,
            }),
            restart_flag: AtomicBool::new(false),
            checking: AtomicBool::new(false),
            auto_attempted: Mutex::new(None),
            restart_exe: Mutex::new(None),
        };
        mgr.load_persisted();
        mgr
    }

    fn load_persisted(&self) {
        let path = self.data_dir.join("update.json");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return;
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        // Configuração salva pelo painel: sobrepõe os padrões/variáveis de
        // ambiente campo a campo. Valores inválidos no arquivo são ignorados.
        let config = {
            let mut cfg = default_config();
            if let Some(saved) = v.get("config") {
                if let Some(repo) = saved["repo"].as_str() {
                    if let Ok(repo) = normalize_repo(repo) {
                        cfg.repo = repo;
                    }
                }
                if let Some(branch) = saved["branch"].as_str() {
                    if let Ok(branch) = normalize_branch(branch) {
                        cfg.branch = branch;
                    }
                }
                if let Some(secs) = saved["auto_check_secs"].as_u64() {
                    if let Ok(secs) = normalize_interval(secs) {
                        cfg.auto_check_secs = secs;
                    }
                }
                if let Some(auto) = saved["auto_apply"].as_bool() {
                    cfg.auto_apply = auto;
                }
            }
            cfg
        };
        let last_check = v.get("last_check").and_then(|c| {
            let mut lc = LastCheck {
                at: c["at"].as_i64()?,
                latest: Some(c["latest"].clone()),
                update_available: c["update_available"].as_bool()?,
                error: c["error"].as_str().map(str::to_string),
            };
            // Persistido antes do reinício que instalou a versão nova: corrige
            // para não oferecer "Atualizar agora" da mesma versão de novo.
            if lc.update_available {
                let latest = lc.latest.as_ref();
                let em_dia = match latest.and_then(|l| l["kind"].as_str()) {
                    Some("release") => {
                        let tag = latest.and_then(|l| l["version"].as_str()).unwrap_or("");
                        version_cmp(&current_version(), tag) == std::cmp::Ordering::Equal
                    }
                    Some("source") => {
                        current_sha() != "desconhecido"
                            && latest.and_then(|l| l["sha"].as_str()) == Some(current_sha().as_str())
                    }
                    _ => false,
                };
                if em_dia {
                    lc.update_available = false;
                }
            }
            Some(lc)
        });
        // Um job que persistiu "running" foi interrompido no meio (derrubada do
        // servidor antes de concluir). "done"/"failed" mantêm o próprio estado.
        let job = v.get("job").and_then(|j| {
            let status = j["status"].as_str()?;
            let (status, error) = match status {
                "running" => (
                    JobStatus::Failed,
                    Some("Atualização interrompida pelo reinício do servidor.".to_string()),
                ),
                "done" => (JobStatus::Done, None),
                _ => (
                    JobStatus::Failed,
                    Some(
                        j["error"].as_str().unwrap_or("Atualização interrompida.").to_string(),
                    ),
                ),
            };
            Some(Job {
                status,
                started_at: j["started_at"].as_i64().unwrap_or(0),
                finished_at: j["finished_at"].as_i64().or(Some(now_secs())),
                target: j["target"].as_str().unwrap_or("").to_string(),
                steps: j["steps"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
                    .unwrap_or_default(),
                downloaded: 0,
                total: None,
                error,
            })
        });
        let mut inner = self.inner.lock().unwrap();
        inner.config = config;
        inner.last_check = last_check;
        inner.job = job;
    }

    fn persist(&self, inner: &Inner) {
        let value = json!({
            "config": {
                "repo": inner.config.repo,
                "branch": inner.config.branch,
                "auto_check_secs": inner.config.auto_check_secs,
                "auto_apply": inner.config.auto_apply,
            },
            "last_check": inner.last_check.as_ref().map(|c| json!({
                "at": c.at,
                "latest": c.latest,
                "update_available": c.update_available,
                "error": c.error,
            })),
            "job": inner.job.as_ref().map(|j| json!({
                "status": j.status.as_str(),
                "started_at": j.started_at,
                "finished_at": j.finished_at,
                "target": j.target,
                "steps": j.steps,
                "error": j.error,
            })),
        });
        let tmp = self.data_dir.join(".update.tmp");
        if std::fs::write(&tmp, value.to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, self.data_dir.join("update.json"));
        }
    }

    /// Resumo do estado para `GET /api/update/status`.
    pub fn status(&self) -> Value {
        let inner = self.inner.lock().unwrap();
        self.snapshot(&inner)
    }

    fn snapshot(&self, inner: &Inner) -> Value {
        let cfg = &inner.config;
        let resolvida = inner
            .last_check
            .as_ref()
            .and_then(|c| c.latest.as_ref())
            .and_then(|l| l["branch"].as_str());
        json!({
            "current": {
                "version": current_version(),
                "sha": current_sha(),
                "branch": current_branch(),
            },
            "source": {
                "repo": cfg.repo,
                "branch": cfg.branch,
                "auto": cfg.branch.is_empty(),
                "resolved_branch": resolvida,
            },
            "config": {
                "repo": cfg.repo,
                "branch": cfg.branch,
                "auto_check_secs": cfg.auto_check_secs,
                "auto_apply": cfg.auto_apply,
                "next_check": self.next_check_at(inner),
                "min_check_secs": MIN_AUTO_CHECK_SECS,
                "max_check_secs": MAX_AUTO_CHECK_SECS,
            },
            "last_check": inner.last_check.as_ref().map(last_check_json),
            "job": inner.job.as_ref().map(job_json),
        })
    }

    fn next_check_at(&self, inner: &Inner) -> Value {
        let secs = inner.config.auto_check_secs;
        if secs == 0 {
            return Value::Null;
        }
        let ultima = inner.last_check.as_ref().map(|c| c.at).unwrap_or(0);
        if ultima == 0 {
            // Nunca verificou: a próxima consulta é iminente.
            return json!(now_secs());
        }
        json!(ultima.saturating_add(secs as i64))
    }

    /// `GET /api/update/config`.
    pub fn config_json(&self) -> Value {
        let inner = self.inner.lock().unwrap();
        json!({
            "config": {
                "repo": inner.config.repo,
                "branch": inner.config.branch,
                "auto_check_secs": inner.config.auto_check_secs,
                "auto_apply": inner.config.auto_apply,
                "next_check": self.next_check_at(&inner),
                "min_check_secs": MIN_AUTO_CHECK_SECS,
                "max_check_secs": MAX_AUTO_CHECK_SECS,
            },
        })
    }

    /// `POST /api/update/config`: valida e persiste a configuração.
    pub fn set_config(&self, body: &Value) -> Result<Value, String> {
        let mut inner = self.inner.lock().unwrap();
        let mut cfg = inner.config.clone();
        if let Some(repo) = body.get("repo").and_then(Value::as_str) {
            cfg.repo = normalize_repo(repo)?;
        }
        if let Some(branch) = body.get("branch").and_then(Value::as_str) {
            cfg.branch = normalize_branch(branch)?;
        }
        if let Some(secs) = body.get("auto_check_secs") {
            let secs = secs
                .as_u64()
                .ok_or("Intervalo inválido: informe um número de segundos.".to_string())?;
            cfg.auto_check_secs = normalize_interval(secs)?;
        }
        if let Some(auto) = body.get("auto_apply") {
            cfg.auto_apply = auto
                .as_bool()
                .ok_or("auto_apply deve ser verdadeiro ou falso.".to_string())?;
        }
        let mudou_repo = cfg.repo != inner.config.repo || cfg.branch != inner.config.branch;
        inner.config = cfg;
        // Trocar a origem invalida a última checagem (era de outro repositório).
        if mudou_repo {
            inner.last_check = None;
        }
        self.persist(&inner);
        drop(inner);
        *self.auto_attempted.lock().unwrap() = None;
        Ok(self.status())
    }

    /// Dispara o loop automático (verificação periódica e, se configurado,
    /// instalação). Roda até o processo ser encerrado por um reinício.
    pub async fn run_automation(self: Arc<Self>) {
        let mut avisou = false;
        loop {
            let (secs, auto_apply) = {
                let inner = self.inner.lock().unwrap();
                (inner.config.auto_check_secs, inner.config.auto_apply)
            };
            if secs == 0 {
                if !avisou {
                    eprintln!("atualização automática: desligada (configure em Configurações → Atualizações)");
                    avisou = true;
                }
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
            let agora = now_secs();
            let ultima = self
                .inner
                .lock()
                .unwrap()
                .last_check
                .as_ref()
                .map(|c| c.at)
                .unwrap_or(0);
            if ultima == 0 {
                // Primeira execução: espera 1 min para o servidor assentar.
                let marcador = self.data_dir.join(".update-primeiro-check");
                if !marcador.exists() {
                    let _ = std::fs::write(&marcador, b"ok");
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    continue;
                }
            }
            let vencimento = ultima.saturating_add(secs as i64);
            if agora < vencimento {
                let espera = (vencimento - agora).clamp(1, 60) as u64;
                tokio::time::sleep(Duration::from_secs(espera)).await;
                continue;
            }
            match self.check().await {
                Ok(_) => {
                    if auto_apply {
                        self.maybe_auto_apply();
                    }
                }
                Err(msg) => {
                    if !msg.contains("em andamento") {
                        eprintln!("atualização automática: {msg}");
                        self.record_check_error(&msg);
                    }
                }
            }
            // Evita um loop apertado se a checagem falhou antes de gravar o at.
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    }

    fn maybe_auto_apply(self: &Arc<Self>) {
        let target = {
            let inner = self.inner.lock().unwrap();
            let Some(check) = inner.last_check.as_ref() else { return };
            if !check.update_available {
                return;
            }
            if inner
                .job
                .as_ref()
                .map(|j| j.status == JobStatus::Running)
                .unwrap_or(false)
            {
                return;
            }
            check
                .latest
                .as_ref()
                .and_then(|l| l["version"].as_str())
                .unwrap_or("")
                .to_string()
        };
        if target.is_empty() {
            return;
        }
        {
            let mut tentado = self.auto_attempted.lock().unwrap();
            if tentado.as_deref() == Some(target.as_str()) {
                return;
            }
            *tentado = Some(target.clone());
        }
        eprintln!("atualização automática: instalando {target}…");
        if let Err((_, msg)) = self.start_apply(false) {
            eprintln!("atualização automática: não foi possível iniciar ({msg})");
        }
    }

    fn record_check_error(&self, msg: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.last_check = Some(LastCheck {
            at: now_secs(),
            latest: None,
            update_available: false,
            error: Some(msg.to_string()),
        });
        self.persist(&inner);
    }

    fn http_client(&self, with_timeout: bool) -> reqwest::Client {
        let mut builder = reqwest::Client::builder()
            // O Agent habilita native-tls no crate; o updater preserva rustls.
            .use_rustls_tls()
            .connect_timeout(Duration::from_secs(15))
            .user_agent(USER_AGENT);
        if with_timeout {
            builder = builder.timeout(Duration::from_secs(30));
        }
        builder.build().unwrap_or_default()
    }

    fn github_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let req = req.header("Accept", "application/vnd.github+json");
        match std::env::var("PANEL_GITHUB_TOKEN").ok().filter(|t| !t.trim().is_empty()) {
            Some(token) => req.header("Authorization", format!("Bearer {token}")),
            None => req,
        }
    }

    /// Consulta o GitHub (release pronta ou último commit da branch).
    /// Uma verificação por vez: o loop automático e o botão do painel usam
    /// este mesmo guarda.
    pub async fn check(&self) -> Result<Value, String> {
        if self.checking.swap(true, Ordering::SeqCst) {
            return Err("Já existe uma verificação em andamento.".into());
        }
        let resultado = self.check_inner().await;
        self.checking.store(false, Ordering::SeqCst);
        resultado
    }

    async fn check_inner(&self) -> Result<Value, String> {
        let (repo, _) = self.source();
        let client = self.http_client(true);
        let url = format!("{}/repos/{}/releases/latest", self.api_base, repo);
        let req = self.github_headers(client.get(&url));
        match req.send().await {
            Ok(resp) if resp.status().as_u16() == 200 => {
                let release: Value = resp.json().await.map_err(|e| format!("Resposta inválida do GitHub: {e}"))?;
                self.finish_check_release(&repo, release).await
            }
            Ok(resp) if resp.status().as_u16() == 404 => self.check_source(&client, &repo).await,
            Ok(resp) if resp.status().as_u16() == 403 => Err(String::from(
                "Limite de consultas da API do GitHub atingido. Tente de novo mais tarde ou configure PANEL_GITHUB_TOKEN.",
            )),
            Ok(resp) => {
                let status = resp.status().as_u16();
                let corpo = resp.text().await.unwrap_or_default();
                let corpo: String = corpo.chars().take(200).collect();
                Err(format!("GitHub respondeu {status} em {url}: {corpo}"))
            }
            Err(e) => Err(format!("Falha ao acessar o GitHub: {e}")),
        }
    }

    fn source(&self) -> (String, String) {
        let inner = self.inner.lock().unwrap();
        (inner.config.repo.clone(), inner.config.branch.clone())
    }

    async fn finish_check_release(&self, repo: &str, release: Value) -> Result<Value, String> {
        let tag = release["tag_name"].as_str().unwrap_or("").trim().to_string();
        if tag.is_empty() {
            return Err("Release sem tag.".into());
        }
        let assets = release["assets"].as_array().cloned().unwrap_or_default();
        let asset = pick_asset(&assets);
        let notes = release["body"].as_str().map(str::to_string).filter(|s| !s.trim().is_empty());
        let latest = json!({
            "kind": "release",
            "version": tag,
            "asset": asset.and_then(|a| a["name"].as_str()),
            "size": asset.and_then(|a| a["size"].as_u64()),
            "published_at": release["published_at"].as_str(),
            "notes": notes,
            "repo": repo,
        });
        let current = current_version();
        let update_available = version_cmp(&tag, &current) == std::cmp::Ordering::Greater;
        let mut inner = self.inner.lock().unwrap();
        inner.last_check = Some(LastCheck { at: now_secs(), latest: Some(latest), update_available, error: None });
        self.persist(&inner);
        Ok(self.snapshot(&inner))
    }

    /// Último commit da branch. Em modo automático (branch vazia) tenta a
    /// branch do build e, se ela não existir no remoto, cai para o
    /// `default_branch` do repositório e por fim para `main`.
    async fn check_source(&self, client: &reqwest::Client, repo: &str) -> Result<Value, String> {
        let (_, configurada) = self.source();
        let mut branch = if !configurada.is_empty() {
            configurada.clone()
        } else {
            let built = current_branch();
            if built != "desconhecido" { built } else { "main".to_string() }
        };
        let commit = match self.fetch_commit(client, repo, &branch).await {
            Ok(commit) => commit,
            Err((nao_encontrada, msg)) if nao_encontrada && configurada.is_empty() => {
                let alternativa = match self.default_branch(client, repo).await {
                    Some(def) if def != branch => def,
                    _ if branch != "main" => "main".to_string(),
                    _ => {
                        return Err(format!(
                            "{msg} Configure uma branch em Configurações → Atualizações ou publique uma release."
                        ));
                    }
                };
                branch = alternativa;
                self.fetch_commit(client, repo, &branch).await.map_err(|(_, m)| m)?
            }
            Err((_, msg)) => {
                return Err(format!(
                    "{msg} Configure a branch em Configurações → Atualizações ou publique uma release."
                ));
            }
        };
        let sha = source_commit(&commit)?;
        let built = current_sha();
        // Sem SHA embutido (build de tarball) não dá para comparar: evita
        // falsas atualizações e pede para publicar uma release.
        let update_available = built != "desconhecido" && built != sha;
        let message = commit["commit"]["message"].as_str().unwrap_or("").lines().next().unwrap_or("");
        let latest = json!({
            "kind": "source",
            "version": &sha[..7.min(sha.len())],
            "sha": sha,
            "branch": branch,
            "published_at": commit["commit"]["committer"]["date"].as_str(),
            "notes": if message.is_empty() { None } else { Some(message) },
            "repo": repo,
        });
        let mut inner = self.inner.lock().unwrap();
        inner.last_check = Some(LastCheck { at: now_secs(), latest: Some(latest), update_available, error: None });
        self.persist(&inner);
        Ok(self.snapshot(&inner))
    }

    /// Busca um commit. `Err((true, _))` = branch/repo não encontrado.
    async fn fetch_commit(
        &self,
        client: &reqwest::Client,
        repo: &str,
        branch: &str,
    ) -> Result<Value, (bool, String)> {
        let url = format!("{}/repos/{}/commits/{}", self.api_base, repo, branch);
        let req = self.github_headers(client.get(&url));
        let resp = req
            .send()
            .await
            .map_err(|e| (false, format!("Falha ao acessar o GitHub: {e}")))?;
        match resp.status().as_u16() {
            200 => resp
                .json::<Value>()
                .await
                .map_err(|e| (false, format!("Resposta inválida do GitHub: {e}"))),
            // 422 = "No commit found for SHA: <branch>" (branch local nunca
            // publicada); 404 = rota/repositório/branch inexistente.
            404 | 422 => Err((
                true,
                format!("Branch '{branch}' não encontrada em {repo}."),
            )),
            403 => Err((
                false,
                String::from(
                    "Limite de consultas da API do GitHub atingido. Tente de novo mais tarde ou configure PANEL_GITHUB_TOKEN.",
                ),
            )),
            code => {
                let corpo = resp.text().await.unwrap_or_default();
                let corpo: String = corpo.chars().take(160).collect();
                Err((
                    false,
                    format!("GitHub respondeu {code} ao consultar a branch '{branch}': {corpo}"),
                ))
            }
        }
    }

    async fn default_branch(&self, client: &reqwest::Client, repo: &str) -> Option<String> {
        let url = format!("{}/repos/{}", self.api_base, repo);
        let resp = self.github_headers(client.get(&url)).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let v: Value = resp.json().await.ok()?;
        v["default_branch"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// Inicia o job de atualização (um por vez). Retorna o snapshot do job.
    pub fn start_apply(self: &std::sync::Arc<Self>, force: bool) -> Result<Value, (StatusCode, String)> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(job) = &inner.job {
            if job.status == JobStatus::Running {
                return Err((StatusCode::CONFLICT, "Já existe uma atualização em andamento.".into()));
            }
        }
        // Permite aplicar quando há atualização disponível OU quando é
        // reinstalação forçada; sem checagem prévia, exige check antes.
        let update_available = inner.last_check.as_ref().map(|c| c.update_available).unwrap_or(false);
        if !update_available && !force {
            if inner.last_check.is_none() {
                return Err((StatusCode::CONFLICT, "Verifique as atualizações antes de aplicar.".into()));
            }
            return Err((StatusCode::CONFLICT, "Você já está na versão mais recente. Use \"force\" para reinstalar.".into()));
        }
        let latest = inner.last_check.as_ref().and_then(|check| check.latest.clone())
            .ok_or((StatusCode::CONFLICT, "Verifique as atualizações antes de aplicar.".into()))?;
        let target = latest["version"].as_str().unwrap_or_default().to_string();
        let job = Job {
            status: JobStatus::Running,
            started_at: now_secs(),
            finished_at: None,
            target: target.clone(),
            steps: vec![format!("Atualizando para {target}.")],
            downloaded: 0,
            total: None,
            error: None,
        };
        inner.job = Some(job);
        self.persist(&inner);
        let snapshot = inner.job.as_ref().map(job_json).unwrap();
        drop(inner);
        let mgr = self.clone();
        tokio::spawn(async move {
            mgr.apply_job(latest).await;
        });
        Ok(snapshot)
    }

    async fn apply_job(self: std::sync::Arc<Self>, latest: Value) {
        let result = self.run_apply(&latest).await;
        let restart = result.is_ok();
        {
            let mut inner = self.inner.lock().unwrap();
            let Some(job) = inner.job.as_mut() else { return };
            job.finished_at = Some(now_secs());
            match result {
                Ok(()) => {
                    job.status = JobStatus::Done;
                }
                Err(msg) => {
                    job.status = JobStatus::Failed;
                    job.error = Some(msg);
                }
            }
            self.persist(&inner);
        }
        if restart {
            // Fecha o servidor graceful (flush de energia incluso) e reinicia.
            self.restart_flag.store(true, Ordering::SeqCst);
        }
    }

    async fn run_apply(&self, latest: &Value) -> Result<(), String> {
        let stage = tempfile::Builder::new().prefix(".update-stage-").tempdir_in(&self.data_dir)
            .map_err(|e| format!("Não foi possível criar o diretório temporário: {e}"))?;
        match latest["kind"].as_str() {
            Some("release") => self.apply_release(latest, stage.path()).await,
            Some("source") => self.apply_source(latest, stage.path()).await,
            other => Err(format!("Tipo de atualização desconhecido: {other:?}")),
        }
    }

    fn step(&self, msg: &str) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(job) = inner.job.as_mut() {
            job.steps.push(msg.to_string());
            self.persist(&inner);
        }
    }

    async fn apply_release(&self, latest: &Value, stage: &Path) -> Result<(), String> {
        let client = self.http_client(false);
        let asset_name = latest["asset"].as_str().unwrap_or("").to_string();
        if asset_name.is_empty() {
            return Err(String::from(
                "A release publicada não tem um binário para esta plataforma (procure um asset cobaltdeck-*-linux-<arch>.tar.gz).",
            ));
        }
        // Usa o repositório de onde a checagem veio (pode ter mudado desde então).
        let (repo, _) = self.source();
        let repo = latest["repo"].as_str().unwrap_or(&repo);
        let url = format!("{}/repos/{}/releases/tags/{}", self.api_base, repo, latest["version"].as_str().unwrap_or(""));
        let req = self.github_headers(client.get(&url));
        let resp = req.send().await.map_err(|e| format!("Falha ao acessar o GitHub: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("GitHub respondeu {} ao buscar a release.", resp.status().as_u16()));
        }
        let release: Value = resp.json().await.map_err(|e| format!("Resposta inválida do GitHub: {e}"))?;
        let assets = release["assets"].as_array().cloned().unwrap_or_default();
        let asset = pick_asset(&assets).ok_or("Asset não encontrado na release.")?;
        let download_url = asset["browser_download_url"].as_str().ok_or("Asset sem URL de download.")?;
        let total = asset["size"].as_u64();
        let asset_name = asset["name"].as_str().unwrap_or("cobaltdeck.tar.gz").to_string();

        let tar_path = stage.join(&asset_name);
        self.step(&format!("Baixando {asset_name}…"));
        self.download(download_url, &tar_path, total).await?;

        // Verificação opcional de integridade (sidecar <asset>.sha256).
        if let Some(side) = assets.iter().find(|a| a["name"].as_str() == Some(&format!("{asset_name}.sha256"))) {
            if let Some(side_url) = side["browser_download_url"].as_str() {
                let side_path = stage.join(format!("{asset_name}.sha256"));
                if self.download(side_url, &side_path, None).await.is_ok() {
                    if let Ok(expected) = std::fs::read_to_string(&side_path) {
                        let expected = expected.split_whitespace().next().unwrap_or("").to_lowercase();
                        let actual = sha256_file(&tar_path).map_err(|e| format!("Falha ao calcular o sha256: {e}"))?;
                        if !expected.is_empty() && actual != expected {
                            return Err(format!("Verificação sha256 falhou (esperado {expected}, obtido {actual})."));
                        }
                        self.step("Sha256 conferido.");
                    }
                }
            }
        }

        self.step("Extraindo…");
        let extract_dir = stage.join("extraido");
        extract_tar_gz(&tar_path, &extract_dir)?;
        let bin = find_binary(&extract_dir).ok_or("O pacote não contém o binário cobaltdeck.")?;
        let new_bin = stage.join("cobaltdeck.novo");
        std::fs::copy(&bin, &new_bin).map_err(|e| format!("Falha ao preparar o binário: {e}"))?;
        // O tarball de release tem um diretório raiz (`cobaltdeck-<tag>-.../`):
        // o `static/` fica ao lado do binário, não na raiz da extração.
        let static_src = release_static_dir(&bin);
        let agent_src = release_agent_binary(&bin).map(|agent| {
            let staged = stage.join("cobaltdeck-agent.novo");
            std::fs::copy(&agent, &staged)
                .map(|_| staged)
                .map_err(|e| format!("Falha ao preparar o binário do Agent: {e}"))
        }).transpose()?;
        self.swap(&new_bin, static_src.as_deref(), agent_src.as_deref())?;
        Ok(())
    }

    async fn apply_source(&self, latest: &Value, stage: &Path) -> Result<(), String> {
        let (repo_cfg, branch_cfg) = self.source();
        // A branch resolvida na checagem fica no `latest` (importante no modo
        // automático, quando a branch do build não existe no remoto).
        let branch = latest["branch"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&branch_cfg);
        let repo = latest["repo"].as_str().unwrap_or(&repo_cfg);
        let sha = source_commit(latest)?;
        let url = format!("{}/{repo}/tar.gz/{sha}", self.codeload_base);
        let tar_path = stage.join("fonte.tar.gz");
        self.step(&format!("Baixando o código-fonte da branch '{branch}'…"));
        self.download(&url, &tar_path, None).await?;

        self.step("Extraindo…");
        let extract_dir = stage.join("fonte");
        extract_tar_gz(&tar_path, &extract_dir)?;
        let root = find_single_root(&extract_dir).ok_or("Tarball vazio.")?;
        let proj = root.join("rust");
        if !proj.join("Cargo.toml").exists() {
            return Err(format!(
                "A branch '{branch}' do repositório não contém o backend Rust (rust/Cargo.toml ausente). \
                 Publique uma release com o binário pronto ou envie a branch de migração."
            ));
        }

        let cargo = find_cargo().ok_or(String::from(
            "O cargo não está instalado neste servidor — instale o Rust (rustup) ou publique uma release com o binário pronto.",
        ))?;
        self.step("Compilando com cargo (pode demorar alguns minutos)…");
        let mut cmd = tokio::process::Command::new(&cargo);
        cmd.arg("build")
            .arg("--release")
            .arg("--locked")
            .current_dir(&proj)
            .env_remove("CARGO_ENCODED_RUSTFLAGS");
        // O tarball não tem `.git`: sem embutir o SHA/branch da checagem, o
        // binário novo nasceria "desconhecido" e o modo fonte pararia de
        // detectar atualizações depois da primeira instalação.
        cmd.env("PANEL_GIT_SHA", sha);
        if let Some(branch) = latest["branch"].as_str().filter(|s| !s.is_empty()) {
            cmd.env("PANEL_GIT_BRANCH", branch);
        }
        let out = cmd
            .output()
            .await
            .map_err(|e| format!("Falha ao executar o cargo: {e}"))?;
        if !out.status.success() {
            let tail = String::from_utf8_lossy(&out.stderr);
            let tail: String = tail.lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
            return Err(format!("A compilação falhou:\n{tail}"));
        }
        let bin = proj.join("target/release/cobaltdeck");
        if !bin.exists() {
            return Err("A compilação terminou sem produzir o binário.".into());
        }
        let new_bin = stage.join("cobaltdeck.novo");
        std::fs::copy(&bin, &new_bin).map_err(|e| format!("Falha ao preparar o binário: {e}"))?;
        let static_src = root.join("static");
        let agent_bin = proj.join("target/release/cobaltdeck-agent");
        let agent_src = if agent_bin.is_file() {
            let staged = stage.join("cobaltdeck-agent.novo");
            std::fs::copy(&agent_bin, &staged)
                .map_err(|e| format!("Falha ao preparar o binário do Agent: {e}"))?;
            Some(staged)
        } else {
            None
        };
        self.swap(
            &new_bin,
            static_src.exists().then_some(static_src.as_path()),
            agent_src.as_deref(),
        )?;
        Ok(())
    }

    async fn download(&self, url: &str, dest: &Path, total: Option<u64>) -> Result<(), String> {
        // Teto total de 1 h: sem isso, um servidor que parasse de responder
        // deixaria o job pendurado para sempre (sem timeout de leitura).
        match tokio::time::timeout(
            Duration::from_secs(3600),
            self.download_inner(url, dest, total),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err("Download abortado: passou de 1 hora.".into()),
        }
    }

    async fn download_inner(&self, url: &str, dest: &Path, total: Option<u64>) -> Result<(), String> {
        let client = self.http_client(false);
        let mut resp = client.get(url).send().await.map_err(|e| format!("Falha no download: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("Download falhou: o servidor respondeu {}.", resp.status().as_u16()));
        }
        {
            let mut inner = self.inner.lock().unwrap();
            if let Some(job) = inner.job.as_mut() {
                job.downloaded = 0;
                job.total = total.or_else(|| resp.content_length());
            }
        }
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::File::create(dest).await.map_err(|e| format!("Falha ao criar o arquivo temporário: {e}"))?;
        while let Some(chunk) = resp.chunk().await.map_err(|e| format!("Download interrompido: {e}"))? {
            file.write_all(&chunk).await.map_err(|e| format!("Falha ao gravar o download: {e}"))?;
            let mut inner = self.inner.lock().unwrap();
            if let Some(job) = inner.job.as_mut() {
                job.downloaded += chunk.len() as u64;
            }
        }
        file.flush().await.map_err(|e| format!("Falha ao gravar o download: {e}"))?;
        Ok(())
    }

    /// Troca o binário em execução (backup `.bak`) e, se houver, o `static/`
    /// e o `cobaltdeck-agent` ao lado do executável (layout de produção). Em
    /// desenvolvimento (binário dentro de `target/`) o `static/` do código-fonte
    /// é preservado.
    fn swap(
        &self,
        new_bin: &Path,
        static_src: Option<&Path>,
        agent_src: Option<&Path>,
    ) -> Result<(), String> {
        let current = std::env::current_exe().map_err(|e| format!("Sem caminho do executável atual: {e}"))?;
        self.swap_at(&current, new_bin, static_src, agent_src)
    }

    fn swap_at(
        &self,
        current: &Path,
        new_bin: &Path,
        static_src: Option<&Path>,
        agent_src: Option<&Path>,
    ) -> Result<(), String> {
        let exe_dir = current.parent().ok_or("Executável sem diretório.")?;
        let dev_layout = exe_dir.components().any(|c| c.as_os_str() == "target");
        let stage = tempfile::Builder::new().prefix(".update-install-").tempdir_in(exe_dir)
            .map_err(|e| format!("Falha ao preparar a instalação: {e}"))?;
        let mut assets = vec![("cobaltdeck", new_bin, current.to_path_buf(), false)];
        if !dev_layout {
            if let Some(src) = static_src {
                assets.push(("static", src, exe_dir.join("static"), true));
            }
            if let Some(src) = agent_src {
                assets.push(("cobaltdeck-agent", src, exe_dir.join("cobaltdeck-agent"), false));
            }
        }

        // Prepara todos os arquivos no mesmo filesystem antes de tocar na versão ativa.
        for (name, src, _, directory) in &assets {
            let staged = stage.path().join(name);
            if *directory {
                copy_dir_recursive(src, &staged)?;
            } else {
                std::fs::copy(src, &staged).map_err(|e| format!("Falha ao preparar {name}: {e}"))?;
                set_executable(&staged)?;
            }
        }

        let mut changed = Vec::new();
        for (name, _, dest, _) in &assets {
            let previous = stage.path().join(format!("{name}.previous"));
            let staged = stage.path().join(name);
            let result = (|| -> std::io::Result<()> {
                let existed = match std::fs::rename(dest, &previous) {
                    Ok(()) => true,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound && *name != "cobaltdeck" => false,
                    Err(e) => return Err(e),
                };
                changed.push((dest, previous, staged, existed));
                std::fs::rename(&changed.last().unwrap().2, dest)
            })();
            if let Err(error) = result {
                let mut rollback_errors = Vec::new();
                for (dest, previous, staged, existed) in changed.into_iter().rev() {
                    if !staged.exists() {
                        if let Err(e) = std::fs::rename(dest, &staged) {
                            rollback_errors.push(format!("{}: {e}", dest.display()));
                            continue;
                        }
                    }
                    if existed {
                        if let Err(e) = std::fs::rename(previous, dest) {
                            rollback_errors.push(format!("{}: {e}", dest.display()));
                        }
                    }
                }
                if !rollback_errors.is_empty() {
                    let recovery = stage.keep();
                    return Err(format!("Falha ao instalar {name}: {error}. Restauração incompleta: {}. Arquivos em {}.",
                        rollback_errors.join(", "), recovery.display()));
                }
                return Err(format!("Falha ao instalar {name}: {error}. Versão anterior restaurada."));
            }
        }

        let mut backup_error = None;
        for ((name, _, _, directory), (_, previous, _, existed)) in assets.iter().zip(&changed) {
            if !existed {
                continue;
            }
            let backup = exe_dir.join(format!("{name}.bak"));
            let result = (|| -> std::io::Result<()> {
                if *directory && backup.exists() {
                    std::fs::rename(&backup, stage.path().join("static.previous-backup"))?;
                }
                std::fs::rename(previous, backup)
            })();
            if let Err(error) = result {
                backup_error = Some(format!("Falha ao publicar backup de {name}: {error}"));
            }
        }
        if let Some(error) = backup_error {
            self.step(&format!("{error}. Backup disponível em {}.", stage.keep().display()));
        } else {
            self.step("Atualização instalada. Versões anteriores disponíveis nos backups .bak.");
        }
        *self.restart_exe.lock().unwrap() = Some(current.to_path_buf());
        Ok(())
    }

    /// Caminho do executável que o reinício deve lançar (teste).
    pub fn restart_exe_path(&self) -> Option<PathBuf> {
        self.restart_exe.lock().unwrap().clone()
    }

    /// Aguarda o sinal de reinício para o shutdown graceful.
    ///
    /// Polling (200 ms) em vez de `Notify::notify_waiters`: com Notify há uma
    /// janela clássica de wakeup perdido (notify dispara entre a checagem da
    /// flag e o registro do waker), o que deixaria o shutdown pendurado
    /// para sempre. Para um evento raro como este, polling é à prova de corrida.
    pub async fn restart_notified(&self) {
        loop {
            if self.restart_flag.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    pub fn restart_requested(&self) -> bool {
        self.restart_flag.load(Ordering::SeqCst)
    }

    /// Chamado após o servidor encerrar: reinicia o processo (systemd ou
    /// processo novo) e sai.
    pub fn perform_restart(&self) {
        if std::env::var("PANEL_NO_RESTART").is_ok() {
            eprintln!("PANEL_NO_RESTART definido — não reiniciando.");
            std::process::exit(0);
        }
        // systemd: agenda o restart e só então encerra. Com `--no-block` o
        // systemctl retorna assim que o job é enfileirado; sem esperar por ele,
        // o systemd desativa a unidade e mata o próprio systemctl antes do
        // pedido chegar — o painel ficava parado depois de atualizar.
        if let Some(unit) = detectar_unidade_systemd() {
            eprintln!("Reiniciando a unidade systemd '{unit}'…");
            let agendado = std::process::Command::new("systemctl")
                .args(["restart", "--no-block", &unit])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if agendado {
                // Folga para o systemd iniciar o job antes de sairmos.
                std::thread::sleep(Duration::from_millis(500));
                std::process::exit(0);
            }
            // Sem agendamento: sai com erro para o `Restart=on-failure` da
            // unidade subir o binário novo mesmo assim.
            eprintln!("aviso: não foi possível agendar o restart via systemd.");
            std::process::exit(1);
        }
        // Processo novo herda ambiente/args; o bind tem retry (PANEL_BIND_RETRY).
        let exe = self.restart_exe_path().unwrap_or_else(|| {
            std::env::current_exe().unwrap_or_else(|_| PathBuf::from("cobaltdeck"))
        });
        eprintln!("Reiniciando {}…", exe.display());
        let _ = std::process::Command::new(&exe)
            .args(std::env::args_os().skip(1))
            .env("PANEL_BIND_RETRY", "30")
            .stdin(std::process::Stdio::null())
            .spawn();
        std::process::exit(0);
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn last_check_json(c: &LastCheck) -> Value {
    json!({ "at": c.at, "latest": c.latest, "update_available": c.update_available, "error": c.error })
}

fn job_json(j: &Job) -> Value {
    json!({
        "status": j.status.as_str(),
        "started_at": j.started_at,
        "finished_at": j.finished_at,
        "target": j.target,
        "steps": j.steps,
        "downloaded": j.downloaded,
        "total": j.total,
        "error": j.error,
    })
}

fn set_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mut perm = std::fs::metadata(path)
        .map_err(|e| format!("Sem metadados do binário: {e}"))?
        .permissions();
    perm.set_mode(0o755);
    std::fs::set_permissions(path, perm).map_err(|e| format!("Falha ao tornar o binário executável: {e}"))
}

fn sha256_file(path: &Path) -> Result<String, std::io::Error> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn extract_tar_gz(tar_path: &Path, dest: &Path) -> Result<(), String> {
    let file = std::fs::File::open(tar_path).map_err(|e| format!("Falha ao abrir o pacote: {e}"))?;
    let gz = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(gz);
    archive.set_preserve_permissions(true);
    std::fs::create_dir_all(dest).map_err(|e| format!("Falha ao criar o diretório de extração: {e}"))?;
    archive.unpack(dest).map_err(|e| format!("Falha ao extrair o pacote: {e}"))
}

fn find_single_root(dir: &Path) -> Option<PathBuf> {
    let mut entries = std::fs::read_dir(dir).ok()?.flatten().collect::<Vec<_>>();
    entries.sort_by_key(|e| e.file_name());
    entries.into_iter().map(|e| e.path()).find(|p| p.is_dir())
}

/// Localiza o `static/` que acompanha o binário no pacote de release.
/// Funciona tanto para o tarball com diretório raiz (`cobaltdeck-<tag>-.../`)
/// quanto para um pacote plano (`cobaltdeck` + `static/` no mesmo nível).
fn release_static_dir(bin: &Path) -> Option<PathBuf> {
    let dir = bin.parent()?.join("static");
    dir.is_dir().then_some(dir)
}

/// Localiza o binário do Agent que acompanha o Master no pacote de release.
fn release_agent_binary(bin: &Path) -> Option<PathBuf> {
    let agent = bin.parent()?.join("cobaltdeck-agent");
    agent.is_file().then_some(agent)
}

/// Procura o binário no pacote: prefere o nome exato `cobaltdeck`; aceita
/// `cobaltdeck-*`; ignora sidecars (`.sha256`), backup (`.bak`) e auxiliares.
fn find_binary(dir: &Path) -> Option<PathBuf> {
    let mut fallback: Option<PathBuf> = None;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if p.file_name().map(|n| n == "static").unwrap_or(false) {
                    continue;
                }
                stack.push(p);
                continue;
            }
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if name == "cobaltdeck" {
                return Some(p);
            }
            let auxiliar = name.ends_with(".sha256")
                || name.ends_with(".bak")
                || name.ends_with(".service")
                || name.ends_with(".timer")
                || name.ends_with(".md")
                || name.ends_with(".txt");
            if name.starts_with("cobaltdeck-") && !auxiliar && fallback.is_none() {
                fallback = Some(p);
            }
        }
    }
    fallback.filter(|p| p.is_file())
}

/// Detecta a unidade systemd deste processo: PANEL_SYSTEMD_UNIT → cgroup
/// próprio (`0::/system.slice/painel.service`) → heurística do unit legado.
fn detectar_unidade_systemd() -> Option<String> {
    if let Ok(u) = std::env::var("PANEL_SYSTEMD_UNIT") {
        if !u.trim().is_empty() {
            return Some(u.trim().to_string());
        }
    }
    if let Ok(txt) = std::fs::read_to_string("/proc/self/cgroup") {
        if let Some(u) = unidade_de_cgroup(&txt) {
            return Some(u);
        }
    }
    if Path::new("/run/systemd/system").exists() && Path::new("/etc/systemd/system/painel.service").exists() {
        return Some("painel".into());
    }
    None
}

/// Extrai `<algo>.service` do texto do cgroup (v1 e v2), ignorando init.scope.
/// A unidade é o ÚLTIMO componente do caminho (`system.slice/painel.service`
/// → `painel.service`) — `systemctl restart` recusa o caminho completo.
fn unidade_de_cgroup(txt: &str) -> Option<String> {
    for segmento in txt.split([':', '\n']) {
        let s = segmento.trim().trim_start_matches('/');
        let nome = s.rsplit('/').next().unwrap_or("");
        if nome.ends_with(".service") && nome != "init.scope" {
            return Some(nome.to_string());
        }
    }
    None
}

/// Localiza o cargo: PANEL_CARGO → ~/.cargo/bin → CARGO_HOME/bin → PATH.
pub fn find_cargo() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("PANEL_CARGO") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let p = PathBuf::from(home).join(".cargo/bin/cargo");
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(ch) = std::env::var("CARGO_HOME") {
        let p = PathBuf::from(ch).join("bin/cargo");
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("cargo");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("Falha ao criar {}: {e}", dst.display()))?;
    let entries = std::fs::read_dir(src).map_err(|e| format!("Falha ao ler {}: {e}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("Falha ao ler {}: {e}", src.display()))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            std::fs::copy(&from, &to).map_err(|e| format!("Falha ao copiar {}: {e}", from.display()))?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Rotas (novas — sem contraparte no Python)
// ---------------------------------------------------------------------------

/// Gerenciar atualizações altera o binário em execução e a origem do código:
/// exige `admin` quando o mapa de papéis do Data Center está explícito. Sem
/// mapa (instalação single-server), todo usuário autenticado é admin.
fn role_can_update(role: &str) -> bool {
    role == "admin"
}

fn require_update_admin(state: &SharedState, headers: &HeaderMap) -> Result<String, Response> {
    let user = match require_user(state, headers) {
        Ok(user) => user,
        Err(response) => return Err(response),
    };
    if !role_can_update(&state.infra.role_for(&user)) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "Seu papel não permite gerenciar atualizações.",
        ));
    }
    Ok(user)
}

pub async fn update_status(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_update_admin(&state, &headers) {
        return response;
    }
    ok_json(state.updater.status())
}

pub async fn update_check(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_update_admin(&state, &headers) {
        return response;
    }
    match state.updater.check().await {
        Ok(v) => ok_json(v),
        // Conflito (já existe uma checagem rodando) não é falha do GitHub e
        // não deve apagar o resultado da última checagem.
        Err(msg) if msg.contains("em andamento") => api_error(StatusCode::CONFLICT, &msg),
        Err(msg) => {
            // Registra o erro da checagem para o status também mostrá-lo.
            state.updater.record_check_error(&msg);
            api_error(StatusCode::BAD_GATEWAY, &msg)
        }
    }
}

pub async fn update_config_get(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_update_admin(&state, &headers) {
        return response;
    }
    ok_json(state.updater.config_json())
}

pub async fn update_config_post(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(response) = require_update_admin(&state, &headers) {
        return response;
    }
    let value: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return api_error(StatusCode::BAD_REQUEST, "Corpo JSON inválido."),
    };
    match state.updater.set_config(&value) {
        Ok(status) => {
            let config = status["config"].clone();
            ok_json(json!({ "config": config, "status": status }))
        }
        Err(msg) => api_error(StatusCode::BAD_REQUEST, &msg),
    }
}

pub async fn update_apply(State(state): State<SharedState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    if let Err(response) = require_update_admin(&state, &headers) {
        return response;
    }
    let force = serde_json::from_slice::<Value>(&body)
        .map(|v| v["force"].as_bool().unwrap_or(false))
        .unwrap_or(false);
    match state.updater.start_apply(force) {
        Ok(job) => ok_json(job),
        Err((code, msg)) => api_error(code, &msg),
    }
}

// ---------------------------------------------------------------------------
// Testes
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compara_versoes_com_prefixo_v() {
        assert_eq!(version_cmp("v2.0.1", "2.0.0"), std::cmp::Ordering::Greater);
        assert_eq!(version_cmp("2.0.0", "V2.0.0"), std::cmp::Ordering::Equal);
        assert_eq!(version_cmp("1.10.0", "1.9.9"), std::cmp::Ordering::Greater);
        assert_eq!(version_cmp("2.0", "2.0.0.0"), std::cmp::Ordering::Equal);
        assert_eq!(version_cmp("2.1.0", "2.0.9"), std::cmp::Ordering::Greater);
    }

    #[test]
    fn pre_release_e_menor_que_a_final() {
        assert_eq!(version_cmp("2.0.0-migration.1", "2.0.0"), std::cmp::Ordering::Less);
        assert_eq!(version_cmp("2.0.0-rc1", "2.0.0"), std::cmp::Ordering::Less);
        assert_eq!(version_cmp("2.0.0-rc2", "2.0.0-rc1"), std::cmp::Ordering::Greater);
        assert_eq!(version_cmp("2.0.0-migration.2", "2.0.0-migration.1"), std::cmp::Ordering::Greater);
        assert_eq!(version_cmp("3.0.0-1", "3.0.0-alpha"), std::cmp::Ordering::Less);
    }

    #[test]
    fn escolhe_asset_da_plataforma() {
        let assets = vec![
            json!({ "name": "cobaltdeck-v2.1.0-linux-aarch64.tar.gz" }),
            json!({ "name": "cobaltdeck-v2.1.0-linux-x86_64.tar.gz" }),
            json!({ "name": "codigo-fonte.zip" }),
        ];
        let picked = pick_asset(&assets).unwrap();
        assert_eq!(picked["name"], "cobaltdeck-v2.1.0-linux-x86_64.tar.gz");
        assert!(pick_asset(&[json!({ "name": "outro-arquivo.tar.gz" })]).is_none());
    }

    #[test]
    fn sha256_de_arquivo() {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-test-sha-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Vetor conhecido: sha256("") =
        // e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
        let vazio = dir.join("vazio.bin");
        std::fs::write(&vazio, b"").unwrap();
        assert_eq!(
            sha256_file(&vazio).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let hex = sha256_file(&dir).unwrap_or_else(|_| "0".repeat(64));
        let _ = hex; // diretório não é arquivo: erro tratado sem panic
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn extrai_tar_gz_e_encontra_binario() {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-test-tar-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("conteudo")).unwrap();
        let bin_path = dir.join("conteudo/cobaltdeck");
        std::fs::write(&bin_path, b"binario").unwrap();
        std::fs::create_dir_all(dir.join("conteudo/static/js")).unwrap();
        std::fs::write(dir.join("conteudo/static/js/app.js"), b"// js").unwrap();
        let tar_path = dir.join("pacote.tar.gz");
        {
            let file = std::fs::File::create(&tar_path).unwrap();
            let enc = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            let mut builder = tar::Builder::new(enc);
            builder.append_path_with_name(&bin_path, "cobaltdeck").unwrap();
            builder.append_dir_all("static", dir.join("conteudo/static")).unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let out = dir.join("extraido");
        extract_tar_gz(&tar_path, &out).unwrap();
        let bin = find_binary(&out).unwrap();
        assert_eq!(bin.file_name().unwrap(), "cobaltdeck");
        assert!(out.join("static/js/app.js").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pacote_de_release_com_diretorio_raiz_atualiza_static() {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-test-rel-{}", std::process::id()));
        let root_name = "cobaltdeck-v9.9.9-linux-x86_64";
        let root = dir.join(root_name);
        std::fs::create_dir_all(root.join("static/js")).unwrap();
        std::fs::write(root.join("cobaltdeck"), b"binario").unwrap();
        std::fs::write(root.join("cobaltdeck-agent"), b"agent").unwrap();
        std::fs::write(root.join("README.md"), b"leiame").unwrap();
        std::fs::write(root.join("static/js/app.js"), b"// js novo").unwrap();
        // Empacota com diretório raiz, exatamente como o workflow de release.
        let tar_path = dir.join("release.tar.gz");
        {
            let file = std::fs::File::create(&tar_path).unwrap();
            let enc = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            let mut builder = tar::Builder::new(enc);
            builder.append_dir_all(root_name, &root).unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let out = dir.join("extraido");
        extract_tar_gz(&tar_path, &out).unwrap();
        let bin = find_binary(&out).unwrap();
        assert_eq!(bin.file_name().unwrap(), "cobaltdeck");
        let static_dir = release_static_dir(&bin).expect("static ao lado do binário no pacote");
        assert!(static_dir.join("js/app.js").is_file());
        assert!(std::fs::read_to_string(static_dir.join("js/app.js")).unwrap().contains("js novo"));
        // Layout plano (sem diretório raiz) continua funcionando.
        let plano = dir.join("plano");
        std::fs::create_dir_all(plano.join("static")).unwrap();
        std::fs::write(plano.join("cobaltdeck"), b"binario").unwrap();
        std::fs::write(plano.join("static/app.js"), b"// plano").unwrap();
        let bin_plano = find_binary(&plano).unwrap();
        assert!(release_static_dir(&bin_plano).unwrap().join("app.js").is_file());
        // Sem static no pacote: binário ainda é atualizado, sem erro.
        let sem_static = dir.join("sem-static");
        std::fs::create_dir_all(&sem_static).unwrap();
        std::fs::write(sem_static.join("cobaltdeck"), b"binario").unwrap();
        assert!(release_static_dir(&sem_static.join("cobaltdeck")).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn somente_admin_gerencia_atualizacoes() {
        assert!(role_can_update("admin"));
        assert!(!role_can_update("operator"));
        assert!(!role_can_update("viewer"));
    }

    #[test]
    fn localiza_cargo_em_path_inexistente_sem_panic() {
        // Em ambiente de teste pode haver ou não cargo; só não pode panicar.
        let _ = find_cargo();
    }

    #[test]
    fn unidade_systemd_do_cgroup() {
        // cgroup v2
        assert_eq!(
            unidade_de_cgroup("0::/system.slice/painel.service\n"),
            Some("painel.service".to_string())
        );
        // cgroup v1 (vários controladores)
        assert_eq!(
            unidade_de_cgroup("12:pids:/system.slice/painel.service\n1:name=systemd:/painel.service\n"),
            Some("painel.service".to_string())
        );
        // fora do systemd (container/shell) e init.scope não conta
        assert_eq!(unidade_de_cgroup("0::/\n"), None);
        assert_eq!(unidade_de_cgroup("0::/init.scope\n"), None);
    }

    #[test]
    fn binario_do_pacote_prefere_o_nome_exato() {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-test-bin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Auxiliares não devem vencer o binário exato
        std::fs::write(dir.join("cobaltdeck.service"), "unit").unwrap();
        std::fs::write(dir.join("cobaltdeck-v2.0-linux-x86_64.sha256"), "hash").unwrap();
        std::fs::write(dir.join("cobaltdeck.bak"), "velho").unwrap();
        assert_eq!(find_binary(&dir), None, "sem binário de verdade: nada");
        std::fs::write(dir.join("cobaltdeck-v2.0-linux-x86_64"), "bin-renomeado").unwrap();
        assert_eq!(find_binary(&dir).unwrap().file_name().unwrap(), "cobaltdeck-v2.0-linux-x86_64");
        std::fs::write(dir.join("cobaltdeck"), "bin-exato").unwrap();
        assert_eq!(find_binary(&dir).unwrap().file_name().unwrap(), "cobaltdeck");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn last_check_obsoleto_e_corrigido_ao_recarregar() {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-test-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let atual = current_version();
        // Release com a MESMA versão atual: não é mais atualização.
        let json_mesma = format!(
            r#"{{"last_check":{{"at":1700000000,"latest":{{"kind":"release","version":"v{atual}"}},"update_available":true}}}}"#
        );
        std::fs::write(dir.join("update.json"), json_mesma).unwrap();
        let st = UpdateManager::new(&dir).status();
        assert_eq!(st["last_check"]["update_available"], false, "mesma versão não deve oferecer atualização");

        // Versão diferente: continua disponível.
        let json_outra = format!(
            r#"{{"last_check":{{"at":1700000000,"latest":{{"kind":"release","version":"v99.0.0"}},"update_available":true}}}}"#
        );
        std::fs::write(dir.join("update.json"), json_outra).unwrap();
        let st = UpdateManager::new(&dir).status();
        assert_eq!(st["last_check"]["update_available"], true);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn persistencia_sobrevive_a_recarregar() {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-test-persist-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("update.json"),
            r#"{"last_check":{"at":1700000000,"latest":{"kind":"release","version":"v9.9.9"},"update_available":true,"error":null},"job":{"status":"done","started_at":1,"target":"v9.9.9","steps":["a","b"],"error":null}}"#,
        )
        .unwrap();
        let mgr = UpdateManager::new(&dir);
        let st = mgr.status();
        assert_eq!(st["last_check"]["latest"]["version"], "v9.9.9");
        assert_eq!(st["last_check"]["update_available"], true);
        // Job concluído persistido recarrega como concluído.
        assert_eq!(st["job"]["status"], "done");
        assert_eq!(st["job"]["error"], Value::Null);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn job_running_no_reinicio_vira_falha() {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-test-persist2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("update.json"),
            r#"{"job":{"status":"running","started_at":1,"target":"v9.9.9","steps":["a"],"error":null}}"#,
        )
        .unwrap();
        let mgr = UpdateManager::new(&dir);
        let st = mgr.status();
        assert_eq!(st["job"]["status"], "failed");
        assert!(st["job"]["error"].as_str().unwrap().contains("interrompida"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn job_em_andamento_bloqueia_novo_apply() {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-test-job-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mgr = std::sync::Arc::new(UpdateManager::new(&dir));
        // Sem checagem prévia: 409 com mensagem explicativa.
        let err = mgr.start_apply(false).err().unwrap();
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(err.1.contains("Verifique as atualizações"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn swap_troca_binario_com_backup_e_static() {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-test-swap-{}", std::process::id()));
        let exe_dir = dir.join("bin"); // fora de "target/": layout de produção
        std::fs::create_dir_all(&exe_dir).unwrap();
        let exe = exe_dir.join("cobaltdeck");
        std::fs::write(&exe, b"versao-antiga").unwrap();
        // Pacote novo: binário + static/js/app.js
        let stage = dir.join("stage");
        std::fs::create_dir_all(stage.join("static/js")).unwrap();
        let novo = stage.join("novo-bin");
        std::fs::write(&novo, b"versao-nova").unwrap();
        std::fs::write(stage.join("static/js/app.js"), b"// novo js").unwrap();
        // static/ antigo com arquivo que deve ser sobrescrito e outro que some.
        std::fs::create_dir_all(exe_dir.join("static/js")).unwrap();
        std::fs::write(exe_dir.join("static/js/app.js"), b"// js antigo").unwrap();
        std::fs::write(exe_dir.join("static/js/removido.js"), b"// remover").unwrap();

        let mgr = UpdateManager::new(&dir);
        mgr.swap_at(&exe, &novo, Some(&stage.join("static")), None).unwrap();

        assert_eq!(std::fs::read(&exe).unwrap(), b"versao-nova");
        assert_eq!(std::fs::read(exe_dir.join("cobaltdeck.bak")).unwrap(), b"versao-antiga");
        assert_eq!(std::fs::read(exe_dir.join("static/js/app.js")).unwrap(), b"// novo js");
        assert!(!exe_dir.join("static/js/removido.js").exists());
        // Substituição limpa: não sobra árvore temporária (.novo/.antigo).
        assert!(!exe_dir.join(".static.novo").exists());
        assert!(!exe_dir.join(".static.antigo").exists());
        // O reinício precisa apontar para o binário NOVO, não para o .bak.
        assert_eq!(mgr.restart_exe_path(), Some(exe.clone()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn falha_ao_preparar_agent_preserva_instalacao_e_backup() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("cobaltdeck");
        let backup = dir.path().join("cobaltdeck.bak");
        let new = dir.path().join("novo");
        let static_dir = dir.path().join("static");
        std::fs::write(&exe, b"atual").unwrap();
        std::fs::write(&backup, b"backup anterior").unwrap();
        std::fs::write(&new, b"novo").unwrap();
        std::fs::create_dir(&static_dir).unwrap();
        std::fs::write(static_dir.join("index.html"), b"frontend atual").unwrap();
        let mgr = UpdateManager::new(dir.path());
        let result = mgr.swap_at(&exe, &new, Some(&static_dir), Some(&dir.path().join("ausente")));
        assert!(result.is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"atual");
        assert_eq!(std::fs::read(&backup).unwrap(), b"backup anterior");
        assert_eq!(std::fs::read(static_dir.join("index.html")).unwrap(), b"frontend atual");
        assert_eq!(mgr.restart_exe_path(), None);
    }

    #[test]
    fn normaliza_repositorio_e_branch() {
        assert_eq!(normalize_repo("SavioDesenvolver/CobaltDeck").unwrap(), "SavioDesenvolver/CobaltDeck");
        assert_eq!(
            normalize_repo("https://github.com/SavioDesenvolver/CobaltDeck.git").unwrap(),
            "SavioDesenvolver/CobaltDeck"
        );
        assert_eq!(
            normalize_repo("github.com/SavioDesenvolver/CobaltDeck/").unwrap(),
            "SavioDesenvolver/CobaltDeck"
        );
        assert!(normalize_repo("sem-barra").is_err());
        assert!(normalize_repo("dono/repo com espaço").is_err());
        assert!(normalize_repo("dono/repo?x=1").is_err());

        assert_eq!(normalize_branch("").unwrap(), "");
        assert_eq!(normalize_branch(" rust ").unwrap(), "rust");
        assert_eq!(normalize_branch("feature/auto-update").unwrap(), "feature/auto-update");
        assert!(normalize_branch("branch com espaço").is_err());
        assert!(normalize_branch("a..b").is_err());
        assert!(normalize_branch("/comeca-com-barra").is_err());
    }

    #[test]
    fn normaliza_intervalo_automatico() {
        assert_eq!(normalize_interval(0).unwrap(), 0);
        assert_eq!(normalize_interval(MIN_AUTO_CHECK_SECS).unwrap(), MIN_AUTO_CHECK_SECS);
        assert_eq!(normalize_interval(DEFAULT_AUTO_CHECK_SECS).unwrap(), DEFAULT_AUTO_CHECK_SECS);
        assert!(normalize_interval(60).is_err());
        assert!(normalize_interval(MAX_AUTO_CHECK_SECS + 1).is_err());
    }

    #[test]
    fn config_persistida_e_salva_no_update_json() {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-test-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mgr = UpdateManager::new(&dir);
        let st = mgr
            .set_config(&json!({
                "repo": "https://github.com/Outro/Repo.git",
                "branch": "release",
                "auto_check_secs": 7200,
                "auto_apply": true,
            }))
            .unwrap();
        assert_eq!(st["config"]["repo"], "Outro/Repo");
        assert_eq!(st["config"]["branch"], "release");
        assert_eq!(st["config"]["auto_check_secs"], 7200);
        assert_eq!(st["config"]["auto_apply"], true);

        // Recarrega do disco: a configuração do painel vence os padrões.
        let mgr2 = UpdateManager::new(&dir);
        let st2 = mgr2.status();
        assert_eq!(st2["config"]["repo"], "Outro/Repo");
        assert_eq!(st2["config"]["branch"], "release");
        assert_eq!(st2["config"]["auto_check_secs"], 7200);
        assert_eq!(st2["config"]["auto_apply"], true);
        assert_eq!(st2["source"]["repo"], "Outro/Repo");
        assert_eq!(st2["source"]["auto"], false);

        // Config inválida não é aceita nem gravada.
        assert!(mgr2.set_config(&json!({ "repo": "invalido" })).is_err());
        assert!(mgr2.set_config(&json!({ "auto_check_secs": 1 })).is_err());
        assert_eq!(mgr2.status()["config"]["repo"], "Outro/Repo");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn auto_install_vem_ligado_por_padrao() {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-test-auto-default-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Instalação nova (sem update.json): já aplica atualizações sozinha.
        let mgr = UpdateManager::new(&dir);
        assert_eq!(mgr.status()["config"]["auto_apply"], true);
        // O toggle do painel consegue desligar.
        let st = mgr.set_config(&json!({ "auto_apply": false })).unwrap();
        assert_eq!(st["config"]["auto_apply"], false);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn branch_automatica_vazia_e_indicada_no_status() {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-test-auto-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mgr = UpdateManager::new(&dir);
        let st = mgr.set_config(&json!({ "branch": "" })).unwrap();
        assert_eq!(st["source"]["auto"], true);
        assert_eq!(st["config"]["branch"], "");
        // Próxima checagem existe quando o intervalo está ligado.
        assert!(st["config"]["next_check"].as_i64().is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn swap_preserva_static_em_layout_de_desenvolvimento() {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-test-swapdev-{}", std::process::id()));
        let exe_dir = dir.join("target/release"); // dentro de "target/": dev
        std::fs::create_dir_all(&exe_dir).unwrap();
        let exe = exe_dir.join("cobaltdeck");
        std::fs::write(&exe, b"antigo").unwrap();
        let stage = dir.join("stage");
        std::fs::create_dir_all(stage.join("static")).unwrap();
        let novo = stage.join("novo-bin");
        std::fs::write(&novo, b"novo").unwrap();
        std::fs::write(stage.join("static/app.js"), b"// novo").unwrap();

        let mgr = UpdateManager::new(&dir);
        mgr.swap_at(&exe, &novo, Some(&stage.join("static")), None).unwrap();

        assert_eq!(std::fs::read(&exe).unwrap(), b"novo");
        assert!(!exe_dir.join("static").exists(), "static do código-fonte não deve ser tocado no dev");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn swap_atualiza_agent_ao_lado_do_master() {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-test-swapagent-{}", std::process::id()));
        let exe_dir = dir.join("bin");
        std::fs::create_dir_all(&exe_dir).unwrap();
        let exe = exe_dir.join("cobaltdeck");
        let agent = exe_dir.join("cobaltdeck-agent");
        std::fs::write(&exe, b"master-antigo").unwrap();
        std::fs::write(&agent, b"agent-antigo").unwrap();
        let stage = dir.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let novo = stage.join("novo-bin");
        let novo_agent = stage.join("agent-novo");
        std::fs::write(&novo, b"master-novo").unwrap();
        std::fs::write(&novo_agent, b"agent-novo").unwrap();

        let mgr = UpdateManager::new(&dir);
        mgr.swap_at(&exe, &novo, None, Some(&novo_agent)).unwrap();

        assert_eq!(std::fs::read(&exe).unwrap(), b"master-novo");
        assert_eq!(std::fs::read(&agent).unwrap(), b"agent-novo");
        assert_eq!(std::fs::read(exe_dir.join("cobaltdeck-agent.bak")).unwrap(), b"agent-antigo");
        assert!(!exe_dir.join(".cobaltdeck-agent.novo").exists());
        // No pacote de release o Agent fica ao lado do binário.
        assert_eq!(release_agent_binary(&novo), None);
        std::fs::write(stage.join("cobaltdeck-agent"), b"agent").unwrap();
        assert_eq!(release_agent_binary(&novo), Some(stage.join("cobaltdeck-agent")));
        std::fs::remove_dir_all(&dir).ok();
    }
}
