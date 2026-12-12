//! Power Management: IPMI (ipmitool), Redfish e Wake-on-LAN.
//!
//! Estado de energia é sempre separado do estado de rede. Operações forçadas
//! são tipadas e exigem confirmação na camada de rotas; segredos vão por
//! ambiente (IPMI) ou memória (Redfish), nunca por argumentos visíveis.

use std::time::Duration;

use reqwest::Client;
use serde_json::{json, Value};
use tokio::net::UdpSocket;
use tokio::process::Command;

const TIMEOUT: Duration = Duration::from_secs(12);
const MAX_OUTPUT_BYTES: usize = 256 * 1024;

pub fn magic_packet(mac: &str, secure_password: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let compact: String = mac.chars().filter(|c| *c != ':' && *c != '-').collect();
    if compact.len() != 12 || !compact.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("MAC inválido para Wake-on-LAN.".into());
    }
    let bytes: Vec<u8> = (0..12)
        .step_by(2)
        .map(|index| u8::from_str_radix(&compact[index..index + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "MAC inválido para Wake-on-LAN.".to_string())?;
    let mut packet = vec![0xFFu8; 6];
    for _ in 0..16 {
        packet.extend_from_slice(&bytes);
    }
    if let Some(password) = secure_password {
        if !matches!(password.len(), 4 | 6) {
            return Err("SecureOn exige senha de 4 ou 6 bytes.".into());
        }
        packet.extend_from_slice(password);
    }
    Ok(packet)
}

pub async fn send_wol(
    mac: &str,
    broadcast: &str,
    secure_password: Option<&[u8]>,
) -> Result<Value, String> {
    let packet = magic_packet(mac, secure_password)?;
    let target = broadcast
        .parse::<std::net::Ipv4Addr>()
        .map_err(|_| "broadcast do Wake-on-LAN inválido.".to_string())?;
    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|exc| format!("não foi possível abrir socket UDP: {exc}"))?;
    socket
        .set_broadcast(true)
        .map_err(|exc| format!("não foi possível habilitar broadcast: {exc}"))?;
    socket
        .send_to(&packet, (target, 9))
        .await
        .map_err(|exc| format!("não foi possível enviar o pacote WoL: {exc}"))?;
    Ok(json!({
        "ok": true,
        "method": "wol",
        "detail": format!("Magic packet enviado para {mac} via {target}:9. O sucesso depende de BIOS, NIC e rede permitirem Wake-on-LAN."),
    }))
}

pub fn validate_ipmi_host(host: &str) -> Result<&str, String> {
    let host = host.trim();
    if host.is_empty()
        || host.len() > 255
        || host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        || host.starts_with('-')
    {
        return Err("host IPMI inválido.".into());
    }
    Ok(host)
}

pub fn ipmi_args<'a>(
    host: &'a str,
    username: &'a str,
    interface: Option<&'a str>,
    action: &'a str,
) -> Result<Vec<&'a str>, String> {
    validate_ipmi_host(host)?;
    if username.trim().is_empty() || username.len() > 128 || username.chars().any(char::is_control) {
        return Err("usuário IPMI inválido.".into());
    }
    let interface = interface.unwrap_or("lanplus");
    if !matches!(interface, "lan" | "lanplus") {
        return Err("interface IPMI deve ser lan ou lanplus.".into());
    }
    let command = match action {
        "status" => "status",
        "on" => "on",
        "off" => "off",
        "shutdown" => "soft",
        "reboot" => "cycle",
        "reset" => "reset",
        _ => return Err("operação IPMI não permitida.".into()),
    };
    Ok(vec![
        "-I", interface, "-H", host, "-U", username, "-E", "chassis", "power", command,
    ])
}

async fn ipmi(
    host: &str,
    username: &str,
    password: &str,
    interface: Option<&str>,
    action: &str,
) -> Result<String, String> {
    let args = ipmi_args(host, username, interface, action)?;
    let mut command = Command::new("ipmitool");
    command.args(&args).env("IPMI_PASSWORD", password);
    let output = tokio::time::timeout(TIMEOUT, command.output())
        .await
        .map_err(|_| "timeout ao executar ipmitool.".to_string())?
        .map_err(|exc| {
            if exc.kind() == std::io::ErrorKind::NotFound {
                "IPMI indisponível: ipmitool não encontrado.".to_string()
            } else {
                format!("não foi possível executar ipmitool: {exc}")
            }
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    if stdout.len() + stderr.len() > MAX_OUTPUT_BYTES {
        return Err("saída do ipmitool excede o limite.".into());
    }
    if !output.status.success() {
        return Err(format!(
            "ipmitool falhou: {}",
            stderr.trim().chars().take(300).collect::<String>()
        ));
    }
    Ok(stdout)
}

pub fn parse_ipmi_power(output: &str) -> &'static str {
    let lower = output.to_ascii_lowercase();
    if lower.contains("power is on") {
        "on"
    } else if lower.contains("power is off") {
        "off"
    } else {
        "unknown"
    }
}

pub async fn ipmi_status(
    host: &str,
    username: &str,
    password: &str,
    interface: Option<&str>,
) -> Result<Value, String> {
    let output = ipmi(host, username, password, interface, "status").await?;
    Ok(json!({
        "power": parse_ipmi_power(&output),
        "method": "ipmi",
        "detail": output.trim().chars().take(300).collect::<String>(),
    }))
}

pub async fn ipmi_action(
    host: &str,
    username: &str,
    password: &str,
    interface: Option<&str>,
    action: &str,
) -> Result<Value, String> {
    let output = ipmi(host, username, password, interface, action).await?;
    Ok(json!({
        "ok": true,
        "method": "ipmi",
        "action": action,
        "detail": output.trim().chars().take(300).collect::<String>(),
    }))
}

#[derive(Clone)]
pub struct RedfishClient {
    base: String,
    username: String,
    password: String,
    client: Client,
}

impl RedfishClient {
    pub fn new(base: &str, username: &str, password: &str, ca_cert: Option<&str>) -> Result<Self, String> {
        let base = base.trim_end_matches('/').to_string();
        let url = reqwest::Url::parse(&base).map_err(|_| "URL do Redfish inválida.".to_string())?;
        if url.scheme() != "https" {
            return Err("Redfish exige HTTPS.".into());
        }
        if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
            return Err("URL do Redfish não pode ter path, query ou fragmento.".into());
        }
        if username.trim().is_empty() || password.is_empty() {
            return Err("Credencial do Redfish ausente.".into());
        }
        let mut builder = Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .timeout(TIMEOUT)
            // Credenciais Redfish não seguem redirecionamento para outro host.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(format!("cobaltdeck/{}", env!("CARGO_PKG_VERSION")));
        if let Some(pem) = ca_cert {
            let certificate = reqwest::Certificate::from_pem(pem.as_bytes())
                .map_err(|exc| format!("CA do Redfish inválida: {exc}"))?;
            builder = builder.add_root_certificate(certificate);
        }
        let client = builder
            .build()
            .map_err(|exc| format!("não foi possível criar o cliente Redfish: {exc}"))?;
        Ok(Self {
            base,
            username: username.trim().to_string(),
            password: password.to_string(),
            client,
        })
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        self.call("GET", path, None).await
    }

    async fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        if !valid_redfish_path(path) {
            return Err("path Redfish inválido.".into());
        }
        let url = format!("{}{}", self.base, path);
        let mut request = match method {
            "GET" => self.client.get(url),
            "POST" => self.client.post(url),
            _ => return Err("método Redfish inválido.".into()),
        }
        .basic_auth(&self.username, Some(&self.password));
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(request_error)?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(|exc| exc.to_string())?;
        if bytes.len() > MAX_OUTPUT_BYTES {
            return Err("Resposta do Redfish excede o limite.".into());
        }
        if bytes.is_empty() {
            return Ok(json!({ "status": status.as_u16() }));
        }
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| format!("Redfish respondeu HTTP {status} sem JSON válido."))?;
        if !status.is_success() {
            let message = value
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("falha não detalhada");
            return Err(format!("Redfish HTTP {status}: {message}"));
        }
        Ok(value)
    }

    async fn system(&self) -> Result<(String, Value), String> {
        let collection = self.get("/redfish/v1/Systems").await?;
        let member = collection
            .get("Members")
            .and_then(Value::as_array)
            .and_then(|members| members.first())
            .and_then(|member| member.get("@odata.id"))
            .and_then(Value::as_str)
            .ok_or("Redfish não retornou nenhum System.")?;
        let value = self.get(member).await?;
        Ok((member.to_string(), value))
    }

    pub async fn status(&self) -> Result<Value, String> {
        let (_, system) = self.system().await?;
        Ok(json!({
            "power": normalize_power(system.get("PowerState").and_then(Value::as_str)),
            "health": system.pointer("/Status/Health").cloned().unwrap_or(Value::Null),
            "manufacturer": system.get("Manufacturer").cloned().unwrap_or(Value::Null),
            "model": system.get("Model").cloned().unwrap_or(Value::Null),
            "method": "redfish",
        }))
    }

    pub async fn action(&self, action: &str) -> Result<Value, String> {
        let reset_type = match action {
            "on" => "On",
            "shutdown" => "GracefulShutdown",
            "reboot" => "GracefulRestart",
            "off" => "ForceOff",
            "reset" => "ForceRestart",
            _ => return Err("operação Redfish não permitida.".into()),
        };
        let (system_path, _) = self.system().await?;
        let path = format!("{system_path}/Actions/ComputerSystem.Reset");
        let value = self
            .call("POST", &path, Some(&json!({ "ResetType": reset_type })))
            .await?;
        Ok(json!({
            "ok": true,
            "method": "redfish",
            "action": action,
            "accepted": value.pointer("/status").cloned().unwrap_or(Value::Null),
        }))
    }
}

pub fn valid_redfish_path(path: &str) -> bool {
    path.starts_with("/redfish/")
        && !path.contains("..")
        && !path.chars().any(char::is_control)
        && !path.contains('?')
        && path.len() <= 1024
}

fn normalize_power(value: Option<&str>) -> &'static str {
    match value.unwrap_or("").to_ascii_lowercase().as_str() {
        "on" => "on",
        "off" => "off",
        _ => "unknown",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_packet_tem_102_bytes_ou_secureon() {
        let packet = magic_packet("AA:BB:CC:DD:EE:FF", None).unwrap();
        assert_eq!(packet.len(), 102);
        assert_eq!(&packet[..6], &[0xFF; 6]);
        assert_eq!(&packet[6..12], &[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        let secure = magic_packet("aa-bb-cc-dd-ee-ff", Some(&[1, 2, 3, 4])).unwrap();
        assert_eq!(secure.len(), 106);
        assert!(magic_packet("invalido", None).is_err());
        assert!(magic_packet("AA:BB:CC:DD:EE:FF", Some(&[1])).is_err());
    }

    #[test]
    fn ipmi_usa_ambiente_para_senha_e_acoes_tipadas() {
        let args = ipmi_args("10.0.0.5", "admin", Some("lanplus"), "reboot").unwrap();
        assert_eq!(args, vec!["-I", "lanplus", "-H", "10.0.0.5", "-U", "admin", "-E", "chassis", "power", "cycle"]);
        assert!(!args.contains(&"senha"));
        assert!(ipmi_args("-H", "admin", None, "on").is_err());
        assert!(ipmi_args("host", "admin", None, "shell").is_err());
        assert_eq!(parse_ipmi_power("Chassis Power is on"), "on");
        assert_eq!(parse_ipmi_power("Chassis Power is off"), "off");
        assert_eq!(parse_ipmi_power("?"), "unknown");
    }

    #[test]
    fn redfish_valida_path_e_tipos() {
        assert!(valid_redfish_path("/redfish/v1/Systems/1"));
        assert!(!valid_redfish_path("/redfish/../admin"));
        assert!(!valid_redfish_path("http://evil/redfish"));
        let client = RedfishClient::new("https://bmc:443", "admin", "senha", None).unwrap();
        assert_eq!(client.username, "admin");
        assert!(RedfishClient::new("http://bmc", "admin", "senha", None).is_err());
    }
}
