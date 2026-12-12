//! Conector Docker Engine API por socket Unix.
//!
//! O socket nunca é exposto por HTTP e nenhuma rota aceita comandos
//! arbitrários: o caminho é validado, as operações são tipadas e o corpo de
//! resposta é limitado. O mesmo módulo é usado pelo Master (Node local) e pelo
//! Agent (Node remoto, via fila de operações), sem depender de `bollard`.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_LOG_BYTES: usize = 256 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Port {
    pub private: u16,
    #[serde(default)]
    pub public: Option<u16>,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub ip: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    pub state: String,
    pub status: String,
    pub created: i64,
    #[serde(default)]
    pub ports: Vec<Port>,
    #[serde(default)]
    pub networks: Vec<String>,
    #[serde(default)]
    pub cpu_pct: Option<f64>,
    #[serde(default)]
    pub mem_used: Option<u64>,
    #[serde(default)]
    pub mem_limit: Option<u64>,
    #[serde(default)]
    pub mounts: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct DockerResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

impl DockerResponse {
    pub fn json(&self) -> Result<Value, String> {
        serde_json::from_slice(&self.body)
            .map_err(|_| format!("Docker respondeu HTTP {} sem JSON válido", self.status))
    }
}

pub fn validate_socket(path: &str) -> Result<&str, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.len() > 512 || !trimmed.starts_with('/') {
        return Err("socket Docker deve ser um caminho absoluto.".into());
    }
    if trimmed.chars().any(char::is_control) || trimmed.split('/').any(|part| part == "..") {
        return Err("socket Docker inválido.".into());
    }
    Ok(trimmed)
}

/// Referência de container aceita pela API: ID hexadecimal, nome ou prefixo de
/// ID. Rejeita `/`, `..` e caracteres de controle para impedir path injection.
pub fn validate_container_ref(value: &str) -> Result<&str, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err("container inválido.".into());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err("container inválido.".into());
    }
    if trimmed == "." || trimmed == ".." {
        return Err("container inválido.".into());
    }
    Ok(trimmed)
}

pub async fn request(socket: &str, method: &str, path: &str, body: Option<&Value>) -> Result<DockerResponse, String> {
    let socket = validate_socket(socket)?;
    if !path.starts_with('/') || path.contains(char::is_control) || path.contains('\r') || path.contains('\n') {
        return Err("caminho de API Docker inválido.".into());
    }
    if !matches!(method, "GET" | "POST" | "DELETE" | "HEAD") {
        return Err("método Docker inválido.".into());
    }
    let payload = match body {
        Some(value) => serde_json::to_vec(value).map_err(|exc| exc.to_string())?,
        None => Vec::new(),
    };
    if payload.len() > 64 * 1024 {
        return Err("corpo de requisição Docker grande demais.".into());
    }
    let mut stream = tokio::time::timeout(DEFAULT_TIMEOUT, UnixStream::connect(Path::new(socket)))
        .await
        .map_err(|_| format!("timeout ao conectar no socket Docker {socket}"))?
        .map_err(|exc| format!("não foi possível conectar no socket Docker {socket}: {exc}"))?;
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: docker\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    tokio::time::timeout(DEFAULT_TIMEOUT, async {
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|exc| exc.to_string())?;
        stream.write_all(&payload).await.map_err(|exc| exc.to_string())?;
        stream.flush().await.map_err(|exc| exc.to_string())
    })
    .await
    .map_err(|_| "timeout ao enviar requisição ao Docker".to_string())??;

    let mut raw = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    tokio::time::timeout(DEFAULT_TIMEOUT, async {
        loop {
            let read = stream.read(&mut chunk).await.map_err(|exc| exc.to_string())?;
            if read == 0 {
                break;
            }
            if raw.len() + read > MAX_RESPONSE_BYTES {
                return Err("resposta do Docker excede o limite de 512 KiB.".to_string());
            }
            raw.extend_from_slice(&chunk[..read]);
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| "timeout ao ler resposta do Docker".to_string())??;

    parse_http_response(&raw)
}

fn parse_http_response(raw: &[u8]) -> Result<DockerResponse, String> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("resposta Docker sem cabeçalhos completos")?;
    let headers = std::str::from_utf8(&raw[..split]).map_err(|_| "cabeçalhos Docker inválidos")?;
    let mut lines = headers.split("\r\n");
    let status_line = lines.next().ok_or("status Docker ausente")?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or("status Docker inválido")?;
    let mut chunked = false;
    let mut length = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim();
            if name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
            if name == "content-length" {
                length = value.parse::<usize>().ok();
            }
        }
    }
    let body = &raw[split + 4..];
    let body = if chunked {
        decode_chunked(body)?
    } else if let Some(length) = length {
        body[..body.len().min(length)].to_vec()
    } else {
        body.to_vec()
    };
    Ok(DockerResponse {
        status,
        body: body[..body.len().min(MAX_RESPONSE_BYTES)].to_vec(),
    })
}

fn decode_chunked(mut body: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or("chunked Docker truncado")?;
        let line = std::str::from_utf8(&body[..line_end]).map_err(|_| "chunk Docker inválido")?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| "tamanho de chunk inválido")?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if body.len() < size + 2 {
            return Err("chunked Docker truncado".into());
        }
        out.extend_from_slice(&body[..size]);
        if out.len() > MAX_RESPONSE_BYTES {
            return Err("resposta chunked do Docker excede o limite.".into());
        }
        body = &body[size + 2..];
    }
}

/// Docker usa um stream multiplexado de 8 bytes por frame para logs.
fn demux_stream(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut index = 0usize;
    while index + 8 <= raw.len() {
        let size = u32::from_be_bytes([raw[index + 4], raw[index + 5], raw[index + 6], raw[index + 7]])
            as usize;
        if size > raw.len() - index - 8 {
            // Não parece multiplexado; devolve o corpo cru.
            return raw.to_vec();
        }
        out.extend_from_slice(&raw[index + 8..index + 8 + size]);
        index += 8 + size;
        if out.len() > MAX_LOG_BYTES {
            break;
        }
    }
    if index == 0 {
        raw.to_vec()
    } else {
        out
    }
}

pub async fn list_containers(socket: &str) -> Result<Vec<Container>, String> {
    let response = request(socket, "GET", "/containers/json?all=1", None).await?;
    if response.status != 200 {
        return Err(docker_error(&response));
    }
    let value = response.json()?;
    parse_container_list(&value)
}

pub fn parse_container_list(value: &Value) -> Result<Vec<Container>, String> {
    let items = value
        .as_array()
        .ok_or("Docker /containers/json não retornou uma lista")?;
    let mut out = Vec::new();
    for item in items {
        let Some(id) = item.get("Id").and_then(Value::as_str) else {
            continue;
        };
        let name = item
            .get("Names")
            .and_then(Value::as_array)
            .and_then(|names| names.first())
            .and_then(Value::as_str)
            .unwrap_or(id)
            .trim_start_matches('/')
            .to_string();
        let mut ports = Vec::new();
        if let Some(list) = item.get("Ports").and_then(Value::as_array) {
            for port in list {
                ports.push(Port {
                    private: port
                        .get("PrivatePort")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u16,
                    public: port.get("PublicPort").and_then(Value::as_u64).map(|v| v as u16),
                    kind: port
                        .get("Type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    ip: port
                        .get("IP")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string),
                });
            }
        }
        let networks = item
            .get("NetworkSettings")
            .and_then(|settings| settings.get("Networks"))
            .and_then(Value::as_object)
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default();
        out.push(Container {
            id: id.to_string(),
            name,
            image: item
                .get("Image")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            state: item
                .get("State")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
            status: item
                .get("Status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            created: item.get("Created").and_then(Value::as_i64).unwrap_or(0),
            ports,
            networks,
            cpu_pct: None,
            mem_used: None,
            mem_limit: None,
            mounts: Vec::new(),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Estatísticas de CPU/memória quando disponíveis; falhas não impedem a
/// listagem principal.
pub async fn stats(socket: &str, reference: &str) -> Result<(Option<f64>, Option<u64>, Option<u64>), String> {
    let reference = validate_container_ref(reference)?;
    let response = request(
        socket,
        "GET",
        &format!("/containers/{reference}/stats?stream=false"),
        None,
    )
    .await?;
    if response.status != 200 {
        return Err(docker_error(&response));
    }
    let value = response.json()?;
    Ok(parse_stats(&value))
}

pub fn parse_stats(value: &Value) -> (Option<f64>, Option<u64>, Option<u64>) {
    let cpu = value.get("cpu_stats");
    let pre = value.get("precpu_stats");
    let cpu_total = cpu
        .and_then(|v| v.pointer("/cpu_usage/total_usage"))
        .and_then(Value::as_u64);
    let pre_total = pre
        .and_then(|v| v.pointer("/cpu_usage/total_usage"))
        .and_then(Value::as_u64);
    let system = cpu
        .and_then(|v| v.get("system_cpu_usage"))
        .and_then(Value::as_u64);
    let pre_system = pre
        .and_then(|v| v.get("system_cpu_usage"))
        .and_then(Value::as_u64);
    let online = cpu
        .and_then(|v| v.get("online_cpus"))
        .and_then(Value::as_u64)
        .filter(|v| *v > 0)
        .unwrap_or(1);
    let cpu_pct = match (cpu_total, pre_total, system, pre_system) {
        (Some(total), Some(pre_total), Some(system), Some(pre_system)) => {
            let cpu_delta = total.saturating_sub(pre_total) as f64;
            let system_delta = system.saturating_sub(pre_system) as f64;
            if cpu_delta > 0.0 && system_delta > 0.0 {
                Some((cpu_delta / system_delta * online as f64 * 100.0 * 10.0).round() / 10.0)
            } else {
                None
            }
        }
        _ => None,
    };
    let memory = value.get("memory_stats");
    let used = memory.and_then(|v| v.get("usage")).and_then(Value::as_u64);
    let cache = memory
        .and_then(|v| v.get("stats"))
        .and_then(|v| v.get("cache"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let limit = memory.and_then(|v| v.get("limit")).and_then(Value::as_u64);
    let used = used.map(|value| value.saturating_sub(cache));
    (cpu_pct, used, limit)
}

pub async fn logs(socket: &str, reference: &str, tail: usize) -> Result<String, String> {
    let reference = validate_container_ref(reference)?;
    let tail = tail.clamp(1, 1000);
    let response = request(
        socket,
        "GET",
        &format!("/containers/{reference}/logs?stdout=1&stderr=1&timestamps=0&tail={tail}"),
        None,
    )
    .await?;
    if response.status != 200 {
        return Err(docker_error(&response));
    }
    let raw = demux_stream(&response.body);
    let text = String::from_utf8_lossy(&raw[..raw.len().min(MAX_LOG_BYTES)]).to_string();
    Ok(text)
}

pub async fn action(socket: &str, reference: &str, action: &str) -> Result<(), String> {
    let reference = validate_container_ref(reference)?;
    if !matches!(action, "start" | "stop" | "restart" | "pause" | "unpause") {
        return Err("operação Docker não permitida.".into());
    }
    let response = request(
        socket,
        "POST",
        &format!("/containers/{reference}/{action}"),
        None,
    )
    .await?;
    if !(200..300).contains(&response.status) && response.status != 304 {
        return Err(docker_error(&response));
    }
    Ok(())
}

pub async fn list_volumes(socket: &str) -> Result<Value, String> {
    let response = request(socket, "GET", "/volumes", None).await?;
    if response.status != 200 {
        return Err(docker_error(&response));
    }
    response.json()
}

pub async fn list_networks(socket: &str) -> Result<Value, String> {
    let response = request(socket, "GET", "/networks", None).await?;
    if response.status != 200 {
        return Err(docker_error(&response));
    }
    response.json()
}

fn docker_error(response: &DockerResponse) -> String {
    let message = response
        .json()
        .ok()
        .and_then(|value| value.get("message").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| String::from_utf8_lossy(&response.body).chars().take(300).collect());
    format!("Docker HTTP {}: {message}", response.status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn valida_referencias_contra_path_injection() {
        assert!(validate_container_ref("abc123").is_ok());
        assert!(validate_container_ref("meu_container-1").is_ok());
        assert!(validate_container_ref("../etc/passwd").is_err());
        assert!(validate_container_ref("a/b").is_err());
        assert!(validate_container_ref("a b").is_err());
        assert!(validate_container_ref("").is_err());
        assert!(validate_socket("/var/run/docker.sock").is_ok());
        assert!(validate_socket("docker.sock").is_err());
        assert!(validate_socket("/var/run/../etc/passwd").is_err());
    }

    #[test]
    fn decodifica_chunked_e_respostas_com_content_length() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3\r\n:1}\r\n0\r\n\r\n";
        let response = parse_http_response(raw).unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"{\"a\":1}".to_vec());
        let raw = b"HTTP/1.1 404 Not Found\r\nContent-Length: 7\r\n\r\n{\"x\":1}";
        let response = parse_http_response(raw).unwrap();
        assert_eq!(response.status, 404);
        assert_eq!(response.body, b"{\"x\":1}".to_vec());
    }

    #[test]
    fn lista_containers_ignora_campos_ausentes() {
        let fixture = json!([
            {
                "Id": "abc",
                "Names": ["/web"],
                "Image": "nginx:latest",
                "State": "running",
                "Status": "Up 2 hours",
                "Created": 1700000000,
                "Ports": [{"PrivatePort": 80, "PublicPort": 8080, "Type": "tcp", "IP": "0.0.0.0"}],
                "NetworkSettings": {"Networks": {"bridge": {}}}
            },
            {"Id": "def"}
        ]);
        let list = parse_container_list(&fixture).unwrap();
        assert_eq!(list.len(), 2);
        let web = list.iter().find(|item| item.name == "web").unwrap();
        assert_eq!(web.ports[0].public, Some(8080));
        assert_eq!(web.networks, vec!["bridge"]);
        assert_eq!(
            list.iter().find(|item| item.name == "def").unwrap().state,
            "unknown"
        );
    }

    #[test]
    fn calcula_cpu_e_memoria_do_stats() {
        let fixture = json!({
            "cpu_stats": {"cpu_usage": {"total_usage": 300}, "system_cpu_usage": 3000, "online_cpus": 2},
            "precpu_stats": {"cpu_usage": {"total_usage": 100}, "system_cpu_usage": 1000},
            "memory_stats": {"usage": 1000, "limit": 4000, "stats": {"cache": 200}}
        });
        let (cpu, used, limit) = parse_stats(&fixture);
        assert_eq!(cpu, Some(20.0));
        assert_eq!(used, Some(800));
        assert_eq!(limit, Some(4000));
    }

    #[test]
    fn demux_remove_cabecalhos_do_stream() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 5]);
        raw.extend_from_slice(b"hello");
        raw.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 3]);
        raw.extend_from_slice(b"err");
        assert_eq!(demux_stream(&raw), b"helloerr".to_vec());
        assert_eq!(demux_stream(b"texto cru"), b"texto cru".to_vec());
    }
}
