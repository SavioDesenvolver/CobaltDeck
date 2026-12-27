//! Cliente HTTPS e ciclo de vida do Agent.

use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
use base64::Engine as _;
use rand::Rng;
use openssl::asn1::Asn1Time;
use openssl::x509::X509;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, Error as TlsError, SignatureScheme};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::agent_protocol::{
    AgentOperation, AgentOperationResult, EnrollmentRequest, EnrollmentResponse,
    AGENT_PROTOCOL_VERSION,
};

use super::collector::Collector;
use super::exec;
use super::secret::{decrypt_token, encrypt_token, load_or_create_key, write_json_0600};

const DEFAULT_DATA_DIR: &str = "/var/lib/cobaltdeck-agent";
const DEFAULT_KEY_FILE: &str = "/etc/cobaltdeck-agent/agent.key";
const CONFIG_FILE: &str = "agent.json";

#[derive(Clone, Debug)]
pub struct Options {
    pub master: Option<String>,
    pub node_id: Option<String>,
    pub data_dir: PathBuf,
    pub key_file: PathBuf,
    pub ca_cert: Option<String>,
    pub fingerprint: Option<String>,
    pub once: bool,
    pub reenroll: bool,
    pub enroll_stdin: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            master: std::env::var("PANEL_AGENT_MASTER").ok(),
            node_id: std::env::var("PANEL_AGENT_NODE_ID").ok(),
            data_dir: std::env::var("PANEL_AGENT_DATA_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from(DEFAULT_DATA_DIR)),
            key_file: std::env::var("PANEL_AGENT_KEY_FILE")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from(DEFAULT_KEY_FILE)),
            ca_cert: std::env::var("PANEL_AGENT_CA_CERT").ok(),
            fingerprint: std::env::var("PANEL_AGENT_CA_SHA256").ok(),
            once: env_bool("PANEL_AGENT_ONCE"),
            reenroll: false,
            enroll_stdin: false,
        }
    }
}

impl Options {
    pub fn parse_from<I>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = String>,
    {
        let mut options = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let mut value = |name: &str| {
                args.next()
                    .filter(|value| !value.starts_with("--"))
                    .ok_or_else(|| format!("{name} exige um valor"))
            };
            match arg.as_str() {
                "--master" => options.master = Some(value("--master")?),
                "--node-id" => options.node_id = Some(value("--node-id")?),
                "--data-dir" => options.data_dir = PathBuf::from(value("--data-dir")?),
                "--key-file" => options.key_file = PathBuf::from(value("--key-file")?),
                "--ca-cert" => options.ca_cert = Some(value("--ca-cert")?),
                "--fingerprint" => options.fingerprint = Some(value("--fingerprint")?),
                "--once" => options.once = true,
                "--reenroll" => options.reenroll = true,
                "--enroll-stdin" => options.enroll_stdin = true,
                "--help" | "-h" => return Err(help_text()),
                other => {
                    return Err(format!(
                        "Argumento desconhecido: {other}\n\n{}",
                        help_text()
                    ))
                }
            }
        }
        Ok(options)
    }
}

pub fn help_text() -> String {
    "cobaltdeck-agent — Agent opcional por push HTTPS\n\n\
     Uso: cobaltdeck-agent --master https://MASTER:9443 --node-id nd_... \\\n\
       --ca-cert /caminho/master.pem --fingerprint SHA256 [--once] [--reenroll]\n\n\
     Use --enroll-stdin para ler o enrollment da entrada padrão.\n\
     Sem essa opção, o Agent aceita PANEL_AGENT_ENROLL_TOKEN.\n\
     HTTP só é aceito em loopback com PANEL_AGENT_ALLOW_HTTP=1 (testes locais).\n\
     Variáveis: PANEL_AGENT_MASTER, PANEL_AGENT_NODE_ID, PANEL_AGENT_DATA_DIR,\n\
     PANEL_AGENT_KEY_FILE, PANEL_AGENT_CA_CERT, PANEL_AGENT_CA_SHA256, PANEL_AGENT_ONCE."
        .into()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AgentConfig {
    #[serde(default)]
    master: String,
    #[serde(default)]
    node_id: String,
    #[serde(default)]
    agent_token_ciphertext: String,
    #[serde(default)]
    ca_cert: Option<String>,
    #[serde(default)]
    fingerprint: Option<String>,
    #[serde(default = "default_poll")]
    poll_secs: u64,
}

fn default_poll() -> u64 {
    10
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            master: String::new(),
            node_id: String::new(),
            agent_token_ciphertext: String::new(),
            ca_cert: None,
            fingerprint: None,
            poll_secs: default_poll(),
        }
    }
}

pub async fn run(options: Options) -> Result<(), String> {
    std::fs::create_dir_all(&options.data_dir).map_err(|exc| {
        format!(
            "não foi possível criar {}: {exc}",
            options.data_dir.display()
        )
    })?;
    let config_path = options.data_dir.join(CONFIG_FILE);
    let mut config = match std::fs::read_to_string(&config_path) {
        Ok(raw) => serde_json::from_str::<AgentConfig>(&raw)
            .map_err(|exc| format!("configuração {} inválida: {exc}", config_path.display()))?,
        Err(exc) if exc.kind() == std::io::ErrorKind::NotFound => AgentConfig::default(),
        Err(exc) => {
            return Err(format!(
                "não foi possível ler {}: {exc}",
                config_path.display()
            ))
        }
    };
    if let Some(master) = options.master {
        config.master = master;
    }
    if let Some(node_id) = options.node_id {
        config.node_id = node_id;
    }
    if let Some(ca_cert) = options.ca_cert {
        config.ca_cert = Some(ca_cert);
    }
    if let Some(fingerprint) = options.fingerprint {
        config.fingerprint = Some(fingerprint);
    }
    if options.reenroll {
        config.agent_token_ciphertext.clear();
    }
    config.master = validate_master_url(&config.master)?;
    if config.node_id.is_empty() {
        return Err("Informe --node-id ou PANEL_AGENT_NODE_ID.".into());
    }
    let http = build_http_client(config.ca_cert.as_deref(), config.fingerprint.as_deref())?;
    let key = load_or_create_key(&options.key_file)?;

    if config.agent_token_ciphertext.is_empty() {
        let enrollment_token = if options.enroll_stdin {
            let mut token = String::new();
            std::io::stdin()
                .take(1025)
                .read_to_string(&mut token)
                .map_err(|_| "Não foi possível ler o enrollment da entrada padrão.")?;
            if token.len() > 1024 || token.trim().is_empty() {
                return Err("Token de enrollment inválido na entrada padrão.".into());
            }
            token.trim().to_string()
        } else {
            std::env::var("PANEL_AGENT_ENROLL_TOKEN")
                .ok()
                .filter(|token| !token.trim().is_empty())
                .ok_or("Informe o token de enrollment pela entrada padrão ou pelo ambiente.")?
        };
        let request = EnrollmentRequest {
            node_id: config.node_id.clone(),
            token: enrollment_token,
            agent_version: env!("CARGO_PKG_VERSION").into(),
            protocol_version: AGENT_PROTOCOL_VERSION,
        };
        let value = post_json(
            &http,
            &config.master,
            "/api/v1/infrastructure/agent/enroll",
            None,
            &serde_json::to_value(request).map_err(|exc| exc.to_string())?,
        )
        .await?;
        let response: EnrollmentResponse = serde_json::from_value(value)
            .map_err(|exc| format!("resposta de enrollment inválida: {exc}"))?;
        if response.node_id != config.node_id || response.protocol_version != AGENT_PROTOCOL_VERSION
        {
            return Err("O Master respondeu um enrollment para outro Node ou protocolo.".into());
        }
        config.agent_token_ciphertext = encrypt_token(&key, &response.agent_token)?;
        config.poll_secs = response.poll_secs.clamp(2, 3600);
        eprintln!(
            "enrollment concluído para {}; token permanente cifrado em repouso",
            config.node_id
        );
    }
    let agent_token = decrypt_token(&key, &config.agent_token_ciphertext)?;
    save_config(&config_path, &config)?;

    let mut collector = Collector::new();
    // A primeira taxa de CPU/rede precisa de duas leituras separadas.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut failures = 0u32;
    let mut results_to_send: Vec<AgentOperationResult> = Vec::new();
    loop {
        let mut snapshot = collector.snapshot(&config.node_id);
        let workloads = exec::collect_workloads().await;
        if workloads.docker_available && !snapshot.capabilities.iter().any(|cap| cap == "docker") {
            snapshot.capabilities.push("docker".into());
        }
        snapshot.workloads = workloads;
        snapshot.operation_results = results_to_send.clone();
        match post_json(
            &http,
            &config.master,
            "/api/v1/infrastructure/agent/ingest",
            Some(&agent_token),
            &serde_json::to_value(&snapshot).map_err(|exc| exc.to_string())?,
        )
        .await
        {
            Ok(response) => {
                failures = 0;
                results_to_send.clear();
                if let Some(poll) = response.get("next_poll_secs").and_then(Value::as_u64) {
                    let poll = poll.clamp(2, 3600);
                    if poll != config.poll_secs {
                        config.poll_secs = poll;
                        // Persiste o intervalo ajustado pelo Master para que um
                        // reinício do serviço não volte ao valor antigo.
                        if let Err(error) = save_config(&config_path, &config) {
                            eprintln!("aviso: não foi possível atualizar o intervalo: {error}");
                        }
                    }
                }
                if let Some(operations) = response.get("pending_operations").and_then(Value::as_array)
                {
                    for operation in operations.iter().take(32) {
                        let Ok(operation) = serde_json::from_value::<AgentOperation>(operation.clone())
                        else {
                            continue;
                        };
                        let result = exec::execute(&operation).await;
                        eprintln!(
                            "operação {} ({} {}): {}",
                            operation.id,
                            operation.runtime,
                            operation.action,
                            result.detail
                        );
                        results_to_send.push(result);
                    }
                }
                eprintln!("snapshot aceito pelo Master ({})", config.node_id);
                if options.once {
                    return Ok(());
                }
            }
            Err(error) => {
                if options.once {
                    return Err(error);
                }
                failures = failures.saturating_add(1);
                eprintln!("falha ao enviar snapshot ({failures}): {error}");
                if error.contains("HTTP 401") || error.contains("HTTP 403") {
                    return Err("Credencial recusada pelo Master; gere um novo enrollment e execute com --reenroll.".into());
                }
            }
        }
        let delay = retry_delay(config.poll_secs, failures);
        tokio::time::sleep(delay).await;
    }
}

fn request_error(error: reqwest::Error) -> String {
    use std::error::Error as _;
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    message
}

fn save_config(path: &std::path::Path, config: &AgentConfig) -> Result<(), String> {
    let value = serde_json::to_value(config).map_err(|exc| exc.to_string())?;
    write_json_0600(path, &value)
}

async fn post_json(
    client: &reqwest::Client,
    master: &str,
    path: &str,
    bearer: Option<&str>,
    body: &Value,
) -> Result<Value, String> {
    let mut request = client
        .post(format!("{master}{path}"))
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(body).map_err(|exc| exc.to_string())?);
    if let Some(token) = bearer {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.map_err(request_error)?;
    let status = response.status();
    let bytes = response.bytes().await.map_err(|exc| exc.to_string())?;
    if bytes.len() > 1024 * 1024 {
        return Err("Resposta do Master excede 1 MiB.".into());
    }
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| format!("Master respondeu HTTP {status} sem JSON válido"))?;
    if !status.is_success() {
        let detail = value
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or("erro não informado");
        return Err(format!("HTTP {status}: {detail}"));
    }
    Ok(value)
}

fn build_http_client(
    ca_cert: Option<&str>,
    fingerprint: Option<&str>,
) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .use_native_tls()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .user_agent(format!("cobaltdeck-agent/{}", env!("CARGO_PKG_VERSION")));
    if let Some(path) = ca_cert {
        let pem = std::fs::read(path)
            .map_err(|exc| format!("não foi possível ler o certificado {path}: {exc}"))?;
        if let Some(expected) = fingerprint {
            let certificate = X509::from_pem(&pem)
                .map_err(|_| "Certificado do Master inválido.")?;
            let der = certificate.to_der().map_err(|_| "Certificado do Master inválido.")?;
            let actual = format!("{:x}", Sha256::digest(&der));
            if normalize_fingerprint(expected) != actual {
                return Err(format!(
                    "Fingerprint do certificado não confere. Esperado {}, encontrado {}.",
                    normalize_fingerprint(expected),
                    actual
                ));
            }
            // Mesmo provider já usado pelo Master, sem outro backend nativo.
            #[allow(deprecated)]
            let provider = rustls::crypto::ring::default_provider();
            let verifier = PinnedMaster {
                der,
                certificate,
                algorithms: provider.signature_verification_algorithms,
            };
            let tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .map_err(|exc| format!("Não foi possível configurar o TLS: {exc}"))?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(verifier))
                .with_no_client_auth();
            builder = builder.use_preconfigured_tls(tls);
        } else {
            let certificate = reqwest::Certificate::from_pem(&pem)
                .map_err(|exc| format!("certificado do Master inválido: {exc}"))?;
            builder = builder.add_root_certificate(certificate);
        }
    } else if fingerprint.is_some() {
        return Err("--fingerprint exige --ca-cert.".into());
    }
    builder
        .build()
        .map_err(|exc| format!("não foi possível criar o cliente HTTPS: {exc}"))
}

#[derive(Debug)]
struct PinnedMaster {
    der: Vec<u8>,
    certificate: X509,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedMaster {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        if end_entity.as_ref() != self.der.as_slice() {
            return Err(CertificateError::ApplicationVerificationFailure.into());
        }
        let now = Asn1Time::from_unix(now.as_secs() as i64)
            .map_err(|_| CertificateError::BadEncoding)?;
        if self.certificate.not_before() > now {
            return Err(CertificateError::NotValidYet.into());
        }
        if self.certificate.not_after() < now {
            return Err(CertificateError::Expired.into());
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self, message: &[u8], cert: &CertificateDer<'_>, signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, signature, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self, message: &[u8], cert: &CertificateDer<'_>, signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn validate_master_url(master: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(master).map_err(|_| "URL do Master inválida.".to_string())?;
    let host = url.host_str().ok_or("URL do Master sem hostname.")?;
    let loopback = matches!(host, "localhost" | "127.0.0.1" | "::1")
        || host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false);
    match url.scheme() {
        "https" => {}
        "http" if loopback && env_bool("PANEL_AGENT_ALLOW_HTTP") => {
            eprintln!("aviso: HTTP sem TLS habilitado somente para teste em loopback");
        }
        "http" => return Err("O Master exige HTTPS. HTTP só é permitido em testes de loopback com PANEL_AGENT_ALLOW_HTTP=1.".into()),
        _ => return Err("URL do Master deve usar HTTPS.".into()),
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return Err(
            "URL do Master não pode conter usuário, senha, path, query ou fragmento.".into(),
        );
    }
    Ok(master.trim_end_matches('/').to_string())
}

#[cfg(test)]
fn certificate_fingerprint(pem: &[u8]) -> Result<String, String> {
    let text = std::str::from_utf8(pem).map_err(|_| "certificado PEM inválido".to_string())?;
    let encoded: String = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("-----"))
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| "certificado PEM inválido".to_string())?;
    Ok(format!("{:x}", Sha256::digest(der)))
}

fn normalize_fingerprint(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .flat_map(char::to_lowercase)
        .collect()
}

fn retry_delay(poll_secs: u64, failures: u32) -> Duration {
    if failures == 0 {
        return Duration::from_secs(poll_secs.clamp(2, 3600));
    }
    let exponent = failures.saturating_sub(1).min(4);
    let base = poll_secs
        .clamp(2, 3600)
        .saturating_mul(1u64 << exponent)
        .min(60);
    Duration::from_millis(base * 1000 + rand::thread_rng().gen_range(0..=1000))
}

fn env_bool(name: &str) -> bool {
    std::env::var(name)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_exige_tls_e_recusa_credenciais_na_url() {
        assert!(validate_master_url("https://painel:9443").is_ok());
        assert!(validate_master_url("http://10.0.0.2:9443").is_err());
        assert!(validate_master_url("https://user:pass@painel:9443").is_err());
        assert!(validate_master_url("https://painel:9443/api").is_err());
        assert!(validate_master_url("ftp://painel").is_err());
    }

    #[test]
    fn fingerprint_e_calculado_sobre_o_der() {
        let pem = b"-----BEGIN CERTIFICATE-----\nYWJjZGVm\n-----END CERTIFICATE-----\n";
        let fingerprint = certificate_fingerprint(pem).unwrap();
        assert_eq!(fingerprint, format!("{:x}", Sha256::digest(b"abcdef")));
        assert_eq!(normalize_fingerprint("AA:BB:cc"), "aabbcc");
    }

    #[test]
    fn backoff_cresce_e_tem_teto() {
        assert_eq!(retry_delay(10, 0), Duration::from_secs(10));
        assert!(retry_delay(10, 1) >= Duration::from_secs(10));
        assert!(retry_delay(10, 20) <= Duration::from_millis(61_000));
    }

    #[tokio::test]
    async fn certificado_fixado_aceita_ip_diferente_do_san() {
        let dir = std::env::temp_dir().join(format!(
            "cobaltdeck-agent-tls-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let cert = dir.join("cert.pem");
        let key = dir.join("key.pem");
        let generated = tokio::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                key.to_str().unwrap(),
                "-out",
                cert.to_str().unwrap(),
                "-days",
                "1",
                "-subj",
                "/CN=master.invalid",
                "-addext",
                "subjectAltName=DNS:master.invalid",
            ])
            .stdin(std::process::Stdio::null())
            .output()
            .await;
        let Ok(generated) = generated else {
            let _ = std::fs::remove_dir_all(&dir);
            return; // openssl CLI ausente: não torna o teste obrigatório
        };
        assert!(
            generated.status.success(),
            "falha ao gerar certificado de teste: {}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let mut child = tokio::process::Command::new("openssl")
            .args([
                "s_server",
                "-quiet",
                "-accept",
                &format!("127.0.0.1:{port}"),
                "-cert",
                cert.to_str().unwrap(),
                "-key",
                key.to_str().unwrap(),
                "-www",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut ready = false;
        for _ in 0..40 {
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok()
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(ready, "servidor TLS de teste não iniciou");
        let pem = std::fs::read(&cert).unwrap();
        let fingerprint = certificate_fingerprint(&pem).unwrap();
        let url = format!("https://127.0.0.1:{port}/");
        let pinned =
            build_http_client(Some(cert.to_str().unwrap()), Some(&fingerprint)).unwrap();
        let response = pinned.get(&url).send().await;
        assert!(
            response.is_ok(),
            "certificado fixado por fingerprint deve aceitar IP fora do SAN: {:?}",
            response.err()
        );
        let unpinned = build_http_client(Some(cert.to_str().unwrap()), None).unwrap();
        let response = unpinned.get(&url).send().await;
        assert!(
            response.is_err(),
            "sem fingerprint, o hostname precisa continuar sendo validado"
        );
        let different_certificate = openssl::x509::X509::from_pem(&pem).unwrap();
        let verifier = PinnedMaster {
            der: different_certificate.to_der().unwrap(),
            certificate: different_certificate,
            #[allow(deprecated)]
            algorithms: rustls::crypto::ring::default_provider().signature_verification_algorithms,
        };
        assert!(verifier.verify_server_cert(
            &CertificateDer::from(b"different certificate".to_vec()),
            &[], &ServerName::try_from("master.invalid").unwrap(), &[], UnixTime::now(),
        ).is_err());
        let _ = child.kill().await;
        let _ = child.wait().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
