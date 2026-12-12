//! Conector Proxmox VE via API HTTPS oficial.
//!
//! Credencial de escopo mínimo: token de API (`user@realm!tokenid`). O segredo
//! é decifrado somente em memória no momento da chamada. Nenhuma URL é montada
//! a partir de dados não validados do usuário.

use std::time::Duration;

use reqwest::Client;
use serde_json::{json, Value};

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(12);
const MAX_CLUSTER_NODES: usize = 32;

#[derive(Clone)]
pub struct ProxmoxClient {
    base: String,
    token_id: String,
    secret: String,
    client: Client,
}

impl ProxmoxClient {
    pub fn new(
        base: &str,
        token_id: &str,
        secret: &str,
        ca_cert: Option<&str>,
    ) -> Result<Self, String> {
        let base = base.trim_end_matches('/').to_string();
        let url = reqwest::Url::parse(&base).map_err(|_| "URL do Proxmox inválida.".to_string())?;
        if url.scheme() != "https" {
            return Err("Proxmox exige HTTPS.".into());
        }
        if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
            return Err("URL do Proxmox não pode ter path, query ou fragmento.".into());
        }
        if token_id.trim().is_empty() || secret.is_empty() {
            return Err("Credencial do Proxmox ausente.".into());
        }
        let mut builder = Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .timeout(TIMEOUT)
            // Evita enviar o token de API a outro host/URL por redirecionamento.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(format!("cobaltdeck/{}", env!("CARGO_PKG_VERSION")));
        if let Some(pem) = ca_cert {
            let certificate = reqwest::Certificate::from_pem(pem.as_bytes())
                .map_err(|exc| format!("CA do Proxmox inválida: {exc}"))?;
            builder = builder.add_root_certificate(certificate);
        }
        let client = builder
            .build()
            .map_err(|exc| format!("não foi possível criar o cliente Proxmox: {exc}"))?;
        Ok(Self {
            base,
            token_id: token_id.trim().to_string(),
            secret: secret.to_string(),
            client,
        })
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        self.call("GET", path).await
    }

    async fn call(&self, method: &str, path: &str) -> Result<Value, String> {
        let url = format!("{}{}", self.base, path);
        let request = match method {
            "GET" => self.client.get(url),
            "POST" => self.client.post(url),
            _ => return Err("método Proxmox inválido.".into()),
        }
        .header(
            "Authorization",
            format!("PVEAPIToken={}={}", self.token_id, self.secret),
        );
        let response = request.send().await.map_err(request_error)?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(|exc| exc.to_string())?;
        if bytes.len() > MAX_BODY_BYTES {
            return Err("Resposta do Proxmox excede 2 MiB.".into());
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
            if status.as_u16() == 401 || status.as_u16() == 403 {
                "Proxmox recusou a credencial do token de API.".to_string()
            } else {
                format!("Proxmox respondeu HTTP {status} sem JSON válido.")
            }
        })?;
        if !status.is_success() {
            let message = value
                .get("errors")
                .map(|errors| errors.to_string())
                .or_else(|| value.get("message").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| format!("HTTP {status}"));
            return Err(format!("Proxmox: {message}"));
        }
        Ok(value)
    }

    /// Lista VMs QEMU, containers LXC, storage e tarefas recentes de todos os
    /// nós do cluster (máximo defensivo de 32 nós).
    pub async fn inventory(&self) -> Result<Value, String> {
        let nodes_value = self.get("/api2/json/nodes").await?;
        let nodes = nodes_value
            .get("data")
            .and_then(Value::as_array)
            .ok_or("Proxmox /nodes não retornou uma lista")?;
        let mut vms = Vec::new();
        let mut lxc = Vec::new();
        let mut storage = Vec::new();
        let mut tasks = Vec::new();
        let mut seen = 0usize;
        for node in nodes.iter().take(MAX_CLUSTER_NODES) {
            let Some(name) = node.get("node").and_then(Value::as_str) else {
                continue;
            };
            if !valid_node_name(name) {
                continue;
            }
            seen += 1;
            if let Ok(value) = self
                .get(&format!("/api2/json/nodes/{name}/qemu"))
                .await
            {
                vms.extend(parse_workloads(&value, name, "vm"));
            }
            if let Ok(value) = self
                .get(&format!("/api2/json/nodes/{name}/lxc"))
                .await
            {
                lxc.extend(parse_workloads(&value, name, "lxc"));
            }
            if let Ok(value) = self
                .get(&format!("/api2/json/nodes/{name}/storage"))
                .await
            {
                if let Some(items) = value.get("data").and_then(Value::as_array) {
                    for item in items.iter().take(128) {
                        storage.push(json!({
                            "node": name,
                            "name": item.get("storage").cloned().unwrap_or(Value::Null),
                            "type": item.get("type").cloned().unwrap_or(Value::Null),
                            "status": item.get("status").cloned().unwrap_or(Value::Null),
                            "total": item.get("total").cloned().unwrap_or(Value::Null),
                            "used": item.get("used").cloned().unwrap_or(Value::Null),
                            "available": item.get("avail").cloned().unwrap_or(Value::Null),
                        }));
                    }
                }
            }
            if let Ok(value) = self
                .get(&format!("/api2/json/nodes/{name}/tasks?limit=20"))
                .await
            {
                if let Some(items) = value.get("data").and_then(Value::as_array) {
                    for item in items.iter().take(20) {
                        tasks.push(json!({
                            "node": name,
                            "upid": item.get("upid").cloned().unwrap_or(Value::Null),
                            "type": item.get("type").cloned().unwrap_or(Value::Null),
                            "status": item.get("status").cloned().unwrap_or(Value::Null),
                            "starttime": item.get("starttime").cloned().unwrap_or(Value::Null),
                            "endtime": item.get("endtime").cloned().unwrap_or(Value::Null),
                        }));
                    }
                }
            }
        }
        tasks.sort_by(|a, b| {
            b.get("starttime")
                .and_then(Value::as_i64)
                .cmp(&a.get("starttime").and_then(Value::as_i64))
        });
        Ok(json!({
            "cluster_nodes": seen,
            "vms": vms,
            "containers": lxc,
            "storage": storage,
            "tasks": tasks.into_iter().take(50).collect::<Vec<_>>(),
        }))
    }

    pub async fn lifecycle(
        &self,
        node: &str,
        kind: &str,
        vmid: u64,
        action: &str,
    ) -> Result<Value, String> {
        if !valid_node_name(node) {
            return Err("node do Proxmox inválido.".into());
        }
        if !matches!(kind, "qemu" | "lxc") {
            return Err("tipo de workload Proxmox inválido.".into());
        }
        if !matches!(action, "start" | "stop" | "shutdown" | "reboot") {
            return Err("operação Proxmox não permitida.".into());
        }
        if vmid == 0 || vmid > 999_999_999 {
            return Err("vmid inválido.".into());
        }
        self.call(
            "POST",
            &format!("/api2/json/nodes/{node}/{kind}/{vmid}/status/{action}"),
        )
        .await?;
        Ok(json!({ "ok": true, "task": "accepted" }))
    }
}

pub fn valid_node_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && name != "."
        && name != ".."
}

pub fn parse_workloads(value: &Value, node: &str, kind: &str) -> Vec<Value> {
    let Some(items) = value.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("vmid").and_then(Value::as_u64)?;
            let status = item
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let cpu = item.get("cpu").and_then(Value::as_f64);
            Some(json!({
                "id": format!("{kind}:{node}:{id}"),
                "external_id": id,
                "name": item.get("name").and_then(Value::as_str).unwrap_or(&format!("{id}")),
                "kind": kind,
                "node": node,
                "status": status,
                "cpu_pct": cpu.map(|value| (value * 1000.0).round() / 10.0),
                "mem_used": item.get("mem").and_then(Value::as_u64),
                "mem_total": item.get("maxmem").and_then(Value::as_u64),
                "disk_used": item.get("disk").and_then(Value::as_u64),
                "disk_total": item.get("maxdisk").and_then(Value::as_u64),
                "uptime_secs": item.get("uptime").and_then(Value::as_u64),
                "console": console_unavailable(),
            }))
        })
        .collect()
}

pub fn console_unavailable() -> Value {
    json!({
        "available": false,
        "protocol": null,
        "reason": "Console VNC/SPICE exige proxy seguro com token temporário; não está disponível nesta versão.",
    })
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
    fn parseia_vms_e_lxc_sem_inventar_campos() {
        let fixture = json!({
            "data": [
                {"vmid": 101, "name": "web", "status": "running", "cpu": 0.255, "mem": 1024, "maxmem": 4096, "disk": 10, "maxdisk": 100, "uptime": 99},
                {"vmid": 102}
            ]
        });
        let items = parse_workloads(&fixture, "pve1", "vm");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["id"], json!("vm:pve1:101"));
        assert_eq!(items[0]["cpu_pct"], json!(25.5));
        assert_eq!(items[1]["name"], json!("102"));
        assert_eq!(items[0]["console"]["available"], json!(false));
    }

    #[test]
    fn valida_nomes_e_acoes() {
        assert!(valid_node_name("pve-1"));
        assert!(!valid_node_name("../x"));
        assert!(!valid_node_name("a/b"));
        let client = ProxmoxClient::new("https://pve:8006", "user@pve!token", "segredo", None).unwrap();
        assert_eq!(client.token_id, "user@pve!token");
        assert!(ProxmoxClient::new("http://pve:8006", "u", "s", None).is_err());
        assert!(ProxmoxClient::new("https://pve:8006/path", "u", "s", None).is_err());
    }
}
