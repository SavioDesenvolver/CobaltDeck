//! Contrato tipado Master ↔ Agent (Fase 2).
//!
//! Este arquivo não depende de outros módulos do crate para ser compartilhado
//! pelo binário `cobaltdeck-agent` sem puxar o servidor inteiro.

use serde::{Deserialize, Serialize};

pub const AGENT_PROTOCOL_VERSION: u32 = 1;
pub const ENROLLMENT_TTL_SECS: i64 = 15 * 60;
pub const MAX_DISKS: usize = 256;
pub const MAX_CAPABILITIES: usize = 32;
pub const MAX_WORKLOADS: usize = 256;
pub const MAX_OPERATIONS: usize = 32;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnrollmentRequest {
    pub node_id: String,
    pub token: String,
    pub agent_version: String,
    pub protocol_version: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnrollmentResponse {
    pub node_id: String,
    pub agent_token: String,
    pub poll_secs: u64,
    pub protocol_version: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AgentSystemInfo {
    pub hostname: String,
    pub os_name: String,
    pub os_version: String,
    pub kernel: String,
    pub arch: String,
    pub cpu_model: String,
    pub cpu_cores: u32,
    pub cpu_threads: u32,
    pub boot_time: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiskMetric {
    pub name: String,
    pub mount_point: String,
    pub fs_type: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub removable: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NodeMetrics {
    pub cpu_pct: f64,
    pub ram_used: u64,
    pub ram_total: u64,
    pub swap_used: u64,
    pub swap_total: u64,
    pub load: [f64; 3],
    pub uptime_secs: u64,
    pub net_up_bps: u64,
    pub net_down_bps: u64,
    pub disks: Vec<DiskMetric>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AgentWorkloads {
    #[serde(default)]
    pub docker_available: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub containers: Vec<serde_json::Value>,
    #[serde(default)]
    pub collected_at: Option<i64>,
}

/// Operação tipada consumida pelo binário `cobaltdeck-agent`; o binário do
/// Master apenas enfileira JSON, por isso o tipo não é construído aqui.
#[allow(dead_code)]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentOperation {
    pub id: String,
    pub kind: String,
    pub runtime: String,
    pub workload_id: String,
    pub action: String,
    #[serde(default)]
    pub node: Option<String>,
    pub issued_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentOperationResult {
    pub id: String,
    pub ok: bool,
    pub detail: String,
    pub finished_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentSnapshot {
    pub protocol_version: u32,
    pub node_id: String,
    pub agent_version: String,
    pub sent_at: i64,
    pub capabilities: Vec<String>,
    pub system: AgentSystemInfo,
    pub metrics: NodeMetrics,
    #[serde(default)]
    pub workloads: AgentWorkloads,
    #[serde(default)]
    pub operation_results: Vec<AgentOperationResult>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MetricPoint {
    pub received_at: i64,
    pub sent_at: i64,
    pub system: AgentSystemInfo,
    pub metrics: NodeMetrics,
}

impl AgentSnapshot {
    /// Dados do Agent são não confiáveis até passar por estas regras.
    pub fn validate(&self, now: i64) -> Result<(), String> {
        if self.protocol_version != AGENT_PROTOCOL_VERSION {
            return Err(format!(
                "Protocolo do Agent incompatível: Master aceita somente a versão {AGENT_PROTOCOL_VERSION}."
            ));
        }
        validate_id(&self.node_id)?;
        validate_text("agent_version", &self.agent_version, 64)?;
        if self.sent_at <= 0 || self.sent_at > now + 300 {
            return Err("sent_at inválido ou muito distante do relógio do Master.".into());
        }
        if self.capabilities.len() > MAX_CAPABILITIES {
            return Err("capabilities excede o limite de 32 itens.".into());
        }
        for capability in &self.capabilities {
            if capability.is_empty()
                || capability.len() > 32
                || !capability
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            {
                return Err("capabilities contém um identificador inválido.".into());
            }
        }
        validate_text("system.hostname", &self.system.hostname, 128)?;
        validate_text("system.os_name", &self.system.os_name, 128)?;
        validate_text("system.os_version", &self.system.os_version, 128)?;
        validate_text("system.kernel", &self.system.kernel, 128)?;
        validate_text("system.arch", &self.system.arch, 32)?;
        validate_text("system.cpu_model", &self.system.cpu_model, 256)?;
        if !self.metrics.cpu_pct.is_finite()
            || !(0.0..=100.0).contains(&self.metrics.cpu_pct)
            || self.metrics.load.iter().any(|v| !v.is_finite() || *v < 0.0)
        {
            return Err("Métricas de CPU/load inválidas.".into());
        }
        if self.metrics.ram_total > 0 && self.metrics.ram_used > self.metrics.ram_total {
            return Err("ram_used não pode ser maior que ram_total.".into());
        }
        if self.metrics.swap_total > 0 && self.metrics.swap_used > self.metrics.swap_total {
            return Err("swap_used não pode ser maior que swap_total.".into());
        }
        if self.metrics.disks.len() > MAX_DISKS {
            return Err("disks excede o limite de 256 itens.".into());
        }
        for disk in &self.metrics.disks {
            validate_text("disks.name", &disk.name, 128)?;
            validate_text("disks.mount_point", &disk.mount_point, 512)?;
            validate_text("disks.fs_type", &disk.fs_type, 64)?;
            if disk.used_bytes > disk.total_bytes || disk.available_bytes > disk.total_bytes {
                return Err("Capacidade de disco inválida.".into());
            }
        }
        if let Some(error) = &self.workloads.error {
            validate_text("workloads.error", error, 300)?;
        }
        if self.workloads.containers.len() > MAX_WORKLOADS {
            return Err("workloads.containers excede o limite de 256 itens.".into());
        }
        for container in &self.workloads.containers {
            let id = container
                .get("external_id")
                .and_then(serde_json::Value::as_str)
                .ok_or("workloads.containers contém item sem external_id.")?;
            validate_text("workloads.containers.external_id", id, 128)?;
            let name = container
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            validate_text("workloads.containers.name", name, 128)?;
        }
        if self.operation_results.len() > MAX_OPERATIONS {
            return Err("operation_results excede o limite de 32 itens.".into());
        }
        for result in &self.operation_results {
            validate_text("operation_results.id", &result.id, 64)?;
            validate_text("operation_results.detail", &result.detail, 500)?;
        }
        Ok(())
    }
}

fn validate_id(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return Err("node_id inválido.".into());
    }
    Ok(())
}

fn validate_text(field: &str, value: &str, max: usize) -> Result<(), String> {
    if value.chars().count() > max || value.chars().any(char::is_control) {
        return Err(format!(
            "{field} excede o limite ou contém caracteres inválidos."
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn snapshot_valido() -> AgentSnapshot {
        AgentSnapshot {
            protocol_version: AGENT_PROTOCOL_VERSION,
            node_id: "nd_teste".into(),
            agent_version: "2.1.0".into(),
            sent_at: 1_000_000,
            capabilities: vec!["monitor".into(), "storage".into()],
            system: AgentSystemInfo {
                hostname: "node-02".into(),
                os_name: "Debian".into(),
                cpu_threads: 8,
                ..AgentSystemInfo::default()
            },
            metrics: NodeMetrics {
                cpu_pct: 25.5,
                ram_used: 4_000,
                ram_total: 16_000,
                swap_used: 0,
                swap_total: 0,
                load: [0.2, 0.3, 0.4],
                uptime_secs: 1000,
                net_up_bps: 100,
                net_down_bps: 200,
                disks: vec![DiskMetric {
                    name: "sda1".into(),
                    mount_point: "/".into(),
                    fs_type: "ext4".into(),
                    total_bytes: 1000,
                    used_bytes: 400,
                    available_bytes: 600,
                    removable: false,
                }],
            },
            workloads: AgentWorkloads::default(),
            operation_results: Vec::new(),
        }
    }

    #[test]
    fn snapshot_valido_e_limitado() {
        let valid = snapshot_valido();
        assert!(valid.validate(1_000_000).is_ok());
        let mut future = snapshot_valido();
        future.sent_at = 1_001_000;
        assert!(future.validate(1_000_000).is_err());
        let mut memory = snapshot_valido();
        memory.metrics.ram_used = 20_000;
        assert!(memory.validate(1_000_000).is_err());
        let mut version = snapshot_valido();
        version.protocol_version = 99;
        assert!(version.validate(1_000_000).is_err());
    }

    #[test]
    fn rejeita_nan_e_listas_excessivas() {
        let mut nan = snapshot_valido();
        nan.metrics.cpu_pct = f64::NAN;
        assert!(nan.validate(1_000_000).is_err());
        let mut disks = snapshot_valido();
        disks.metrics.disks = (0..=MAX_DISKS)
            .map(|_| disks.metrics.disks[0].clone())
            .collect();
        assert!(disks.validate(1_000_000).is_err());
    }
}
