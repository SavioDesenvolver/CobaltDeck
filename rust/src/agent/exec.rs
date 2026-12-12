//! Execução local de operações tipadas no Agent.
//!
//! O Agent nunca aceita comandos arbitrários: só `docker.*` com ID de container
//! validado. O socket Docker permanece local; nada é exposto pela rede.

use std::path::Path;

use crate::agent_protocol::{AgentOperation, AgentOperationResult, AgentWorkloads};
use crate::docker;

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn socket() -> String {
    std::env::var("PANEL_AGENT_DOCKER_SOCKET")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "/var/run/docker.sock".into())
}

fn docker_disabled() -> bool {
    std::env::var("PANEL_AGENT_DOCKER")
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"))
        .unwrap_or(false)
}

pub async fn collect_workloads() -> AgentWorkloads {
    if docker_disabled() {
        return AgentWorkloads::default();
    }
    let socket = socket();
    if !Path::new(&socket).exists() {
        return AgentWorkloads::default();
    }
    match docker::list_containers(&socket).await {
        Ok(list) => {
            let containers = list
                .iter()
                .map(|container| {
                    let mut value = serde_json::to_value(container)
                        .unwrap_or_else(|_| serde_json::json!({}));
                    if let Some(object) = value.as_object_mut() {
                        object.insert(
                            "id".into(),
                            serde_json::json!(format!("docker:{}", container.id)),
                        );
                        object.insert("external_id".into(), serde_json::json!(container.id));
                        object.insert("kind".into(), serde_json::json!("container"));
                        object.insert("runtime".into(), serde_json::json!("docker"));
                    }
                    value
                })
                .collect();
            AgentWorkloads {
                docker_available: true,
                error: None,
                containers,
                collected_at: Some(now_secs()),
            }
        }
        Err(error) => AgentWorkloads {
            docker_available: false,
            error: Some(error.chars().take(300).collect()),
            containers: Vec::new(),
            collected_at: Some(now_secs()),
        },
    }
}

pub async fn execute(operation: &AgentOperation) -> AgentOperationResult {
    let result = async {
        if operation.runtime != "docker" {
            return Err(format!(
                "runtime {} não é executado pelo Agent nesta versão.",
                operation.runtime
            ));
        }
        if docker_disabled() {
            return Err("Docker desabilitado no Agent por PANEL_AGENT_DOCKER.".into());
        }
        docker::action(&socket(), &operation.workload_id, &operation.action).await
    }
    .await;
    AgentOperationResult {
        id: operation.id.clone(),
        ok: result.is_ok(),
        detail: match result {
            Ok(()) => format!("{} concluída no container {}", operation.action, operation.workload_id),
            Err(error) => error.chars().take(480).collect(),
        },
        finished_at: now_secs(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recusa_runtime_nao_suportado_sem_executar_nada() {
        let operation = AgentOperation {
            id: "op_teste".into(),
            kind: "vm".into(),
            runtime: "proxmox".into(),
            workload_id: "100".into(),
            action: "reboot".into(),
            node: None,
            issued_at: 1,
        };
        let result = execute(&operation).await;
        assert!(!result.ok);
        assert!(result.detail.contains("não é executado"));
        assert_eq!(result.id, "op_teste");
    }

    #[tokio::test]
    async fn recusa_acao_docker_fora_da_lista() {
        let operation = AgentOperation {
            id: "op_teste2".into(),
            kind: "container".into(),
            runtime: "docker".into(),
            workload_id: "abc".into(),
            action: "exec".into(),
            node: None,
            issued_at: 1,
        };
        let result = execute(&operation).await;
        assert!(!result.ok);
    }
}
