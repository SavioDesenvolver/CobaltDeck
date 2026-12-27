//! Persistência e regras do Data Center Mode.
//!
//! Usa `infrastructure.json`, separado de `settings.json`, com a mesma escrita
//! atômica dos demais arquivos do projeto. O Node `local` é sintético e nunca
//! entra no arquivo; Nodes remotos permanecem salvos mesmo com o modo OFF.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine as _;
use rand::RngCore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::metrics::Sample;
use crate::settings::atomic_write_json;

use super::model::{
    clean_address, clean_api_url, clean_broadcast, clean_host, clean_libvirt_uri, clean_mac,
    clean_name, clean_platform, clean_secret, clean_settings, clean_socket, local_node, node_json,
    node_status, now_secs, AgentInfo, ImportedNode, InfraError, Node, NodeConnections,
    ProvisionInfo, ProvisionedNodeSpec, StoreFile, LOCAL_NODE_ID, SCHEMA_VERSION,
};
use super::secrets;
use super::{docker, libvirt, power, proxmox};
use super::protocol::{
    AgentSnapshot, EnrollmentRequest, EnrollmentResponse, MetricPoint, AGENT_PROTOCOL_VERSION,
    ENROLLMENT_TTL_SECS,
};

const AUDIT_MAX_BYTES: u64 = 2 * 1024 * 1024;
const EVENTS_MAX_BYTES: u64 = 4 * 1024 * 1024;
const METRIC_POINTS_PER_NODE: usize = 360;
const MIN_INGEST_INTERVAL: Duration = Duration::from_secs(1);

pub struct Infrastructure {
    path: PathBuf,
    data_dir: PathBuf,
    audit_path: PathBuf,
    events_path: PathBuf,
    data: Mutex<StoreFile>,
    /// Histórico curto somente em memória no MVP; não cresce sem limite.
    metrics: Mutex<HashMap<String, VecDeque<MetricPoint>>>,
    ingest_times: Mutex<HashMap<String, Instant>>,
    agent_requests: Mutex<HashMap<String, Vec<Instant>>>,
    provisioning: Mutex<HashSet<String>>,
    /// Último inventário de containers/VMs recebido de cada Agent.
    workloads: Mutex<HashMap<String, Value>>,
    /// Fila de operações tipadas aguardando o próximo push do Agent.
    op_queue: Mutex<HashMap<String, VecDeque<Value>>>,
    /// Resultados das operações executadas pelo Agent, para auditoria/UI.
    op_results: Mutex<HashMap<String, VecDeque<Value>>>,
}

pub(super) struct ProvisionReservation<'a> {
    pending: &'a Mutex<HashSet<String>>,
    keys: Vec<String>,
}

impl Drop for ProvisionReservation<'_> {
    fn drop(&mut self) {
        let mut pending = self.pending.lock().unwrap();
        for key in &self.keys {
            pending.remove(key);
        }
    }
}

impl Infrastructure {
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("infrastructure.json");
        let audit_path = data_dir.join("infrastructure_audit.jsonl");
        let events_path = data_dir.join("infrastructure_events.jsonl");
        let mut data = StoreFile::default();
        match fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<StoreFile>(&raw) {
                Ok(parsed) => data = sanitize(parsed),
                Err(exc) => {
                    eprintln!("aviso: infrastructure.json inválido ({exc}); usando os padrões");
                    // Nunca descarta silenciosamente um arquivo que pode conter
                    // Nodes cadastrados. A cópia fica ao lado para recuperação.
                    let backup =
                        PathBuf::from(format!("{}.corrupt-{}", path.display(), now_secs()));
                    if let Err(copy_exc) = fs::copy(&path, &backup) {
                        eprintln!(
                            "aviso: não foi possível copiar o arquivo inválido para {}: {copy_exc}",
                            backup.display()
                        );
                    }
                }
            },
            Err(exc) if exc.kind() == std::io::ErrorKind::NotFound => {
                // Instalação nova: o modo nasce explicitamente desligado.
                if let Err(write_exc) = atomic_write_json(
                    &path,
                    &serde_json::to_value(&data).unwrap_or_else(|_| json!({})),
                ) {
                    eprintln!("aviso: não foi possível criar infrastructure.json: {write_exc}");
                }
            }
            Err(exc) => {
                eprintln!("aviso: não foi possível ler infrastructure.json: {exc}");
            }
        }
        Self {
            path,
            data_dir: data_dir.to_path_buf(),
            audit_path,
            events_path,
            data: Mutex::new(data),
            metrics: Mutex::new(HashMap::new()),
            ingest_times: Mutex::new(HashMap::new()),
            agent_requests: Mutex::new(HashMap::new()),
            provisioning: Mutex::new(HashSet::new()),
            workloads: Mutex::new(HashMap::new()),
            op_queue: Mutex::new(HashMap::new()),
            op_results: Mutex::new(HashMap::new()),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub(super) fn reserve_provision(
        &self,
        address: &str,
        id: Option<&str>,
    ) -> Result<ProvisionReservation<'_>, InfraError> {
        let mut keys = vec![format!("host:{}", address.to_ascii_lowercase())];
        if let Some(id) = id {
            keys.push(format!("node:{id}"));
        }
        let mut pending = self.provisioning.lock().unwrap();
        if keys.iter().any(|key| pending.contains(key)) {
            return Err(InfraError::Conflict("Já existe um provisionamento em andamento para este servidor.".into()));
        }
        pending.extend(keys.iter().cloned());
        Ok(ProvisionReservation { pending: &self.provisioning, keys })
    }

    fn save(&self, data: &StoreFile) -> Result<(), InfraError> {
        let value = serde_json::to_value(data).map_err(|exc| {
            InfraError::Io(format!(
                "não foi possível serializar a infraestrutura: {exc}"
            ))
        })?;
        atomic_write_json(&self.path, &value).map_err(|exc| {
            eprintln!("aviso: não foi possível salvar infrastructure.json: {exc}");
            InfraError::Io("Não foi possível salvar a configuração de infraestrutura.".into())
        })
    }

    fn config_value(data: &StoreFile) -> Value {
        json!({
            "config": {
                "version": data.version,
                "enabled": data.enabled,
                "settings": data.settings,
                "nodes_total": data.nodes.len() + 1,
                "remote_nodes": data.nodes.len(),
                "local_node_id": LOCAL_NODE_ID,
            }
        })
    }

    pub fn config_json(&self) -> Value {
        Self::config_value(&self.data.lock().unwrap())
    }

    /// Papel efetivo do usuário. Sem nenhum papel configurado, preserva o
    /// comportamento anterior (todo usuário autenticado é administrador).
    pub fn role_for(&self, user: &str) -> String {
        let data = self.data.lock().unwrap();
        if data.roles.is_empty() {
            return "admin".into();
        }
        data.roles
            .get(user)
            .cloned()
            .unwrap_or_else(|| "viewer".into())
    }

    pub fn roles_json(&self, user: &str) -> Value {
        let data = self.data.lock().unwrap();
        json!({
            "roles": data.roles,
            "current_user": user,
            "current_role": self.role_for_locked(&data, user),
            "mode": if data.roles.is_empty() { "compat_admin" } else { "explicit" },
            "available": ["viewer", "operator", "admin"],
        })
    }

    fn role_for_locked(&self, data: &StoreFile, user: &str) -> String {
        if data.roles.is_empty() {
            "admin".into()
        } else {
            data.roles
                .get(user)
                .cloned()
                .unwrap_or_else(|| "viewer".into())
        }
    }

    /// Atualiza um papel (`user`/`role`) ou o mapa inteiro (`roles`). Nunca
    /// permite remover o último administrador de uma configuração explícita.
    pub fn set_roles(&self, body: &Value, actor: &str) -> Result<Value, InfraError> {
        let obj = body
            .as_object()
            .ok_or_else(|| InfraError::Invalid("Corpo JSON inválido.".into()))?;
        let mut data = self.data.lock().unwrap();
        let mut next = data.clone();
        if let Some(value) = obj.get("roles") {
            let map = value
                .as_object()
                .ok_or_else(|| InfraError::Invalid("roles deve ser um objeto.".into()))?;
            let mut roles = std::collections::BTreeMap::new();
            for (user, role) in map {
                let user = clean_user(user)?;
                let role = clean_role(role)?;
                roles.insert(user, role);
            }
            next.roles = roles;
        }
        if let Some(user) = obj.get("user") {
            let user = clean_user(
                user.as_str()
                    .ok_or_else(|| InfraError::Invalid("user deve ser texto.".into()))?,
            )?;
            match obj.get("role") {
                Some(Value::Null) => {
                    next.roles.remove(&user);
                }
                Some(role) => {
                    next.roles.insert(user, clean_role(role)?);
                }
                None => {
                    return Err(InfraError::Invalid(
                        "Informe role ou null para remover o usuário.".into(),
                    ))
                }
            }
        }
        if !next.roles.is_empty() && !next.roles.values().any(|role| role == "admin") {
            return Err(InfraError::Invalid(
                "Mantenha ao menos um usuário com papel admin.".into(),
            ));
        }
        self.save(&next)?;
        let result = json!({
            "roles": next.roles,
            "mode": if next.roles.is_empty() { "compat_admin" } else { "explicit" },
        });
        *data = next;
        drop(data);
        self.audit(actor, "access.update", None, "ok", json!({ "roles": result["roles"] }));
        Ok(result)
    }

    pub fn connections_json(&self, id: &str) -> Result<Value, InfraError> {
        let data = self.data.lock().unwrap();
        if id == LOCAL_NODE_ID {
            return Ok(data.local_connections.public_json());
        }
        data.nodes
            .iter()
            .find(|node| node.id == id)
            .map(|node| node.connections.public_json())
            .ok_or_else(|| InfraError::NotFound("Node não encontrado.".into()))
    }

    /// Liga/desliga o modo e ajusta os limites. Um PATCH parcial de `settings`
    /// preserva os demais campos; nenhuma alteração remove Nodes.
    pub fn set_config(&self, body: &Value, actor: &str) -> Result<Value, InfraError> {
        let obj = body
            .as_object()
            .ok_or_else(|| InfraError::Invalid("Corpo JSON inválido.".into()))?;
        let mut data = self.data.lock().unwrap();
        let mut next = data.clone();
        if let Some(value) = obj.get("enabled") {
            next.enabled = value.as_bool().ok_or_else(|| {
                InfraError::Invalid("enabled deve ser verdadeiro ou falso.".into())
            })?;
        }
        if let Some(value) = obj.get("settings") {
            let requested = value
                .as_object()
                .ok_or_else(|| InfraError::Invalid("settings deve ser um objeto.".into()))?;
            let mut merged = serde_json::to_value(&next.settings)
                .unwrap_or_else(|_| json!({}))
                .as_object()
                .cloned()
                .unwrap_or_default();
            for key in ["poll_secs", "stale_after_secs", "retention_hours"] {
                if let Some(v) = requested.get(key) {
                    merged.insert(key.into(), v.clone());
                }
            }
            next.settings = clean_settings(&Value::Object(merged)).map_err(InfraError::Invalid)?;
        }
        let before_enabled = data.enabled;
        self.save(&next)?;
        let result = Self::config_value(&next);
        *data = next;
        drop(data);
        self.audit(
            actor,
            "config.update",
            None,
            "ok",
            json!({ "enabled_before": before_enabled, "enabled_after": result["config"]["enabled"] }),
        );
        Ok(result)
    }

    fn latest_metrics(&self) -> HashMap<String, MetricPoint> {
        self.metrics
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, history)| history.back().map(|point| (id.clone(), point.clone())))
            .collect()
    }

    pub fn nodes_json(&self, system_info: &Value) -> Value {
        let data = self.data.lock().unwrap();
        let latest = self.latest_metrics();
        let now = now_secs();
        let mut nodes = vec![node_json(
            &local_node_with(&data, system_info, now),
            now,
            data.settings.stale_after_secs,
        )];
        nodes.extend(data.nodes.iter().map(|node| {
            let mut value = node_json(node, now, data.settings.stale_after_secs);
            if let Some(point) = latest.get(&node.id) {
                value["metrics_summary"] = metric_summary(point);
            }
            value
        }));
        json!({ "generated_at": now, "nodes": nodes })
    }

    pub fn node_json_by_id(&self, id: &str, system_info: &Value) -> Option<Value> {
        let data = self.data.lock().unwrap();
        let now = now_secs();
        if id == LOCAL_NODE_ID {
            return Some(node_json(
                &local_node_with(&data, system_info, now),
                now,
                data.settings.stale_after_secs,
            ));
        }
        let point = self
            .metrics
            .lock()
            .unwrap()
            .get(id)
            .and_then(|history| history.back())
            .cloned();
        data.nodes.iter().find(|node| node.id == id).map(|node| {
            let mut value = node_json(node, now, data.settings.stale_after_secs);
            if let Some(point) = point {
                value["metrics_summary"] = metric_summary(&point);
            }
            value
        })
    }

    pub fn create_node(&self, body: &Value, actor: &str) -> Result<Value, InfraError> {
        let obj = body
            .as_object()
            .ok_or_else(|| InfraError::Invalid("Corpo JSON inválido.".into()))?;
        let name = clean_name(
            obj.get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| InfraError::Invalid("name: informe um nome para o Node".into()))?,
        )
        .map_err(InfraError::Invalid)?;
        let address =
            clean_address(obj.get("address").and_then(Value::as_str).ok_or_else(|| {
                InfraError::Invalid("address: informe o hostname ou IP do Node".into())
            })?)
            .map_err(InfraError::Invalid)?;
        let platform = optional_platform(obj.get("platform"))?;
        let enabled = optional_enabled(obj.get("enabled"), true)?;
        let key = secrets::load_or_create_key(&self.data_dir).map_err(InfraError::Io)?;
        let mut connections = NodeConnections::default();
        if let Some(value) = obj.get("connections") {
            apply_connection_patch(&mut connections, value, &key)?;
        }
        connections = connections.sanitized();

        let mut data = self.data.lock().unwrap();
        let mut next = data.clone();
        ensure_unique_address(&next.nodes, &address, None)?;
        let id = unique_node_id(&next.nodes);
        let now = now_secs();
        let node = Node {
            id: id.clone(),
            kind: "remote".into(),
            name,
            address: Some(address),
            platform,
            enabled,
            // Capacidades reais só aparecem depois do primeiro contato do Agent.
            capabilities: Vec::new(),
            agent: AgentInfo::default(),
            connections,
            provisioning: None,
            created_at: now,
            updated_at: now,
        };
        next.nodes.push(node.clone());
        self.save(&next)?;
        let result = node_json(&node, now, next.settings.stale_after_secs);
        *data = next;
        drop(data);
        self.audit(actor, "node.create", Some(&id), "ok", Value::Null);
        Ok(result)
    }

    /// Verifica duplicidade antes de abrir SSH (o cadastro manual também
    /// valida, mas o provisionamento não deve conectar a um host já cadastrado).
    pub fn address_in_use(&self, address: &str, except_id: Option<&str>) -> bool {
        let data = self.data.lock().unwrap();
        data.nodes.iter().any(|node| {
            node.id != LOCAL_NODE_ID
                && Some(node.id.as_str()) != except_id
                && node
                    .address
                    .as_deref()
                    .map(|current| current.eq_ignore_ascii_case(address))
                    .unwrap_or(false)
        })
    }

    pub fn node_enabled(&self, id: &str) -> Result<bool, InfraError> {
        if id == LOCAL_NODE_ID {
            return Err(InfraError::Invalid(
                "O Node local é gerenciado pelo Master e não recebe provisionamento SSH.".into(),
            ));
        }
        let data = self.data.lock().unwrap();
        data.nodes
            .iter()
            .find(|node| node.id == id)
            .map(|node| node.enabled)
            .ok_or_else(|| InfraError::NotFound("Node não encontrado.".into()))
    }

    /// Cria o servidor e importa, na mesma gravação, os metadados não secretos
    /// encontrados no painel existente (deduplicados por endereço).
    pub fn create_provisioned_node(
        &self,
        spec: ProvisionedNodeSpec,
        actor: &str,
    ) -> Result<Value, InfraError> {
        let name = clean_name(&spec.name).map_err(InfraError::Invalid)?;
        let address = clean_address(&spec.address).map_err(InfraError::Invalid)?;
        let platform = clean_platform(&spec.platform).map_err(InfraError::Invalid)?;
        let mut data = self.data.lock().unwrap();
        let mut next = data.clone();
        ensure_unique_address(&next.nodes, &address, None)?;
        let id = unique_node_id(&next.nodes);
        let now = now_secs();
        let mut info = spec.info;
        info.provisioned_at = Some(now);
        info.last_error = None;
        let node = Node {
            id: id.clone(),
            kind: "remote".into(),
            name,
            address: Some(address),
            platform,
            enabled: true,
            capabilities: Vec::new(),
            agent: AgentInfo::default(),
            connections: NodeConnections::default(),
            provisioning: Some(info.clone()),
            created_at: now,
            updated_at: now,
        };
        next.nodes.push(node);
        let imported = insert_imported_nodes(
            &mut next,
            spec.imported,
            info.panel_path.as_deref(),
            now,
        );
        if let Some(node) = next.nodes.iter_mut().find(|node| node.id == id) {
            if let Some(provisioning) = node.provisioning.as_mut() {
                provisioning.imported_nodes = imported;
            }
        }
        self.save(&next)?;
        let result = next
            .nodes
            .iter()
            .find(|node| node.id == id)
            .map(|node| node_json(node, now, next.settings.stale_after_secs))
            .unwrap_or(Value::Null);
        *data = next;
        drop(data);
        self.audit(
            actor,
            "node.provision",
            Some(&id),
            "ok",
            json!({
                "method": "ssh",
                "panel_found": info.panel_found,
                "imported_nodes": imported,
            }),
        );
        Ok(result)
    }

    /// Atualiza um servidor já cadastrado (retentativa de instalação) sem
    /// apagar conexões, histórico ou o Agent existente.
    pub fn update_provisioned_node(
        &self,
        id: &str,
        spec: ProvisionedNodeSpec,
        actor: &str,
    ) -> Result<Value, InfraError> {
        if id == LOCAL_NODE_ID {
            return Err(InfraError::Invalid(
                "O Node local é gerenciado pelo Master e não recebe provisionamento SSH.".into(),
            ));
        }
        let name = clean_name(&spec.name).map_err(InfraError::Invalid)?;
        let address = clean_address(&spec.address).map_err(InfraError::Invalid)?;
        let platform = clean_platform(&spec.platform).map_err(InfraError::Invalid)?;
        let mut data = self.data.lock().unwrap();
        let index = data
            .nodes
            .iter()
            .position(|node| node.id == id)
            .ok_or_else(|| InfraError::NotFound("Node não encontrado.".into()))?;
        let mut next = data.clone();
        ensure_unique_address(&next.nodes, &address, Some(index))?;
        let now = now_secs();
        let mut info = spec.info;
        info.provisioned_at = Some(now);
        info.last_error = None;
        let panel_path = info.panel_path.clone();
        {
            let node = &mut next.nodes[index];
            node.name = name;
            node.address = Some(address);
            node.platform = platform;
            node.provisioning = Some(info.clone());
            node.updated_at = now;
        }
        let imported =
            insert_imported_nodes(&mut next, spec.imported, panel_path.as_deref(), now);
        {
            let node = &mut next.nodes[index];
            if let Some(provisioning) = node.provisioning.as_mut() {
                provisioning.imported_nodes = imported;
            }
        }
        self.save(&next)?;
        let result = node_json(
            &next.nodes[index],
            now,
            next.settings.stale_after_secs,
        );
        *data = next;
        drop(data);
        self.audit(
            actor,
            "node.provision",
            Some(id),
            "ok",
            json!({
                "method": "ssh",
                "panel_found": info.panel_found,
                "imported_nodes": imported,
            }),
        );
        Ok(result)
    }

    /// Marca que o Agent foi instalado com sucesso após o provisionamento SSH,
    /// preservando os metadados do painel importado.
    pub fn mark_agent_installed(&self, id: &str, actor: &str) -> Result<Value, InfraError> {
        if id == LOCAL_NODE_ID {
            return Err(InfraError::Invalid(
                "O Node local é gerenciado pelo Master e não recebe provisionamento SSH.".into(),
            ));
        }
        let mut data = self.data.lock().unwrap();
        let index = data
            .nodes
            .iter()
            .position(|node| node.id == id)
            .ok_or_else(|| InfraError::NotFound("Node não encontrado.".into()))?;
        let mut next = data.clone();
        let now = now_secs();
        {
            let node = &mut next.nodes[index];
            let info = node.provisioning.get_or_insert_with(ProvisionInfo::default);
            info.method = Some("ssh".into());
            info.agent_installed = true;
            info.last_error = None;
            node.updated_at = now;
        }
        self.save(&next)?;
        let result = node_json(
            &next.nodes[index],
            now,
            next.settings.stale_after_secs,
        );
        *data = next;
        drop(data);
        self.audit(actor, "node.agent.installed", Some(id), "ok", Value::Null);
        Ok(result)
    }

    /// Registra a falha de uma tentativa que já havia criado o cadastro, sem
    /// gravar credenciais nem detalhes sensíveis.
    pub fn mark_provision_error(&self, id: &str, message: &str, actor: &str) -> Result<(), InfraError> {
        if id == LOCAL_NODE_ID {
            return Ok(());
        }
        let mut data = self.data.lock().unwrap();
        let mut next = data.clone();
        let now = now_secs();
        let node = next
            .nodes
            .iter_mut()
            .find(|node| node.id == id)
            .ok_or_else(|| InfraError::NotFound("Node não encontrado.".into()))?;
        let info = node.provisioning.get_or_insert_with(ProvisionInfo::default);
        info.method = Some("ssh".into());
        if info.provisioned_at.is_none() {
            info.provisioned_at = Some(now);
        }
        info.last_error = Some(
            message
                .chars()
                .filter(|c| !c.is_control())
                .take(300)
                .collect(),
        );
        node.updated_at = now;
        self.save(&next)?;
        *data = next;
        drop(data);
        self.audit(
            actor,
            "provision.failed",
            Some(id),
            "error",
            json!({ "error": message.chars().take(200).collect::<String>() }),
        );
        Ok(())
    }

    pub fn update_node(&self, id: &str, body: &Value, actor: &str) -> Result<Value, InfraError> {
        let obj = body
            .as_object()
            .ok_or_else(|| InfraError::Invalid("Corpo JSON inválido.".into()))?;
        if id == LOCAL_NODE_ID {
            if obj.keys().any(|key| key.as_str() != "connections") {
                return Err(InfraError::Invalid(
                    "O Node local é gerenciado pelo Master; só as conexões podem ser alteradas."
                        .into(),
                ));
            }
            let key = secrets::load_or_create_key(&self.data_dir).map_err(InfraError::Io)?;
            let mut data = self.data.lock().unwrap();
            let mut next = data.clone();
            if let Some(value) = obj.get("connections") {
                apply_connection_patch(&mut next.local_connections, value, &key)?;
                next.local_connections = next.local_connections.clone().sanitized();
            }
            let now = now_secs();
            let stale_after = next.settings.stale_after_secs;
            self.save(&next)?;
            *data = next;
            drop(data);
            self.audit(actor, "node.update", Some(LOCAL_NODE_ID), "ok", Value::Null);
            let mut node = local_node(&json!({}), now);
            node.connections = self
                .data
                .lock()
                .unwrap()
                .local_connections
                .clone();
            return Ok(node_json(&node, now, stale_after));
        }
        let mut data = self.data.lock().unwrap();
        let index = data
            .nodes
            .iter()
            .position(|node| node.id == id)
            .ok_or_else(|| InfraError::NotFound("Node não encontrado.".into()))?;
        let mut next = data.clone();
        let now = now_secs();
        let stale_after = next.settings.stale_after_secs;
        let key = secrets::load_or_create_key(&self.data_dir).map_err(InfraError::Io)?;
        // Valida o endereço antes de mutar o Node para não misturar borrows do
        // vetor; `except` permite salvar sem trocar o próprio endereço.
        let new_address = match obj.get("address") {
            Some(value) => {
                let address = clean_address(
                    value
                        .as_str()
                        .ok_or_else(|| InfraError::Invalid("address deve ser texto.".into()))?,
                )
                .map_err(InfraError::Invalid)?;
                ensure_unique_address(&next.nodes, &address, Some(index))?;
                Some(address)
            }
            None => None,
        };
        let result = {
            let node = &mut next.nodes[index];
            if let Some(value) = obj.get("name") {
                node.name = clean_name(
                    value
                        .as_str()
                        .ok_or_else(|| InfraError::Invalid("name deve ser texto.".into()))?,
                )
                .map_err(InfraError::Invalid)?;
            }
            if let Some(address) = new_address {
                node.address = Some(address);
            }
            if let Some(value) = obj.get("platform") {
                node.platform = optional_platform(Some(value))?;
            }
            if let Some(value) = obj.get("enabled") {
                node.enabled = optional_enabled(Some(value), node.enabled)?;
            }
            if let Some(value) = obj.get("connections") {
                apply_connection_patch(&mut node.connections, value, &key)?;
                node.connections = node.connections.clone().sanitized();
            }
            node.updated_at = now;
            node_json(node, now, stale_after)
        };
        self.save(&next)?;
        *data = next;
        drop(data);
        self.audit(actor, "node.update", Some(id), "ok", Value::Null);
        Ok(result)
    }

    /// Remove o cadastro, não o histórico. A auditoria fica preservada.
    pub fn delete_node(&self, id: &str, actor: &str) -> Result<(), InfraError> {
        if id == LOCAL_NODE_ID {
            return Err(InfraError::Invalid(
                "O Node local é gerenciado pelo Master e não pode ser removido.".into(),
            ));
        }
        let mut data = self.data.lock().unwrap();
        if !data.nodes.iter().any(|node| node.id == id) {
            return Err(InfraError::NotFound("Node não encontrado.".into()));
        }
        let mut next = data.clone();
        next.nodes.retain(|node| node.id != id);
        // Credenciais de enrollment deixam de ser válidas junto com o Node;
        // isso não apaga eventos nem o histórico de auditoria.
        next.enrollments
            .retain(|entry| entry.get("node_id").and_then(Value::as_str) != Some(id));
        self.save(&next)?;
        *data = next;
        drop(data);
        self.metrics.lock().unwrap().remove(id);
        self.ingest_times.lock().unwrap().remove(id);
        self.audit(actor, "node.delete", Some(id), "ok", Value::Null);
        Ok(())
    }

    /// Endpoints públicos do Agent: no máximo 60 tentativas por minuto e IP.
    /// Isso cobre também tokens inválidos, que ainda não têm um Node para o
    /// limitador de frequência de snapshots.
    pub fn agent_rate_limit(&self, client: &str) -> Result<(), InfraError> {
        let now = Instant::now();
        let mut requests = self.agent_requests.lock().unwrap();
        let entries = requests.entry(client.to_string()).or_default();
        entries.retain(|at| now.duration_since(*at) < Duration::from_secs(60));
        if entries.len() >= 60 {
            return Err(InfraError::TooMany(
                "Muitas tentativas do Agent. Aguarde um minuto.".into(),
            ));
        }
        entries.push(now);
        // Evita crescimento ilimitado por IPs falsificados em instalações que
        // aceitam x-real-ip de clientes diretos; entradas antigas são removidas.
        if requests.len() > 4096 {
            requests.retain(|_, entries| {
                entries.retain(|at| now.duration_since(*at) < Duration::from_secs(60));
                !entries.is_empty()
            });
        }
        Ok(())
    }

    /// Gera um enrollment de uso único. O token cru só existe nesta resposta;
    /// o arquivo guarda exclusivamente SHA-256 e expiração curta.
    pub fn create_enrollment(&self, id: &str, actor: &str) -> Result<Value, InfraError> {
        let mut data = self.data.lock().unwrap();
        let node = data
            .nodes
            .iter()
            .find(|node| node.id == id)
            .ok_or_else(|| InfraError::NotFound("Node não encontrado.".into()))?;
        if !node.enabled {
            return Err(InfraError::Invalid(
                "Habilite o Node antes de gerar um enrollment.".into(),
            ));
        }
        let mut next = data.clone();
        let now = now_secs();
        next.enrollments.retain(|entry| {
            let same_node = entry.get("node_id").and_then(Value::as_str) == Some(id);
            let expires = entry.get("expires_at").and_then(Value::as_i64).unwrap_or(0);
            !same_node && expires > now
        });
        let token = new_agent_token("cde_");
        next.enrollments.push(json!({
            "node_id": id,
            "token_hash": agent_token_hash(&token),
            "created_at": now,
            "expires_at": now + ENROLLMENT_TTL_SECS,
            "used": false,
        }));
        self.save(&next)?;
        *data = next;
        drop(data);
        self.audit(actor, "enrollment.create", Some(id), "ok", Value::Null);
        Ok(json!({
            "enrollment": {
                "node_id": id,
                "token": token,
                "created_at": now,
                "expires_at": now + ENROLLMENT_TTL_SECS,
                "protocol_version": AGENT_PROTOCOL_VERSION,
            }
        }))
    }

    /// Troca o enrollment por um token permanente. Nenhum dos dois tokens é
    /// persistido em texto puro no Master.
    pub fn enroll_agent(&self, body: &Value) -> Result<Value, InfraError> {
        let request: EnrollmentRequest = serde_json::from_value(body.clone())
            .map_err(|_| InfraError::Invalid("Payload de enrollment inválido.".into()))?;
        if request.protocol_version != AGENT_PROTOCOL_VERSION {
            return Err(InfraError::Conflict(format!(
                "Protocolo do Agent incompatível: Master aceita somente a versão {AGENT_PROTOCOL_VERSION}."
            )));
        }
        if request.agent_version.is_empty()
            || request.agent_version.len() > 64
            || request.agent_version.chars().any(char::is_control)
            || !(16..=128).contains(&request.token.len())
        {
            return Err(InfraError::Invalid("Enrollment inválido.".into()));
        }
        let now = now_secs();
        let enrollment_hash = agent_token_hash(&request.token);
        let mut data = self.data.lock().unwrap();
        let mut next = data.clone();
        let enrollment = next
            .enrollments
            .iter()
            .position(|entry| {
                entry.get("node_id").and_then(Value::as_str) == Some(request.node_id.as_str())
                    && entry.get("used").and_then(Value::as_bool) == Some(false)
                    && entry
                        .get("token_hash")
                        .and_then(Value::as_str)
                        .map(|hash| secure_eq(hash.as_bytes(), enrollment_hash.as_bytes()))
                        .unwrap_or(false)
            })
            .ok_or_else(|| {
                InfraError::Unauthorized(
                    "Token de enrollment inválido, expirado ou já utilizado.".into(),
                )
            })?;
        let expires = next.enrollments[enrollment]
            .get("expires_at")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if expires < now {
            return Err(InfraError::Unauthorized(
                "Token de enrollment inválido, expirado ou já utilizado.".into(),
            ));
        }
        let node_index = next
            .nodes
            .iter()
            .position(|node| node.id == request.node_id)
            .ok_or_else(|| {
                InfraError::Unauthorized(
                    "Token de enrollment inválido, expirado ou já utilizado.".into(),
                )
            })?;
        if !next.nodes[node_index].enabled {
            return Err(InfraError::Forbidden("Node desabilitado.".into()));
        }
        let agent_token = new_agent_token("cda_");
        next.enrollments.remove(enrollment);
        let node = &mut next.nodes[node_index];
        node.agent.token_hash = Some(agent_token_hash(&agent_token));
        node.agent.version = Some(request.agent_version);
        node.agent.last_seen = None;
        node.updated_at = now;
        let poll_secs = next.settings.poll_secs;
        self.save(&next)?;
        *data = next;
        drop(data);
        self.audit(
            "agent",
            "agent.enroll",
            Some(&request.node_id),
            "ok",
            Value::Null,
        );
        serde_json::to_value(EnrollmentResponse {
            node_id: request.node_id,
            agent_token,
            poll_secs,
            protocol_version: AGENT_PROTOCOL_VERSION,
        })
        .map_err(|exc| InfraError::Io(format!("não foi possível serializar o enrollment: {exc}")))
    }

    /// Recebe um snapshot autenticado. O token é vinculado ao Node: mesmo um
    /// token válido de outro Node não pode enviar métricas para este ID.
    pub fn ingest(&self, bearer_token: &str, snapshot: AgentSnapshot) -> Result<Value, InfraError> {
        let now = now_secs();
        if snapshot.protocol_version != AGENT_PROTOCOL_VERSION {
            return Err(InfraError::Conflict(format!(
                "Protocolo do Agent incompatível: Master aceita somente a versão {AGENT_PROTOCOL_VERSION}."
            )));
        }
        snapshot.validate(now).map_err(InfraError::Invalid)?;
        if !(16..=128).contains(&bearer_token.len()) {
            return Err(InfraError::Unauthorized("Agent não autenticado.".into()));
        }
        let token_hash = agent_token_hash(bearer_token);
        let mut data = self.data.lock().unwrap();
        let index = data
            .nodes
            .iter()
            .position(|node| {
                node.agent
                    .token_hash
                    .as_deref()
                    .map(|hash| secure_eq(hash.as_bytes(), token_hash.as_bytes()))
                    .unwrap_or(false)
            })
            .ok_or_else(|| InfraError::Unauthorized("Agent não autenticado.".into()))?;
        if data.nodes[index].id != snapshot.node_id {
            return Err(InfraError::Forbidden(
                "Este token não pertence ao Node informado no snapshot.".into(),
            ));
        }
        if !data.nodes[index].enabled {
            return Err(InfraError::Forbidden("Node desabilitado.".into()));
        }
        {
            let times = self.ingest_times.lock().unwrap();
            if times
                .get(&snapshot.node_id)
                .map(|last| last.elapsed() < MIN_INGEST_INTERVAL)
                .unwrap_or(false)
            {
                return Err(InfraError::TooMany(
                    "Snapshots muito frequentes; respeite o intervalo de coleta.".into(),
                ));
            }
        }
        let mut next = data.clone();
        let previous_status = node_status(&next.nodes[index], now, next.settings.stale_after_secs);
        let node = &mut next.nodes[index];
        let changed = node.agent.version.as_deref() != Some(snapshot.agent_version.as_str())
            || node.capabilities != snapshot.capabilities;
        node.agent.version = Some(snapshot.agent_version.clone());
        node.agent.last_seen = Some(now);
        node.capabilities = snapshot.capabilities.clone();
        node.updated_at = now;
        // Não grava o JSON a cada 10 segundos. Só uma mudança de versão ou
        // capacidade exige persistência; last_seen é derivado em memória.
        if changed {
            self.save(&next)?;
        }
        *data = next;
        drop(data);

        let point = MetricPoint {
            received_at: now,
            sent_at: snapshot.sent_at,
            system: snapshot.system,
            metrics: snapshot.metrics,
        };
        {
            let mut metrics = self.metrics.lock().unwrap();
            let history = metrics.entry(snapshot.node_id.clone()).or_default();
            history.push_back(point);
            while history.len() > METRIC_POINTS_PER_NODE {
                history.pop_front();
            }
        }
        self.ingest_times
            .lock()
            .unwrap()
            .insert(snapshot.node_id.clone(), Instant::now());
        if previous_status != "online" {
            self.audit(
                "agent",
                "agent.online",
                Some(&snapshot.node_id),
                "ok",
                Value::Null,
            );
            self.record_event(
                Some(&snapshot.node_id),
                "node",
                "info",
                "Agent reconectado e enviando métricas.",
                Value::Null,
            );
        }
        if snapshot.workloads.docker_available
            || !snapshot.workloads.containers.is_empty()
            || snapshot.workloads.error.is_some()
        {
            self.store_workloads(
                &snapshot.node_id,
                json!({
                    "collected_at": snapshot.workloads.collected_at.unwrap_or(now),
                    "docker_available": snapshot.workloads.docker_available,
                    "error": snapshot.workloads.error,
                    "containers": snapshot.workloads.containers,
                }),
            );
        }
        for result in &snapshot.operation_results {
            self.record_operation_result(
                &snapshot.node_id,
                json!({
                    "id": result.id,
                    "ok": result.ok,
                    "detail": result.detail,
                    "finished_at": result.finished_at,
                }),
            );
            self.audit(
                "agent",
                "operation.result",
                Some(&snapshot.node_id),
                if result.ok { "ok" } else { "error" },
                json!({ "operation_id": result.id, "detail": result.detail }),
            );
            self.record_event(
                Some(&snapshot.node_id),
                "operation",
                if result.ok { "info" } else { "error" },
                &format!(
                    "Agent concluiu a operação {}: {}",
                    result.id, result.detail
                ),
                Value::Null,
            );
        }
        let pending = self.take_operations(&snapshot.node_id);
        Ok(json!({
            "ok": true,
            "received_at": now,
            "next_poll_secs": self.data.lock().unwrap().settings.poll_secs,
            "pending_operations": pending,
        }))
    }

    pub fn metrics_json(&self, id: &str, limit: usize) -> Result<Value, InfraError> {
        let data = self.data.lock().unwrap();
        if !data.nodes.iter().any(|node| node.id == id) {
            return Err(InfraError::NotFound("Node não encontrado.".into()));
        }
        let metrics = self.metrics.lock().unwrap();
        let history = metrics.get(id);
        let points: Vec<MetricPoint> = history
            .map(|items| {
                let skip = items.len().saturating_sub(limit);
                items.iter().skip(skip).cloned().collect()
            })
            .unwrap_or_default();
        let latest = history.and_then(|items| items.back());
        Ok(json!({
            "node_id": id,
            "count": points.len(),
            "latest": latest,
            "metrics": points,
        }))
    }

    pub fn capabilities_json(&self, id: &str, system_info: &Value) -> Result<Value, InfraError> {
        let data = self.data.lock().unwrap();
        let now = now_secs();
        let node = if id == LOCAL_NODE_ID {
            local_node_with(&data, system_info, now)
        } else {
            data.nodes
                .iter()
                .find(|node| node.id == id)
                .cloned()
                .ok_or_else(|| InfraError::NotFound("Node não encontrado.".into()))?
        };
        Ok(json!({
            "node_id": id,
            "capabilities": node.capabilities,
            "source": if node.kind == "master" { "master" } else { "agent" },
            "connectors": node.connections.public_json(),
            "console": crate::infra::proxmox::console_unavailable(),
        }))
    }

    /// Em Agent push não há porta de entrada para testar. O teste real verifica
    /// autenticação/último contato conhecidos, sem fingir uma conexão de volta.
    pub fn test_connection(&self, id: &str, system_info: &Value) -> Result<Value, InfraError> {
        let data = self.data.lock().unwrap();
        let now = now_secs();
        let node = if id == LOCAL_NODE_ID {
            local_node_with(&data, system_info, now)
        } else {
            data.nodes
                .iter()
                .find(|node| node.id == id)
                .cloned()
                .ok_or_else(|| InfraError::NotFound("Node não encontrado.".into()))?
        };
        let status = node_status(&node, now, data.settings.stale_after_secs);
        let detail = match status {
            "online" if node.kind == "master" => "Coleta local do Master disponível.",
            "online" => "O Agent enviou um snapshot dentro da janela configurada.",
            "disabled" => "O Node está administrativamente desabilitado.",
            "unknown" => "Nenhum Agent autenticado enviou métricas ainda.",
            "degraded" => "O último snapshot está fora da janela de atualização.",
            _ => "O Agent está sem contato além do limite de offline.",
        };
        Ok(json!({
            "node_id": id,
            "checked_at": now,
            "method": if node.kind == "master" { "master" } else { "agent_push" },
            "status": status,
            "reachable": status == "online",
            "last_seen": node.agent.last_seen,
            "detail": detail,
        }))
    }

    /// Consolidado por host. Somente Nodes online entram nas somas absolutas;
    /// valores ausentes ficam nulos e nunca são estimados como se fossem reais.
    pub fn overview(&self, system_info: &Value, sample: Option<&Sample>) -> Value {
        let data = self.data.lock().unwrap();
        let latest = self.latest_metrics();
        let now = now_secs();
        let mut counts = serde_json::Map::new();
        for key in [
            "total", "online", "offline", "degraded", "unknown", "disabled",
        ] {
            counts.insert(key.into(), json!(0));
        }
        let mut all_nodes = vec![local_node_with(&data, system_info, now)];
        all_nodes.extend(data.nodes.iter().cloned());
        for node in &all_nodes {
            *counts.get_mut("total").unwrap() = json!(counts["total"].as_u64().unwrap_or(0) + 1);
            let status = node_status(node, now, data.settings.stale_after_secs);
            if let Some(value) = counts.get_mut(status) {
                *value = json!(value.as_u64().unwrap_or(0) + 1);
            }
        }
        let ram_total = sample
            .map(|s| s.ram_total)
            .or_else(|| system_info.get("ram_total").and_then(Value::as_u64));
        let mut reporting_nodes = usize::from(sample.is_some());
        let mut storage_reporting_nodes = 0usize;
        let mut cpu_threads = if sample.is_some() {
            system_info
                .get("cpu_threads")
                .and_then(Value::as_u64)
                .unwrap_or(0)
        } else {
            0
        };
        let mut ram_total_bytes = if sample.is_some() {
            ram_total.unwrap_or(0)
        } else {
            0
        };
        let mut ram_used_bytes = sample.map(|s| s.ram_used).unwrap_or(0);
        let mut storage_total_bytes = 0u64;
        let mut storage_used_bytes = 0u64;
        let mut remote = Vec::new();
        for node in &data.nodes {
            let status = node_status(node, now, data.settings.stale_after_secs);
            let point = latest.get(&node.id);
            if let Some(point) = point {
                if status == "online" {
                    reporting_nodes += 1;
                    cpu_threads = cpu_threads.saturating_add(point.system.cpu_threads as u64);
                    ram_total_bytes = ram_total_bytes.saturating_add(point.metrics.ram_total);
                    ram_used_bytes = ram_used_bytes.saturating_add(point.metrics.ram_used);
                    if !point.metrics.disks.is_empty() {
                        storage_reporting_nodes += 1;
                        for disk in &point.metrics.disks {
                            storage_total_bytes =
                                storage_total_bytes.saturating_add(disk.total_bytes);
                            storage_used_bytes = storage_used_bytes.saturating_add(disk.used_bytes);
                        }
                    }
                }
                remote.push(json!({
                    "node_id": node.id,
                    "name": node.name,
                    "status": status,
                    "last_seen": node.agent.last_seen,
                    "system": point.system,
                    "metrics": metric_summary(point),
                }));
            } else {
                remote.push(json!({
                    "node_id": node.id,
                    "name": node.name,
                    "status": status,
                    "last_seen": node.agent.last_seen,
                    "system": null,
                    "metrics": null,
                }));
            }
        }
        let (container_count, workload_nodes, workload_sources) = {
            let workloads = self.workloads.lock().unwrap();
            let mut containers = 0usize;
            let mut reporting = 0usize;
            let mut sources = Vec::new();
            for node in &data.nodes {
                if let Some(snapshot) = workloads.get(&node.id) {
                    reporting += 1;
                    if let Some(items) = snapshot.get("containers").and_then(Value::as_array) {
                        containers += items.len();
                    }
                    sources.push(json!({
                        "node_id": node.id,
                        "collected_at": snapshot.get("collected_at"),
                        "docker_available": snapshot.get("docker_available"),
                    }));
                }
            }
            (containers, reporting, sources)
        };
        json!({
            "enabled": data.enabled,
            "generated_at": now,
            "nodes": counts,
            "local": {
                "node_id": LOCAL_NODE_ID,
                "hostname": system_info.get("hostname"),
                "os_pretty": system_info.get("os_pretty"),
                "kernel": system_info.get("kernel"),
                "arch": system_info.get("arch"),
                "cpu_model": system_info.get("cpu_model"),
                "cpu_cores": system_info.get("cpu_cores"),
                "cpu_threads": system_info.get("cpu_threads"),
                "ram_total": ram_total,
                "cpu_pct": sample.map(|s| (s.cpu * 10.0).round() / 10.0),
                "ram_used": sample.map(|s| s.ram_used),
                "ram_pct": sample.map(|s| (s.ram_pct * 10.0).round() / 10.0),
                "load": sample.map(|s| s.load.to_vec()),
                "power": sample.map(|s| json!({
                    "w": (s.power.w * 10.0).round() / 10.0,
                    "label": s.power.label,
                    "estimated": s.power.estimated,
                })),
                "updated_at": sample.map(|_| now),
            },
            "remote": remote,
            "aggregate": {
                "reporting_nodes": reporting_nodes,
                "storage_reporting_nodes": storage_reporting_nodes,
                "cpu_threads": cpu_threads,
                "ram_total_bytes": ram_total_bytes,
                "ram_used_bytes": ram_used_bytes,
                "storage_total_bytes": storage_total_bytes,
                "storage_used_bytes": storage_used_bytes,
                "method": "Somas absolutas somente de Nodes online com métricas; percentuais de CPU e RAM nunca são somados entre hosts. Storage remoto agrega filesystems reportados e pode incluir mounts distintos.",
            },
            "workloads": {
                "vms": null,
                "containers": container_count,
                "nodes_reporting": workload_nodes,
                "sources": workload_sources,
                "note": "Containers vêm dos Agents (Docker local em cada Node). VMs são consultadas por conector Proxmox/libvirt na página do Node; percentuais nunca são somados entre hosts.",
            },
            "events": [],
        })
    }

    // ---------------------------------------------------------------------
    // Eventos persistentes
    // ---------------------------------------------------------------------

    pub fn record_event(
        &self,
        node_id: Option<&str>,
        kind: &str,
        severity: &str,
        message: &str,
        details: Value,
    ) {
        let line = json!({
            "at": now_secs(),
            "kind": kind,
            "severity": severity,
            "node_id": node_id,
            "message": message.chars().take(500).collect::<String>(),
            "details": details,
        });
        if let Ok(meta) = fs::metadata(&self.events_path) {
            if meta.len() >= EVENTS_MAX_BYTES {
                let rotated = self.events_path.with_extension("jsonl.1");
                let _ = fs::remove_file(&rotated);
                if let Err(exc) = fs::rename(&self.events_path, &rotated) {
                    eprintln!("aviso: não foi possível rotacionar eventos: {exc}");
                }
            }
        }
        match fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.events_path)
        {
            Ok(mut file) => {
                if let Err(exc) = writeln!(file, "{line}") {
                    eprintln!("aviso: não foi possível gravar evento: {exc}");
                }
            }
            Err(exc) => eprintln!("aviso: não foi possível abrir eventos: {exc}"),
        }
    }

    /// Lê os eventos mais recentes respeitando a retenção configurada. Arquivos
    /// rotacionados são incluídos para não perder a janela logo após a rotação.
    pub fn events_json(&self, limit: usize) -> Value {
        let data = self.data.lock().unwrap();
        let retention = data.settings.retention_hours as i64 * 3600;
        let cutoff = now_secs() - retention;
        drop(data);
        let limit = limit.clamp(1, 1000);
        let mut events = Vec::new();
        for path in [
            self.events_path.with_extension("jsonl.1"),
            self.events_path.clone(),
        ] {
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            for line in raw.lines().rev() {
                if events.len() >= limit {
                    break;
                }
                let Ok(value) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                if value.get("at").and_then(Value::as_i64).unwrap_or(0) < cutoff {
                    continue;
                }
                events.push(value);
            }
        }
        events.truncate(limit);
        json!({
            "generated_at": now_secs(),
            "retention_hours": data_retention(&self.data),
            "count": events.len(),
            "events": events,
        })
    }

    pub fn audit_json(&self, limit: usize) -> Value {
        let limit = limit.clamp(1, 1000);
        let mut lines = Vec::new();
        for path in [
            self.audit_path.with_extension("jsonl.1"),
            self.audit_path.clone(),
        ] {
            if let Ok(raw) = fs::read_to_string(&path) {
                for line in raw.lines().rev() {
                    if lines.len() >= limit {
                        break;
                    }
                    if let Ok(value) = serde_json::from_str::<Value>(line) {
                        lines.push(value);
                    }
                }
            }
        }
        json!({ "count": lines.len(), "audit": lines })
    }

    // ---------------------------------------------------------------------
    // Workloads e operações do Agent
    // ---------------------------------------------------------------------

    pub fn node_runtime(
        &self,
        id: &str,
        system_info: &Value,
    ) -> Result<(Node, bool), InfraError> {
        let data = self.data.lock().unwrap();
        let now = now_secs();
        if id == LOCAL_NODE_ID {
            return Ok((local_node_with(&data, system_info, now), true));
        }
        let node = data
            .nodes
            .iter()
            .find(|node| node.id == id)
            .cloned()
            .ok_or_else(|| InfraError::NotFound("Node não encontrado.".into()))?;
        Ok((node, false))
    }

    pub fn decrypt_secret(&self, encrypted: &str) -> Result<String, InfraError> {
        let key = secrets::load_or_create_key(&self.data_dir).map_err(InfraError::Io)?;
        secrets::decrypt(&key, encrypted).map_err(InfraError::Io)
    }

    pub fn store_workloads(&self, node_id: &str, workloads: Value) {
        self.workloads
            .lock()
            .unwrap()
            .insert(node_id.to_string(), workloads);
    }

    pub fn workloads_for(&self, node_id: &str) -> Option<Value> {
        self.workloads.lock().unwrap().get(node_id).cloned()
    }

    pub fn enqueue_operation(&self, node_id: &str, operation: Value) {
        let mut queue = self.op_queue.lock().unwrap();
        let entry = queue.entry(node_id.to_string()).or_default();
        // Fila curta: evita acúmulo se um Agent ficar offline por muito tempo.
        while entry.len() >= 64 {
            entry.pop_front();
        }
        entry.push_back(operation);
    }

    pub fn take_operations(&self, node_id: &str) -> Vec<Value> {
        let mut queue = self.op_queue.lock().unwrap();
        queue
            .get_mut(node_id)
            .map(|entry| entry.drain(..).collect())
            .unwrap_or_default()
    }

    pub fn record_operation_result(&self, node_id: &str, result: Value) {
        let mut results = self.op_results.lock().unwrap();
        let entry = results.entry(node_id.to_string()).or_default();
        while entry.len() >= 100 {
            entry.pop_front();
        }
        entry.push_back(result);
    }

    pub fn operation_results_for(&self, node_id: &str) -> Vec<Value> {
        self.op_results
            .lock()
            .unwrap()
            .get(node_id)
            .map(|entry| entry.iter().cloned().collect())
            .unwrap_or_default()
    }

    // ---------------------------------------------------------------------
    // Exportação
    // ---------------------------------------------------------------------

    fn export_points(&self, nodes: Option<&[String]>) -> Vec<(String, String, MetricPoint)> {
        let data = self.data.lock().unwrap();
        let now = now_secs();
        let retention = data.settings.retention_hours as i64 * 3600;
        let cutoff = now - retention;
        let mut names: HashMap<String, String> = data
            .nodes
            .iter()
            .map(|node| (node.id.clone(), node.name.clone()))
            .collect();
        names.insert(LOCAL_NODE_ID.into(), "Master local".into());
        drop(data);
        let metrics = self.metrics.lock().unwrap();
        let mut out = Vec::new();
        for (id, history) in metrics.iter() {
            if let Some(filter) = nodes {
                if !filter.iter().any(|wanted| wanted == id) {
                    continue;
                }
            }
            let name = names.get(id).cloned().unwrap_or_else(|| id.clone());
            for point in history {
                if point.received_at >= cutoff {
                    out.push((id.clone(), name.clone(), point.clone()));
                }
            }
        }
        out.sort_by(|a, b| (a.0.as_str(), a.2.received_at).cmp(&(b.0.as_str(), b.2.received_at)));
        out
    }

    pub fn export_bundle(&self, nodes: Option<&[String]>, system_info: &Value) -> Value {
        let data = self.data.lock().unwrap();
        let now = now_secs();
        let mut node_list = vec![node_json(
            &local_node_with(&data, system_info, now),
            now,
            data.settings.stale_after_secs,
        )];
        node_list.extend(data.nodes.iter().filter(|node| {
            nodes
                .map(|filter| filter.iter().any(|id| id == &node.id))
                .unwrap_or(true)
        }).map(|node| {
            let mut value = node_json(node, now, data.settings.stale_after_secs);
            if let Some(workloads) = self.workloads.lock().unwrap().get(&node.id) {
                value["workloads"] = workloads.clone();
            }
            value
        }));
        let config = Self::config_value(&data)["config"].clone();
        drop(data);
        let points = self
            .export_points(nodes)
            .into_iter()
            .map(|(id, name, point)| {
                json!({
                    "node_id": id,
                    "node_name": name,
                    "received_at": point.received_at,
                    "sent_at": point.sent_at,
                    "system": point.system,
                    "metrics": point.metrics,
                })
            })
            .collect::<Vec<_>>();
        json!({
            "format_version": 1,
            "generated_at": now,
            "config": config,
            "nodes": node_list,
            "metrics": points,
            "events": self.events_json(200)["events"].clone(),
        })
    }

    pub fn export_csv(&self, nodes: Option<&[String]>) -> String {
        crate::infra::export::metrics_csv(&self.export_points(nodes))
    }

    pub fn prometheus(&self, system_info: &Value) -> String {
        let data = self.data.lock().unwrap();
        let now = now_secs();
        let mut rows = Vec::new();
        let local = local_node_with(&data, system_info, now);
        rows.push(json!({
            "node_id": LOCAL_NODE_ID,
            "name": local.name,
            "status": node_status(&local, now, data.settings.stale_after_secs),
            "platform": local.platform,
        }));
        for node in &data.nodes {
            rows.push(json!({
                "node_id": node.id,
                "name": node.name,
                "status": node_status(node, now, data.settings.stale_after_secs),
                "platform": node.platform,
            }));
        }
        drop(data);
        let latest = self.latest_metrics();
        for row in &mut rows {
            let Some(id) = row.get("node_id").and_then(Value::as_str) else {
                continue;
            };
            if let Some(point) = latest.get(id) {
                let summary = metric_summary(point);
                if let Some(object) = row.as_object_mut() {
                    for field in [
                        "cpu_pct",
                        "ram_used",
                        "ram_total",
                        "net_up_bps",
                        "net_down_bps",
                        "uptime_secs",
                        "storage_total_bytes",
                        "storage_used_bytes",
                    ] {
                        object.insert(field.into(), summary[field].clone());
                    }
                }
            }
        }
        let enabled = self.data.lock().unwrap().enabled;
        crate::infra::export::prometheus(&rows, enabled)
    }

    pub fn export_jobs_json(&self) -> Value {
        let data = self.data.lock().unwrap();
        let jobs = data
            .export_jobs
            .iter()
            .map(public_export_job)
            .collect::<Vec<_>>();
        json!({ "count": jobs.len(), "jobs": jobs })
    }

    pub fn create_export_job(&self, body: &Value, actor: &str) -> Result<Value, InfraError> {
        let key = secrets::load_or_create_key(&self.data_dir).map_err(InfraError::Io)?;
        let mut data = self.data.lock().unwrap();
        let mut next = data.clone();
        let job = build_export_job(body, &key, next.export_jobs.len())?;
        if next.export_jobs.len() >= 64 {
            return Err(InfraError::Invalid(
                "Limite de 64 regras de exportação atingido.".into(),
            ));
        }
        next.export_jobs.push(job.clone());
        self.save(&next)?;
        *data = next;
        drop(data);
        self.audit(actor, "export.create", None, "ok", json!({ "job_id": job["id"] }));
        Ok(public_export_job(&job))
    }

    pub fn update_export_job(
        &self,
        id: &str,
        body: &Value,
        actor: &str,
    ) -> Result<Value, InfraError> {
        let key = secrets::load_or_create_key(&self.data_dir).map_err(InfraError::Io)?;
        let mut data = self.data.lock().unwrap();
        let index = data
            .export_jobs
            .iter()
            .position(|job| job.get("id").and_then(Value::as_str) == Some(id))
            .ok_or_else(|| InfraError::NotFound("Regra de exportação não encontrada.".into()))?;
        let mut next = data.clone();
        let mut job = next.export_jobs[index].clone();
        apply_export_job_patch(&mut job, body, &key)?;
        next.export_jobs[index] = job.clone();
        self.save(&next)?;
        *data = next;
        drop(data);
        self.audit(actor, "export.update", None, "ok", json!({ "job_id": id }));
        Ok(public_export_job(&job))
    }

    pub fn delete_export_job(&self, id: &str, actor: &str) -> Result<(), InfraError> {
        let mut data = self.data.lock().unwrap();
        let before = data.export_jobs.len();
        let mut next = data.clone();
        next.export_jobs
            .retain(|job| job.get("id").and_then(Value::as_str) != Some(id));
        if next.export_jobs.len() == before {
            return Err(InfraError::NotFound(
                "Regra de exportação não encontrada.".into(),
            ));
        }
        self.save(&next)?;
        *data = next;
        drop(data);
        self.audit(actor, "export.delete", None, "ok", json!({ "job_id": id }));
        Ok(())
    }

    /// Executa uma regra sob demanda. Destino `download` devolve o conteúdo na
    /// resposta; destino `https` faz POST autenticado com timeout e limite de
    /// tamanho. O token nunca aparece em logs ou na resposta.
    pub async fn run_export_job(
        &self,
        id: &str,
        system_info: &Value,
        actor: &str,
    ) -> Result<Value, InfraError> {
        let job = {
            let data = self.data.lock().unwrap();
            data.export_jobs
                .iter()
                .find(|job| job.get("id").and_then(Value::as_str) == Some(id))
                .cloned()
                .ok_or_else(|| InfraError::NotFound("Regra de exportação não encontrada.".into()))?
        };
        self.execute_export_job(&job, system_info, actor).await
    }

    pub async fn run_due_export_jobs(&self, system_info: &Value) {
        let due = {
            let data = self.data.lock().unwrap();
            let now = now_secs();
            data.export_jobs
                .iter()
                .filter(|job| job.get("enabled").and_then(Value::as_bool) == Some(true))
                .filter(|job| {
                    let interval = job
                        .get("interval_secs")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if interval == 0 {
                        return false;
                    }
                    let last = job
                        .get("last_run_at")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    now - last >= interval as i64
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        for job in due {
            let result = self.execute_export_job(&job, system_info, "scheduler").await;
            if let Err(error) = result {
                eprintln!("aviso: exportação agendada falhou: {}", error.message());
            }
        }
    }

    async fn execute_export_job(
        &self,
        job: &Value,
        system_info: &Value,
        actor: &str,
    ) -> Result<Value, InfraError> {
        let id = job.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let format = job
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("json");
        let nodes = job.get("nodes").and_then(Value::as_array).map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        });
        let body = match format {
            "csv" => self.export_csv(nodes.as_deref()),
            "prometheus" => self.prometheus(system_info),
            _ => {
                let bundle = self.export_bundle(nodes.as_deref(), system_info);
                serde_json::to_string_pretty(&bundle)
                    .map_err(|exc| InfraError::Io(format!("falha ao serializar exportação: {exc}")))?
            }
        };
        let content_type = match format {
            "csv" => "text/csv; charset=utf-8",
            "prometheus" => "text/plain; version=0.0.4; charset=utf-8",
            _ => "application/json; charset=utf-8",
        };
        let destination = job
            .get("destination")
            .and_then(Value::as_str)
            .unwrap_or("download");
        let mut delivered = false;
        let mut detail = String::from("conteúdo gerado para download");
        if destination == "https" {
            let url = job.get("url").and_then(Value::as_str).unwrap_or("");
            let url = clean_webhook_url(url).map_err(InfraError::Invalid)?;
            let mut request = reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .connect_timeout(Duration::from_secs(8))
                // Redirecionamentos poderiam vazar o token para outro host ou
                // rebaixar a conexão; o destino validado precisa responder ele
                // mesmo.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|exc| InfraError::Io(format!("cliente HTTP da exportação: {exc}")))?
                .post(url)
                .header("Content-Type", content_type)
                .header("User-Agent", format!("cobaltdeck/{}", env!("CARGO_PKG_VERSION")))
                .body(body.clone());
            if let Some(enc) = job.get("auth_token_enc").and_then(Value::as_str) {
                if !enc.is_empty() {
                    let token = self.decrypt_secret(enc)?;
                    request = request.bearer_auth(token);
                }
            }
            let response = request
                .send()
                .await
                .map_err(|exc| InfraError::Io(format!("falha ao entregar exportação: {exc}")))?;
            delivered = response.status().is_success();
            detail = format!("destino respondeu HTTP {}", response.status());
            if !delivered {
                self.finish_export_run(&id, "error", &detail, body.len(), false);
                self.record_event(
                    None,
                    "export",
                    "error",
                    &format!("Exportação {id} falhou: {detail}"),
                    Value::Null,
                );
                return Err(InfraError::Io(format!("Exportação recusada: {detail}")));
            }
        }
        self.finish_export_run(&id, "ok", &detail, body.len(), delivered);
        self.audit(
            actor,
            "export.run",
            None,
            "ok",
            json!({ "job_id": id, "format": format, "bytes": body.len(), "delivered": delivered }),
        );
        Ok(json!({
            "job_id": id,
            "format": format,
            "content_type": content_type,
            "bytes": body.len(),
            "delivered": delivered,
            "detail": detail,
            "content": if destination == "download" { Value::String(body) } else { Value::Null },
        }))
    }

    fn finish_export_run(&self, id: &str, result: &str, detail: &str, bytes: usize, delivered: bool) {
        let mut data = self.data.lock().unwrap();
        if let Some(index) = data
            .export_jobs
            .iter()
            .position(|job| job.get("id").and_then(Value::as_str) == Some(id))
        {
            let mut next = data.clone();
            if let Some(job) = next.export_jobs.get_mut(index) {
                job["last_run_at"] = json!(now_secs());
                job["last_result"] = json!({
                    "result": result,
                    "detail": detail,
                    "bytes": bytes,
                    "delivered": delivered,
                });
            }
            if self.save(&next).is_ok() {
                *data = next;
            }
        }
    }

    // ---------------------------------------------------------------------
    // Workloads (Docker, Proxmox, libvirt)
    // ---------------------------------------------------------------------

    pub async fn workloads_json(
        &self,
        id: &str,
        system_info: &Value,
    ) -> Result<Value, InfraError> {
        let (node, local) = self.node_runtime(id, system_info)?;
        let now = now_secs();
        let status = node_status(&node, now, self.stale_after());
        let mut vms: Vec<Value> = Vec::new();
        let mut containers: Vec<Value> = Vec::new();
        let mut connectors = serde_json::Map::new();
        let mut storage = json!({ "docker_volumes": null, "proxmox": null, "libvirt": null });
        let mut tasks: Vec<Value> = Vec::new();
        let mut notes: Vec<String> = Vec::new();

        if node.connections.docker.enabled {
            if local {
                let socket = node.connections.docker.socket.as_str();
                match docker::list_containers(socket).await {
                    Ok(list) => {
                        let stats = futures_util::future::join_all(
                            list.iter()
                                .filter(|item| item.state == "running")
                                .take(20)
                                .map(|item| docker::stats(socket, &item.id)),
                        )
                        .await;
                        let mut list = list;
                        for (index, stat) in stats.into_iter().enumerate() {
                            if let Ok((cpu, used, limit)) = stat {
                                if let Some(item) = list.get_mut(index) {
                                    item.cpu_pct = cpu;
                                    item.mem_used = used;
                                    item.mem_limit = limit;
                                }
                            }
                        }
                        containers.extend(list.iter().map(docker_container_json));
                        connectors.insert(
                            "docker".into(),
                            json!({ "available": true, "runtime": "docker", "error": null }),
                        );
                        let volumes = docker::list_volumes(socket).await;
                        let networks = docker::list_networks(socket).await;
                        storage["docker_volumes"] = match volumes {
                            Ok(value) => value.get("Volumes").cloned().unwrap_or(Value::Null),
                            Err(error) => {
                                notes.push(format!("Volumes Docker indisponíveis: {error}"));
                                Value::Null
                            }
                        };
                        storage["docker_networks"] = match networks {
                            Ok(value) => value,
                            Err(error) => {
                                notes.push(format!("Redes Docker indisponíveis: {error}"));
                                Value::Null
                            }
                        };
                    }
                    Err(error) => {
                        connectors.insert(
                            "docker".into(),
                            json!({ "available": false, "runtime": "docker", "error": error }),
                        );
                    }
                }
            } else if let Some(snapshot) = self.workloads_for(id) {
                let items = snapshot
                    .get("containers")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for mut item in items {
                    if item.get("console").is_none() {
                        item["console"] = proxmox::console_unavailable();
                    }
                    if item.get("runtime").is_none() {
                        item["runtime"] = json!("docker");
                    }
                    if item.get("kind").is_none() {
                        item["kind"] = json!("container");
                    }
                    containers.push(item);
                }
                connectors.insert(
                    "docker".into(),
                    json!({
                        "available": snapshot.get("docker_available").and_then(Value::as_bool).unwrap_or(false),
                        "runtime": "docker",
                        "error": snapshot.get("error").cloned().unwrap_or(Value::Null),
                        "source": "agent",
                    }),
                );
            } else {
                connectors.insert(
                    "docker".into(),
                    json!({
                        "available": false,
                        "runtime": "docker",
                        "error": "O Agent ainda não reportou containers deste Node.",
                    }),
                );
            }
        }

        if node.connections.proxmox.enabled {
            match self.proxmox_client(&node.connections.proxmox) {
                Ok(client) => match client.inventory().await {
                    Ok(inventory) => {
                        vms.extend(inventory["vms"].as_array().cloned().unwrap_or_default());
                        containers
                            .extend(inventory["containers"].as_array().cloned().unwrap_or_default());
                        storage["proxmox"] = inventory["storage"].clone();
                        tasks = inventory["tasks"].as_array().cloned().unwrap_or_default();
                        connectors.insert(
                            "proxmox".into(),
                            json!({ "available": true, "runtime": "proxmox", "error": null }),
                        );
                    }
                    Err(error) => {
                        connectors.insert(
                            "proxmox".into(),
                            json!({ "available": false, "runtime": "proxmox", "error": error }),
                        );
                    }
                },
                Err(error) => {
                    connectors.insert(
                        "proxmox".into(),
                        json!({ "available": false, "runtime": "proxmox", "error": error.message() }),
                    );
                }
            }
        }

        if node.connections.libvirt.enabled {
            if local {
                let uri = node.connections.libvirt.uri.as_str();
                match libvirt::list_domains(uri).await {
                    Ok(list) => {
                        vms.extend(list);
                        connectors.insert(
                            "libvirt".into(),
                            json!({ "available": true, "runtime": "libvirt", "error": null }),
                        );
                        storage["libvirt"] = libvirt::storage(uri).await.unwrap_or(Value::Null);
                    }
                    Err(error) => {
                        connectors.insert(
                            "libvirt".into(),
                            json!({ "available": false, "runtime": "libvirt", "error": error }),
                        );
                    }
                }
            } else {
                connectors.insert(
                    "libvirt".into(),
                    json!({
                        "available": false,
                        "runtime": "libvirt",
                        "error": "libvirt remoto não é executado pelo Master; instale um Agent com acesso local ao libvirt.",
                    }),
                );
                notes.push(
                    "libvirt remoto exige execução local no Node; o Master não abre SSH nem socket libvirt pela rede."
                        .into(),
                );
            }
        }

        Ok(json!({
            "node_id": id,
            "generated_at": now,
            "node_status": status,
            "stale": !matches!(status, "online"),
            "connectors": connectors,
            "vms": vms,
            "containers": containers,
            "storage": storage,
            "tasks": tasks,
            "operations": self.operation_results_for(id),
            "console": proxmox::console_unavailable(),
            "notes": notes,
        }))
    }

    fn proxmox_client(
        &self,
        connection: &super::model::ProxmoxConnection,
    ) -> Result<proxmox::ProxmoxClient, InfraError> {
        let secret = self.decrypt_secret(&connection.token_secret_enc)?;
        proxmox::ProxmoxClient::new(
            &connection.url,
            &connection.token_id,
            &secret,
            connection.ca_cert.as_deref(),
        )
        .map_err(InfraError::Invalid)
    }

    fn stale_after(&self) -> u64 {
        self.data.lock().unwrap().settings.stale_after_secs
    }

    pub async fn operation(
        &self,
        id: &str,
        body: &Value,
        actor: &str,
        system_info: &Value,
    ) -> Result<Value, InfraError> {
        let obj = body
            .as_object()
            .ok_or_else(|| InfraError::Invalid("Corpo JSON inválido.".into()))?;
        let runtime = obj
            .get("runtime")
            .and_then(Value::as_str)
            .ok_or_else(|| InfraError::Invalid("runtime é obrigatório.".into()))?;
        let action = obj
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| InfraError::Invalid("action é obrigatória.".into()))?;
        let workload_id = obj
            .get("workload_id")
            .and_then(Value::as_str)
            .ok_or_else(|| InfraError::Invalid("workload_id é obrigatório.".into()))?;
        if !matches!(runtime, "docker" | "proxmox" | "libvirt") {
            return Err(InfraError::Invalid(
                "runtime deve ser docker, proxmox ou libvirt.".into(),
            ));
        }
        let allowed: &[&str] = match runtime {
            "docker" => &["start", "stop", "restart", "pause", "unpause"],
            "proxmox" => &["start", "stop", "shutdown", "reboot"],
            _ => &["start", "shutdown", "reboot", "destroy"],
        };
        if !allowed.contains(&action) {
            return Err(InfraError::Invalid(
                "Operação não permitida para este runtime.".into(),
            ));
        }
        let destructive = matches!(
            action,
            "stop" | "restart" | "shutdown" | "reboot" | "destroy" | "off" | "reset"
        );
        if destructive && obj.get("confirm").and_then(Value::as_bool) != Some(true) {
            return Err(InfraError::Invalid(
                "Confirme explicitamente a operação destrutiva.".into(),
            ));
        }
        let (node, local) = self.node_runtime(id, system_info)?;
        if !node.enabled {
            return Err(InfraError::Forbidden("Node desabilitado.".into()));
        }
        let now = now_secs();
        let result = match runtime {
            "docker" => {
                if !node.connections.docker.enabled {
                    return Err(InfraError::Invalid(
                        "Conector Docker não está habilitado neste Node.".into(),
                    ));
                }
                if local {
                    docker::action(&node.connections.docker.socket, workload_id, action)
                        .await
                        .map(|_| json!({ "ok": true, "executed": "master" }))
                        .map_err(InfraError::Io)?
                } else {
                    self.queue_agent_operation(id, "container", "docker", workload_id, action, None, now)
                }
            }
            "libvirt" => {
                if !node.connections.libvirt.enabled {
                    return Err(InfraError::Invalid(
                        "Conector libvirt não está habilitado neste Node.".into(),
                    ));
                }
                if !local {
                    return Err(InfraError::Invalid(
                        "Ciclo de vida libvirt remoto não é executado nesta versão: o Master não abre SSH nem socket libvirt. Use um conector Proxmox via API ou execute a operação no Node local.".into(),
                    ));
                }
                libvirt::lifecycle(&node.connections.libvirt.uri, workload_id, action)
                    .await
                    .map(|_| json!({ "ok": true, "executed": "master" }))
                    .map_err(InfraError::Io)?
            }
            _ => {
                if !node.connections.proxmox.enabled {
                    return Err(InfraError::Invalid(
                        "Conector Proxmox não está habilitado neste Node.".into(),
                    ));
                }
                let cluster_node = obj
                    .get("cluster_node")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        InfraError::Invalid("cluster_node é obrigatório para Proxmox.".into())
                    })?;
                let vmid = obj
                    .get("vmid")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| InfraError::Invalid("vmid é obrigatório para Proxmox.".into()))?;
                let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("qemu");
                let kind = if kind == "lxc" { "lxc" } else { "qemu" };
                let client = self.proxmox_client(&node.connections.proxmox)?;
                client
                    .lifecycle(cluster_node, kind, vmid, action)
                    .await
                    .map_err(InfraError::Io)?
            }
        };
        self.audit(
            actor,
            "workload.operation",
            Some(id),
            "ok",
            json!({ "runtime": runtime, "action": action, "workload_id": workload_id }),
        );
        self.record_event(
            Some(id),
            "operation",
            "info",
            &format!("Operação {action} em {runtime}/{workload_id} solicitada por {actor}."),
            json!({ "runtime": runtime, "action": action }),
        );
        Ok(json!({
            "node_id": id,
            "runtime": runtime,
            "action": action,
            "workload_id": workload_id,
            "result": result,
        }))
    }

    fn queue_agent_operation(
        &self,
        node_id: &str,
        kind: &str,
        runtime: &str,
        workload_id: &str,
        action: &str,
        cluster_node: Option<&str>,
        now: i64,
    ) -> Value {
        let mut bytes = [0u8; 8];
        rand::thread_rng().fill_bytes(&mut bytes);
        let operation_id = format!(
            "op_{}",
            bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        self.enqueue_operation(
            node_id,
            json!({
                "id": operation_id,
                "kind": kind,
                "runtime": runtime,
                "workload_id": workload_id,
                "action": action,
                "node": cluster_node,
                "issued_at": now,
            }),
        );
        json!({
            "queued": true,
            "operation_id": operation_id,
            "detail": "Operação enfileirada para o próximo contato do Agent; o resultado aparecerá na auditoria.",
        })
    }

    // ---------------------------------------------------------------------
    // Power Management
    // ---------------------------------------------------------------------

    pub async fn power_status(
        &self,
        id: &str,
        system_info: &Value,
    ) -> Result<Value, InfraError> {
        let (node, _local) = self.node_runtime(id, system_info)?;
        let now = now_secs();
        let os_status = node_status(&node, now, self.stale_after());
        let mut power_status = "unknown".to_string();
        let mut method = "none".to_string();
        let mut detail = "Nenhum método de energia configurado para este Node.".to_string();
        let mut health = Value::Null;
        if node.connections.redfish.enabled {
            method = "redfish".into();
            let password = self.decrypt_secret(&node.connections.redfish.password_enc)?;
            match power::RedfishClient::new(
                &node.connections.redfish.url,
                &node.connections.redfish.username,
                &password,
                node.connections.redfish.ca_cert.as_deref(),
            ) {
                Ok(client) => match client.status().await {
                    Ok(status) => {
                        power_status = status["power"].as_str().unwrap_or("unknown").into();
                        health = status["health"].clone();
                        detail = "Estado consultado via Redfish.".into();
                    }
                    Err(error) => detail = format!("Redfish indisponível: {error}"),
                },
                Err(error) => detail = error,
            }
        } else if node.connections.ipmi.enabled {
            method = "ipmi".into();
            let password = self.decrypt_secret(&node.connections.ipmi.password_enc)?;
            match power::ipmi_status(
                &node.connections.ipmi.host,
                &node.connections.ipmi.username,
                &password,
                node.connections.ipmi.interface.as_deref(),
            )
            .await
            {
                Ok(status) => {
                    power_status = status["power"].as_str().unwrap_or("unknown").into();
                    detail = status["detail"].as_str().unwrap_or("").to_string();
                }
                Err(error) => detail = format!("IPMI indisponível: {error}"),
            }
        } else if node.connections.wol.enabled {
            method = "wol".into();
            detail = "Wake-on-LAN configurado; o estado de energia não é legível por este método.".into();
        }
        Ok(json!({
            "node_id": id,
            "checked_at": now,
            "os_status": os_status,
            "connection_status": os_status,
            "power_status": power_status,
            "method": method,
            "health": health,
            "detail": detail,
            "available": method != "none",
            "actions": power_actions(&node.connections),
            "wol": {
                "enabled": node.connections.wol.enabled,
                "mac": node.connections.wol.mac,
                "broadcast": node.connections.wol.broadcast,
                "secure_on": node.connections.wol.secure_on,
                "configured": !node.connections.wol.secure_password_enc.is_empty(),
            },
        }))
    }

    pub async fn power_action(
        &self,
        id: &str,
        body: &Value,
        actor: &str,
        system_info: &Value,
    ) -> Result<Value, InfraError> {
        let obj = body
            .as_object()
            .ok_or_else(|| InfraError::Invalid("Corpo JSON inválido.".into()))?;
        let action = obj
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| InfraError::Invalid("action é obrigatória.".into()))?;
        if !matches!(action, "status" | "on" | "shutdown" | "reboot" | "off" | "reset" | "wol") {
            return Err(InfraError::Invalid("Ação de energia não permitida.".into()));
        }
        if matches!(action, "shutdown" | "reboot" | "off" | "reset")
            && obj.get("confirm").and_then(Value::as_bool) != Some(true)
        {
            return Err(InfraError::Invalid(
                "Confirme explicitamente a ação de energia destrutiva.".into(),
            ));
        }
        let (node, _local) = self.node_runtime(id, system_info)?;
        if !node.enabled {
            return Err(InfraError::Forbidden("Node desabilitado.".into()));
        }
        if action == "status" {
            return self.power_status(id, system_info).await;
        }
        let result = if action == "wol" {
            if !node.connections.wol.enabled || node.connections.wol.mac.is_empty() {
                return Err(InfraError::Invalid(
                    "Wake-on-LAN não está configurado neste Node.".into(),
                ));
            }
            let password = if node.connections.wol.secure_password_enc.is_empty() {
                None
            } else {
                Some(self.decrypt_secret(&node.connections.wol.secure_password_enc)?)
            };
            power::send_wol(
                &node.connections.wol.mac,
                &node.connections.wol.broadcast,
                password.as_deref().map(str::as_bytes),
            )
            .await
            .map_err(InfraError::Io)?
        } else if node.connections.redfish.enabled {
            let password = self.decrypt_secret(&node.connections.redfish.password_enc)?;
            let client = power::RedfishClient::new(
                &node.connections.redfish.url,
                &node.connections.redfish.username,
                &password,
                node.connections.redfish.ca_cert.as_deref(),
            )
            .map_err(InfraError::Invalid)?;
            client.action(action).await.map_err(InfraError::Io)?
        } else if node.connections.ipmi.enabled {
            let password = self.decrypt_secret(&node.connections.ipmi.password_enc)?;
            power::ipmi_action(
                &node.connections.ipmi.host,
                &node.connections.ipmi.username,
                &password,
                node.connections.ipmi.interface.as_deref(),
                action,
            )
            .await
            .map_err(InfraError::Io)?
        } else {
            return Err(InfraError::Invalid(
                "Nenhum método de energia compatível está configurado neste Node.".into(),
            ));
        };
        self.audit(
            actor,
            "power.action",
            Some(id),
            "ok",
            json!({ "action": action }),
        );
        self.record_event(
            Some(id),
            "power",
            "warning",
            &format!("Ação de energia {action} executada por {actor}."),
            json!({ "action": action }),
        );
        Ok(json!({
            "node_id": id,
            "action": action,
            "result": result,
        }))
    }

    /// Auditoria append-only com uma rotação por tamanho. Nunca recebe tokens,
    /// senhas ou outros segredos nos detalhes.
    pub fn audit(
        &self,
        actor: &str,
        action: &str,
        node_id: Option<&str>,
        result: &str,
        details: Value,
    ) {
        let line = json!({
            "at": now_secs(),
            "actor": actor,
            "action": action,
            "node_id": node_id,
            "result": result,
            "details": details,
        });
        if let Ok(meta) = fs::metadata(&self.audit_path) {
            if meta.len() >= AUDIT_MAX_BYTES {
                let rotated = self.audit_path.with_extension("jsonl.1");
                let _ = fs::remove_file(&rotated);
                if let Err(exc) = fs::rename(&self.audit_path, &rotated) {
                    eprintln!(
                        "aviso: não foi possível rotacionar a auditoria de infraestrutura: {exc}"
                    );
                }
            }
        }
        match fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.audit_path)
        {
            Ok(mut file) => {
                if let Err(exc) = writeln!(file, "{line}") {
                    eprintln!(
                        "aviso: não foi possível gravar a auditoria de infraestrutura: {exc}"
                    );
                }
            }
            Err(exc) => {
                eprintln!("aviso: não foi possível abrir a auditoria de infraestrutura: {exc}")
            }
        }
    }
}

fn local_node_with(data: &StoreFile, system_info: &Value, now: i64) -> Node {
    let mut node = local_node(system_info, now);
    node.connections = data.local_connections.clone();
    node
}

fn data_retention(data: &Mutex<StoreFile>) -> u64 {
    data.lock().unwrap().settings.retention_hours
}

fn docker_container_json(container: &docker::Container) -> Value {
    json!({
        "id": format!("docker:{}", container.id),
        "external_id": container.id,
        "name": container.name,
        "kind": "container",
        "runtime": "docker",
        "image": container.image,
        "state": container.state,
        "status": container.status,
        "created": container.created,
        "ports": container.ports,
        "networks": container.networks,
        "cpu_pct": container.cpu_pct,
        "mem_used": container.mem_used,
        "mem_limit": container.mem_limit,
        "mounts": container.mounts,
        "console": proxmox::console_unavailable(),
    })
}

fn power_actions(connection: &NodeConnections) -> Vec<&'static str> {
    let mut actions = Vec::new();
    if connection.redfish.enabled || connection.ipmi.enabled {
        actions.extend(["status", "on", "shutdown", "reboot", "off", "reset"]);
    } else if connection.wol.enabled {
        actions.extend(["wol"]);
    }
    actions
}

fn public_export_job(job: &Value) -> Value {
    let mut value = job.clone();
    if let Some(object) = value.as_object_mut() {
        let configured = object
            .get("auth_token_enc")
            .and_then(Value::as_str)
            .map(|value| !value.is_empty())
            .unwrap_or(false);
        object.remove("auth_token_enc");
        object.remove("auth_token");
        object.insert("auth_configured".into(), json!(configured));
    }
    value
}

fn build_export_job(body: &Value, key: &[u8; 32], _index: usize) -> Result<Value, InfraError> {
    let obj = body
        .as_object()
        .ok_or_else(|| InfraError::Invalid("Corpo JSON inválido.".into()))?;
    let name = clean_export_name(
        obj.get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| InfraError::Invalid("name: informe o nome da regra.".into()))?,
    )?;
    let mut id_bytes = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut id_bytes);
    let id = format!(
        "ex_{}",
        id_bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    let mut job = json!({
        "id": id,
        "name": name,
        "nodes": [],
        "format": "json",
        "destination": "download",
        "url": "",
        "auth_token_enc": "",
        "interval_secs": 0,
        "enabled": true,
        "created_at": now_secs(),
        "last_run_at": 0,
        "last_result": Value::Null,
    });
    apply_export_job_patch(&mut job, body, key)?;
    Ok(job)
}

fn apply_export_job_patch(
    job: &mut Value,
    body: &Value,
    key: &[u8; 32],
) -> Result<(), InfraError> {
    let obj = body
        .as_object()
        .ok_or_else(|| InfraError::Invalid("Corpo JSON inválido.".into()))?;
    let object = job
        .as_object_mut()
        .ok_or_else(|| InfraError::Io("regra de exportação inválida".into()))?;
    if let Some(name) = obj.get("name") {
        object.insert(
            "name".into(),
            json!(clean_export_name(name.as_str().ok_or_else(|| {
                InfraError::Invalid("name deve ser texto.".into())
            })?)?),
        );
    }
    if let Some(nodes) = obj.get("nodes") {
        let list = nodes
            .as_array()
            .ok_or_else(|| InfraError::Invalid("nodes deve ser uma lista.".into()))?;
        if list.len() > 256 {
            return Err(InfraError::Invalid("nodes excede o limite de 256 itens.".into()));
        }
        let mut parsed = Vec::new();
        for node in list {
            let id = node
                .as_str()
                .ok_or_else(|| InfraError::Invalid("nodes deve conter IDs de texto.".into()))?;
            if id.is_empty()
                || id.len() > 64
                || !id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            {
                return Err(InfraError::Invalid("nodes contém um ID inválido.".into()));
            }
            parsed.push(id.to_string());
        }
        object.insert("nodes".into(), json!(parsed));
    }
    if let Some(format) = obj.get("format") {
        let format = format
            .as_str()
            .ok_or_else(|| InfraError::Invalid("format deve ser texto.".into()))?;
        if !matches!(format, "json" | "csv" | "prometheus") {
            return Err(InfraError::Invalid(
                "format deve ser json, csv ou prometheus.".into(),
            ));
        }
        object.insert("format".into(), json!(format));
    }
    if let Some(destination) = obj.get("destination") {
        let destination = destination
            .as_str()
            .ok_or_else(|| InfraError::Invalid("destination deve ser texto.".into()))?;
        if !matches!(destination, "download" | "https") {
            return Err(InfraError::Invalid(
                "destination deve ser download ou https.".into(),
            ));
        }
        object.insert("destination".into(), json!(destination));
    }
    if let Some(url) = obj.get("url") {
        let url = url
            .as_str()
            .ok_or_else(|| InfraError::Invalid("url deve ser texto.".into()))?;
        if url.trim().is_empty() {
            object.insert("url".into(), json!(""));
        } else {
            object.insert(
                "url".into(),
                json!(clean_webhook_url(url).map_err(InfraError::Invalid)?),
            );
        }
    }
    if obj.get("clear_auth").and_then(Value::as_bool) == Some(true) {
        object.insert("auth_token_enc".into(), json!(""));
    }
    if let Some(token) = obj.get("auth_token") {
        match token {
            Value::Null => {
                object.insert("auth_token_enc".into(), json!(""));
            }
            Value::String(raw) if raw.is_empty() => {}
            Value::String(raw) => {
                let secret = clean_secret(raw, "auth_token").map_err(InfraError::Invalid)?;
                object.insert(
                    "auth_token_enc".into(),
                    json!(secrets::encrypt(key, &secret).map_err(InfraError::Io)?),
                );
            }
            _ => return Err(InfraError::Invalid("auth_token deve ser texto.".into())),
        }
    }
    if let Some(interval) = obj.get("interval_secs") {
        let interval = interval
            .as_u64()
            .ok_or_else(|| InfraError::Invalid("interval_secs deve ser inteiro.".into()))?;
        if interval > 86_400 {
            return Err(InfraError::Invalid(
                "interval_secs deve ser no máximo 86400.".into(),
            ));
        }
        object.insert("interval_secs".into(), json!(interval));
    }
    if let Some(enabled) = obj.get("enabled") {
        object.insert(
            "enabled".into(),
            json!(enabled
                .as_bool()
                .ok_or_else(|| InfraError::Invalid("enabled deve ser booleano.".into()))?),
        );
    }
    if object.get("destination").and_then(Value::as_str) == Some("https")
        && object
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
    {
        return Err(InfraError::Invalid(
            "url: informe o destino HTTPS da exportação.".into(),
        ));
    }
    Ok(())
}

fn clean_export_name(raw: &str) -> Result<String, InfraError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err(InfraError::Invalid(
            "name: use de 1 a 64 caracteres sem controles.".into(),
        ));
    }
    Ok(name.to_string())
}

fn clean_webhook_url(raw: &str) -> Result<String, String> {
    let value = raw.trim();
    if value.is_empty() || value.len() > 2048 || value.chars().any(char::is_control) {
        return Err("URL de destino inválida.".into());
    }
    let url = reqwest::Url::parse(value).map_err(|_| "URL de destino inválida.".to_string())?;
    if url.scheme() != "https" {
        return Err("O destino da exportação exige HTTPS.".into());
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.host_str().is_none()
    {
        return Err(
            "URL de destino não pode conter usuário, senha, query ou fragmento.".into(),
        );
    }
    Ok(value.to_string())
}


fn metric_summary(point: &MetricPoint) -> Value {
    let storage_total = point
        .metrics
        .disks
        .iter()
        .fold(0u64, |total, disk| total.saturating_add(disk.total_bytes));
    let storage_used = point
        .metrics
        .disks
        .iter()
        .fold(0u64, |total, disk| total.saturating_add(disk.used_bytes));
    json!({
        "received_at": point.received_at,
        "sent_at": point.sent_at,
        "cpu_pct": (point.metrics.cpu_pct * 10.0).round() / 10.0,
        "ram_used": point.metrics.ram_used,
        "ram_total": point.metrics.ram_total,
        "ram_pct": if point.metrics.ram_total > 0 {
            (point.metrics.ram_used as f64 / point.metrics.ram_total as f64 * 1000.0).round() / 10.0
        } else {
            0.0
        },
        "load": point.metrics.load,
        "uptime_secs": point.metrics.uptime_secs,
        "net_up_bps": point.metrics.net_up_bps,
        "net_down_bps": point.metrics.net_down_bps,
        "storage_total_bytes": storage_total,
        "storage_used_bytes": storage_used,
        "disks": point.metrics.disks.len(),
    })
}

fn new_agent_token(prefix: &str) -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!(
        "{prefix}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

fn agent_token_hash(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

/// Comparação em tempo constante, como a autenticação existente do painel.
fn secure_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in a.iter().zip(b.iter()) {
        diff |= left ^ right;
    }
    diff == 0
}

fn sanitize(mut data: StoreFile) -> StoreFile {
    if data.version == 0 {
        data.version = SCHEMA_VERSION;
    }
    let mut seen = HashSet::new();
    data.nodes.retain(|node| {
        !node.id.trim().is_empty()
            && node.id != LOCAL_NODE_ID
            && node.kind != "master"
            && seen.insert(node.id.clone())
    });
    for node in &mut data.nodes {
        node.kind = "remote".into();
        if node.platform.trim().is_empty() {
            node.platform = "linux".into();
        }
        node.connections = node.connections.clone().sanitized();
    }
    data.roles.retain(|user, role| {
        !user.trim().is_empty()
            && user.len() <= 128
            && matches!(role.as_str(), "viewer" | "operator" | "admin")
    });
    data.local_connections = data.local_connections.clone().sanitized();
    data
}

fn optional_platform(value: Option<&Value>) -> Result<String, InfraError> {
    match value {
        None | Some(Value::Null) => Ok("linux".into()),
        Some(value) => clean_platform(
            value
                .as_str()
                .ok_or_else(|| InfraError::Invalid("platform deve ser texto.".into()))?,
        )
        .map_err(InfraError::Invalid),
    }
}

fn clean_user(raw: &str) -> Result<String, InfraError> {
    let user = raw.trim();
    if user.is_empty() || user.chars().count() > 128 || user.chars().any(char::is_control) {
        return Err(InfraError::Invalid("user inválido.".into()));
    }
    Ok(user.to_string())
}

fn clean_role(value: &Value) -> Result<String, InfraError> {
    let role = value
        .as_str()
        .ok_or_else(|| InfraError::Invalid("role deve ser viewer, operator ou admin.".into()))?;
    if !matches!(role, "viewer" | "operator" | "admin") {
        return Err(InfraError::Invalid(
            "role deve ser viewer, operator ou admin.".into(),
        ));
    }
    Ok(role.to_string())
}

fn optional_enabled(value: Option<&Value>, default: bool) -> Result<bool, InfraError> {
    match value {
        None => Ok(default),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| InfraError::Invalid("enabled deve ser verdadeiro ou falso.".into())),
    }
}

/// Aplica um PATCH parcial em `connections`. Campos ausentes são preservados;
/// `null` reseta apenas aquele conector. Segredos chegam em texto (TLS), são
/// cifrados imediatamente com a chave do Master e nunca voltam na resposta.
fn apply_connection_patch(
    conns: &mut NodeConnections,
    value: &Value,
    key: &[u8; 32],
) -> Result<(), InfraError> {
    let obj = value
        .as_object()
        .ok_or_else(|| InfraError::Invalid("connections deve ser um objeto.".into()))?;

    if let Some(section) = obj.get("docker") {
        if section.is_null() {
            conns.docker = Default::default();
        } else {
            let section = section.as_object().ok_or_else(|| {
                InfraError::Invalid("connections.docker deve ser um objeto.".into())
            })?;
            if let Some(enabled) = section.get("enabled") {
                conns.docker.enabled = enabled.as_bool().ok_or_else(|| {
                    InfraError::Invalid("connections.docker.enabled deve ser booleano.".into())
                })?;
            }
            if let Some(socket) = section.get("socket") {
                let socket = socket.as_str().ok_or_else(|| {
                    InfraError::Invalid("connections.docker.socket deve ser texto.".into())
                })?;
                conns.docker.socket = clean_socket(socket).map_err(InfraError::Invalid)?;
            }
        }
    }

    if let Some(section) = obj.get("proxmox") {
        if section.is_null() {
            conns.proxmox = Default::default();
        } else {
            let section = section.as_object().ok_or_else(|| {
                InfraError::Invalid("connections.proxmox deve ser um objeto.".into())
            })?;
            if let Some(enabled) = section.get("enabled") {
                conns.proxmox.enabled = enabled.as_bool().ok_or_else(|| {
                    InfraError::Invalid("connections.proxmox.enabled deve ser booleano.".into())
                })?;
            }
            if let Some(url) = section.get("url") {
                let url = url.as_str().ok_or_else(|| {
                    InfraError::Invalid("connections.proxmox.url deve ser texto.".into())
                })?;
                if url.trim().is_empty() {
                    conns.proxmox.url.clear();
                } else {
                    conns.proxmox.url = clean_api_url(url, "connections.proxmox.url")
                        .map_err(InfraError::Invalid)?;
                }
            }
            if let Some(token_id) = section.get("token_id") {
                conns.proxmox.token_id = clean_optional_text(
                    token_id,
                    "connections.proxmox.token_id",
                    256,
                )?;
            }
            if let Some(ca) = section.get("ca_cert") {
                conns.proxmox.ca_cert = clean_ca_cert(ca, "connections.proxmox.ca_cert")?;
            }
            apply_secret_patch(
                &mut conns.proxmox.token_secret_enc,
                section,
                &["token_secret", "secret"],
                "connections.proxmox",
                key,
            )?;
            if conns.proxmox.enabled {
                if conns.proxmox.url.is_empty() || conns.proxmox.token_id.is_empty() {
                    return Err(InfraError::Invalid(
                        "connections.proxmox: informe url e token_id antes de habilitar.".into(),
                    ));
                }
                if conns.proxmox.token_secret_enc.is_empty() {
                    return Err(InfraError::Invalid(
                        "connections.proxmox: informe token_secret antes de habilitar.".into(),
                    ));
                }
            }
        }
    }

    if let Some(section) = obj.get("libvirt") {
        if section.is_null() {
            conns.libvirt = Default::default();
        } else {
            let section = section.as_object().ok_or_else(|| {
                InfraError::Invalid("connections.libvirt deve ser um objeto.".into())
            })?;
            if let Some(enabled) = section.get("enabled") {
                conns.libvirt.enabled = enabled.as_bool().ok_or_else(|| {
                    InfraError::Invalid("connections.libvirt.enabled deve ser booleano.".into())
                })?;
            }
            if let Some(uri) = section.get("uri") {
                let uri = uri.as_str().ok_or_else(|| {
                    InfraError::Invalid("connections.libvirt.uri deve ser texto.".into())
                })?;
                conns.libvirt.uri = clean_libvirt_uri(uri).map_err(InfraError::Invalid)?;
            }
        }
    }

    if let Some(section) = obj.get("ipmi") {
        if section.is_null() {
            conns.ipmi = Default::default();
        } else {
            let section = section
                .as_object()
                .ok_or_else(|| InfraError::Invalid("connections.ipmi deve ser um objeto.".into()))?;
            if let Some(enabled) = section.get("enabled") {
                conns.ipmi.enabled = enabled.as_bool().ok_or_else(|| {
                    InfraError::Invalid("connections.ipmi.enabled deve ser booleano.".into())
                })?;
            }
            if let Some(host) = section.get("host") {
                let host = host.as_str().ok_or_else(|| {
                    InfraError::Invalid("connections.ipmi.host deve ser texto.".into())
                })?;
                if host.trim().is_empty() {
                    conns.ipmi.host.clear();
                } else {
                    conns.ipmi.host =
                        clean_host(host, "connections.ipmi.host").map_err(InfraError::Invalid)?;
                }
            }
            if let Some(username) = section.get("username") {
                conns.ipmi.username =
                    clean_optional_text(username, "connections.ipmi.username", 128)?;
            }
            if let Some(interface) = section.get("interface") {
                conns.ipmi.interface = match interface {
                    Value::Null => None,
                    Value::String(raw) if raw.trim().is_empty() => None,
                    Value::String(raw) if matches!(raw.trim(), "lan" | "lanplus") => {
                        Some(raw.trim().into())
                    }
                    _ => {
                        return Err(InfraError::Invalid(
                            "connections.ipmi.interface: use lan ou lanplus.".into(),
                        ))
                    }
                };
            }
            apply_secret_patch(
                &mut conns.ipmi.password_enc,
                section,
                &["password"],
                "connections.ipmi",
                key,
            )?;
            if conns.ipmi.enabled {
                if conns.ipmi.host.is_empty() || conns.ipmi.username.is_empty() {
                    return Err(InfraError::Invalid(
                        "connections.ipmi: informe host e username antes de habilitar.".into(),
                    ));
                }
                if conns.ipmi.password_enc.is_empty() {
                    return Err(InfraError::Invalid(
                        "connections.ipmi: informe password antes de habilitar.".into(),
                    ));
                }
            }
        }
    }

    if let Some(section) = obj.get("redfish") {
        if section.is_null() {
            conns.redfish = Default::default();
        } else {
            let section = section.as_object().ok_or_else(|| {
                InfraError::Invalid("connections.redfish deve ser um objeto.".into())
            })?;
            if let Some(enabled) = section.get("enabled") {
                conns.redfish.enabled = enabled.as_bool().ok_or_else(|| {
                    InfraError::Invalid("connections.redfish.enabled deve ser booleano.".into())
                })?;
            }
            if let Some(url) = section.get("url") {
                let url = url.as_str().ok_or_else(|| {
                    InfraError::Invalid("connections.redfish.url deve ser texto.".into())
                })?;
                if url.trim().is_empty() {
                    conns.redfish.url.clear();
                } else {
                    conns.redfish.url = clean_api_url(url, "connections.redfish.url")
                        .map_err(InfraError::Invalid)?;
                }
            }
            if let Some(username) = section.get("username") {
                conns.redfish.username =
                    clean_optional_text(username, "connections.redfish.username", 128)?;
            }
            if let Some(ca) = section.get("ca_cert") {
                conns.redfish.ca_cert = clean_ca_cert(ca, "connections.redfish.ca_cert")?;
            }
            apply_secret_patch(
                &mut conns.redfish.password_enc,
                section,
                &["password"],
                "connections.redfish",
                key,
            )?;
            if conns.redfish.enabled {
                if conns.redfish.url.is_empty() || conns.redfish.username.is_empty() {
                    return Err(InfraError::Invalid(
                        "connections.redfish: informe url e username antes de habilitar.".into(),
                    ));
                }
                if conns.redfish.password_enc.is_empty() {
                    return Err(InfraError::Invalid(
                        "connections.redfish: informe password antes de habilitar.".into(),
                    ));
                }
            }
        }
    }

    if let Some(section) = obj.get("wol") {
        if section.is_null() {
            conns.wol = Default::default();
        } else {
            let section = section
                .as_object()
                .ok_or_else(|| InfraError::Invalid("connections.wol deve ser um objeto.".into()))?;
            if let Some(enabled) = section.get("enabled") {
                conns.wol.enabled = enabled.as_bool().ok_or_else(|| {
                    InfraError::Invalid("connections.wol.enabled deve ser booleano.".into())
                })?;
            }
            if let Some(mac) = section.get("mac") {
                let mac = mac.as_str().ok_or_else(|| {
                    InfraError::Invalid("connections.wol.mac deve ser texto.".into())
                })?;
                if mac.trim().is_empty() {
                    conns.wol.mac.clear();
                } else {
                    conns.wol.mac = clean_mac(mac).map_err(InfraError::Invalid)?;
                }
            }
            if let Some(broadcast) = section.get("broadcast") {
                let broadcast = broadcast.as_str().ok_or_else(|| {
                    InfraError::Invalid("connections.wol.broadcast deve ser texto.".into())
                })?;
                conns.wol.broadcast = clean_broadcast(broadcast).map_err(InfraError::Invalid)?;
            }
            if let Some(secure) = section.get("secure_on") {
                conns.wol.secure_on = secure.as_bool().ok_or_else(|| {
                    InfraError::Invalid("connections.wol.secure_on deve ser booleano.".into())
                })?;
            }
            apply_secret_patch(
                &mut conns.wol.secure_password_enc,
                section,
                &["secure_password"],
                "connections.wol",
                key,
            )?;
            if conns.wol.enabled && conns.wol.mac.is_empty() {
                return Err(InfraError::Invalid(
                    "connections.wol: informe o MAC antes de habilitar.".into(),
                ));
            }
        }
    }

    Ok(())
}

fn clean_optional_text(value: &Value, field: &str, max: usize) -> Result<String, InfraError> {
    match value {
        Value::Null => Ok(String::new()),
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.chars().count() > max || trimmed.chars().any(char::is_control) {
                return Err(InfraError::Invalid(format!(
                    "{field}: use no máximo {max} caracteres sem controles."
                )));
            }
            Ok(trimmed.to_string())
        }
        _ => Err(InfraError::Invalid(format!("{field} deve ser texto."))),
    }
}

fn clean_ca_cert(value: &Value, field: &str) -> Result<Option<String>, InfraError> {
    match value {
        Value::Null => Ok(None),
        Value::String(raw) if raw.trim().is_empty() => Ok(None),
        Value::String(raw) => {
            if raw.len() > 64 * 1024 {
                return Err(InfraError::Invalid(format!("{field}: certificado grande demais.")));
            }
            if !raw.contains("BEGIN CERTIFICATE") || !raw.contains("END CERTIFICATE") {
                return Err(InfraError::Invalid(format!(
                    "{field}: informe um certificado PEM válido."
                )));
            }
            Ok(Some(raw.trim().to_string()))
        }
        _ => Err(InfraError::Invalid(format!("{field} deve ser texto PEM."))),
    }
}

/// Aceita `clear_secret: true` para remover a credencial ou um dos campos de
/// segredo aceitos. Nunca grava o valor em texto puro.
fn apply_secret_patch(
    slot: &mut String,
    section: &serde_json::Map<String, Value>,
    names: &[&str],
    field: &str,
    key: &[u8; 32],
) -> Result<(), InfraError> {
    if section.get("clear_secret").and_then(Value::as_bool) == Some(true) {
        slot.clear();
        return Ok(());
    }
    for name in names {
        if let Some(value) = section.get(*name) {
            match value {
                Value::Null => {
                    slot.clear();
                    return Ok(());
                }
                Value::String(raw) if raw.is_empty() => {
                    // Campo vazio não apaga uma credencial já configurada:
                    // permite editar outros campos sem redigitar o segredo.
                    return Ok(());
                }
                Value::String(raw) => {
                    let secret = clean_secret(raw, &format!("{field}.{name}"))
                        .map_err(InfraError::Invalid)?;
                    *slot = secrets::encrypt(key, &secret).map_err(InfraError::Io)?;
                    return Ok(());
                }
                _ => {
                    return Err(InfraError::Invalid(format!(
                        "{field}.{name} deve ser texto."
                    )))
                }
            }
        }
    }
    Ok(())
}

fn ensure_unique_address(
    nodes: &[Node],
    address: &str,
    except: Option<usize>,
) -> Result<(), InfraError> {
    if nodes.iter().enumerate().any(|(index, node)| {
        Some(index) != except
            && node
                .address
                .as_deref()
                .map(|current| current.eq_ignore_ascii_case(address))
                .unwrap_or(false)
    }) {
        return Err(InfraError::Invalid(
            "address: já existe um Node com este endereço".into(),
        ));
    }
    Ok(())
}

fn insert_imported_nodes(
    next: &mut StoreFile,
    imported: Vec<ImportedNode>,
    panel_path: Option<&str>,
    now: i64,
) -> u32 {
    let mut existing: HashSet<String> = next
        .nodes
        .iter()
        .filter_map(|node| node.address.as_deref().map(|address| address.to_ascii_lowercase()))
        .collect();
    let mut count = 0u32;
    for item in imported.into_iter().take(100) {
        let Ok(name) = clean_name(&item.name) else {
            continue;
        };
        let Ok(address) = clean_address(&item.address) else {
            continue;
        };
        let key = address.to_ascii_lowercase();
        if existing.contains(&key) {
            continue;
        }
        let platform = clean_platform(&item.platform).unwrap_or_else(|_| "linux".into());
        let id = unique_node_id(&next.nodes);
        let node = Node {
            id,
            kind: "remote".into(),
            name,
            address: Some(address),
            platform,
            enabled: item.enabled,
            capabilities: Vec::new(),
            agent: AgentInfo::default(),
            connections: NodeConnections::default(),
            provisioning: Some(ProvisionInfo {
                method: Some("imported".into()),
                provisioned_at: Some(now),
                panel_found: true,
                panel_path: panel_path.map(str::to_string),
                ..ProvisionInfo::default()
            }),
            created_at: now,
            updated_at: now,
        };
        existing.insert(key);
        next.nodes.push(node);
        count += 1;
    }
    count
}

fn unique_node_id(nodes: &[Node]) -> String {
    loop {
        let mut bytes = [0u8; 8];
        rand::thread_rng().fill_bytes(&mut bytes);
        let id = format!(
            "nd_{}",
            bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        if id != LOCAL_NODE_ID && !nodes.iter().any(|node| node.id == id) {
            return id;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cobaltdeck-test-infra-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn system_info() -> Value {
        json!({
            "hostname": "master-teste",
            "os_pretty": "Debian GNU/Linux 13",
            "cpu_threads": 8,
            "ram_total": 16_000_000_000u64,
        })
    }

    fn valid_node() -> Value {
        json!({ "name": "r630", "address": "10.0.0.20", "platform": "linux" })
    }

    fn snapshot(node_id: &str) -> AgentSnapshot {
        use super::super::protocol::{AgentSystemInfo, DiskMetric, NodeMetrics};
        AgentSnapshot {
            protocol_version: AGENT_PROTOCOL_VERSION,
            node_id: node_id.into(),
            agent_version: "2.1.0".into(),
            sent_at: now_secs(),
            capabilities: vec![
                "monitor".into(),
                "hardware".into(),
                "storage".into(),
                "network".into(),
            ],
            system: AgentSystemInfo {
                hostname: "node-remoto".into(),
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
            workloads: Default::default(),
            operation_results: Vec::new(),
        }
    }

    fn enrolled_node(
        infra: &Infrastructure,
        name: &str,
        address: &str,
    ) -> (String, String, String) {
        let created = infra
            .create_node(&json!({ "name": name, "address": address }), "admin")
            .unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        let enrollment = infra.create_enrollment(&id, "admin").unwrap();
        let enrollment_token = enrollment["enrollment"]["token"]
            .as_str()
            .unwrap()
            .to_string();
        let response = infra
            .enroll_agent(&json!({
                "node_id": id,
                "token": enrollment_token,
                "agent_version": "2.1.0",
                "protocol_version": AGENT_PROTOCOL_VERSION,
            }))
            .unwrap();
        let agent_token = response["agent_token"].as_str().unwrap().to_string();
        (id, enrollment_token, agent_token)
    }

    #[test]
    fn reserva_de_provisionamento_evita_corrida_por_cadastro_ou_endereco() {
        let dir = tempfile::tempdir().unwrap();
        let infra = Infrastructure::load(dir.path());
        let reservation = infra.reserve_provision("Node.Test", Some("nd_a")).unwrap();
        assert!(infra.reserve_provision("node.test", None).is_err());
        assert!(infra.reserve_provision("outro.test", Some("nd_a")).is_err());
        assert!(infra.reserve_provision("outro.test", Some("nd_b")).is_ok());
        drop(reservation);
        assert!(infra.reserve_provision("node.test", Some("nd_a")).is_ok());
    }

    #[test]
    fn instalacao_nova_nasce_desligada_e_com_node_local() {
        let dir = temp_dir("default");
        let infra = Infrastructure::load(&dir);
        assert_eq!(infra.config_json()["config"]["enabled"], json!(false));
        assert_eq!(infra.config_json()["config"]["nodes_total"], json!(1));
        assert!(dir.join("infrastructure.json").is_file());
        let nodes = infra.nodes_json(&system_info())["nodes"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0]["id"], json!(LOCAL_NODE_ID));
        assert_eq!(nodes[0]["name"], json!("master-teste"));
        assert_eq!(nodes[0]["status"], json!("online"));
        // O Node sintético não é persistido.
        let saved: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("infrastructure.json")).unwrap())
                .unwrap();
        assert_eq!(saved["nodes"].as_array().unwrap().len(), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cadastro_valida_campos_e_endereco_duplicado() {
        let dir = temp_dir("validation");
        let infra = Infrastructure::load(&dir);
        assert!(infra
            .create_node(&json!({ "address": "10.0.0.20" }), "teste")
            .is_err());
        assert!(infra
            .create_node(
                &json!({ "name": "x", "address": "https://10.0.0.20" }),
                "teste"
            )
            .is_err());
        assert!(infra
            .create_node(
                &json!({ "name": "x", "address": "host com espaco" }),
                "teste"
            )
            .is_err());
        assert!(infra
            .create_node(
                &json!({ "name": "x", "address": "host", "enabled": "sim" }),
                "teste"
            )
            .is_err());
        let node = infra.create_node(&valid_node(), "teste").unwrap();
        assert!(node["id"].as_str().unwrap().starts_with("nd_"));
        assert_eq!(node["status"], json!("unknown"));
        assert_eq!(node["capabilities"], json!([]));
        let duplicate = infra.create_node(&valid_node(), "teste").unwrap_err();
        assert!(duplicate.message().contains("já existe"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn desligar_e_reiniciar_preserva_nodes_e_configuracoes() {
        let dir = temp_dir("preserve");
        let infra = Infrastructure::load(&dir);
        let created = infra.create_node(&valid_node(), "admin").unwrap();
        let id = created["id"].as_str().unwrap();
        infra
            .set_config(
                &json!({ "enabled": true, "settings": { "retention_hours": 200 } }),
                "admin",
            )
            .unwrap();
        infra
            .set_config(&json!({ "enabled": false }), "admin")
            .unwrap();
        drop(infra);

        let reloaded = Infrastructure::load(&dir);
        assert_eq!(reloaded.config_json()["config"]["enabled"], json!(false));
        assert_eq!(
            reloaded.config_json()["config"]["settings"]["retention_hours"],
            json!(200)
        );
        assert!(reloaded.node_json_by_id(id, &system_info()).is_some());
        assert_eq!(
            reloaded.nodes_json(&system_info())["nodes"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn patch_de_settings_preserva_os_demais_campos_e_valida_limites() {
        let dir = temp_dir("settings");
        let infra = Infrastructure::load(&dir);
        infra
            .set_config(&json!({ "settings": { "retention_hours": 240 } }), "admin")
            .unwrap();
        infra
            .set_config(&json!({ "settings": { "poll_secs": 20 } }), "admin")
            .unwrap();
        let config = infra.config_json();
        assert_eq!(config["config"]["settings"]["poll_secs"], json!(20));
        assert_eq!(config["config"]["settings"]["retention_hours"], json!(240));
        assert!(infra
            .set_config(&json!({ "enabled": "sim" }), "admin")
            .is_err());
        assert!(infra
            .set_config(&json!({ "settings": { "poll_secs": 1 } }), "admin")
            .is_err());
        assert!(infra
            .set_config(
                &json!({ "settings": { "stale_after_secs": 90000 } }),
                "admin"
            )
            .is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn edicao_desabilitacao_e_remocao_funcionam() {
        let dir = temp_dir("crud");
        let infra = Infrastructure::load(&dir);
        let created = infra.create_node(&valid_node(), "admin").unwrap();
        let id = created["id"].as_str().unwrap();
        let updated = infra
            .update_node(id, &json!({ "name": "rack-02", "enabled": false }), "admin")
            .unwrap();
        assert_eq!(updated["name"], json!("rack-02"));
        assert_eq!(updated["status"], json!("disabled"));
        assert_eq!(updated["address"], json!("10.0.0.20"));
        infra.delete_node(id, "admin").unwrap();
        assert!(infra.node_json_by_id(id, &system_info()).is_none());
        assert!(matches!(
            infra.delete_node(id, "admin"),
            Err(InfraError::NotFound(_))
        ));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn node_local_nao_pode_ser_editado_nem_removido() {
        let dir = temp_dir("local");
        let infra = Infrastructure::load(&dir);
        assert!(infra
            .update_node(LOCAL_NODE_ID, &json!({ "name": "outro" }), "admin")
            .is_err());
        assert!(infra.delete_node(LOCAL_NODE_ID, "admin").is_err());
        assert!(infra
            .node_json_by_id(LOCAL_NODE_ID, &system_info())
            .is_some());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn status_remoto_diferencia_desconhecido_online_stale_e_offline() {
        let now = 1_000_000;
        let mut node = Node {
            id: "nd_teste".into(),
            kind: "remote".into(),
            name: "teste".into(),
            address: Some("host".into()),
            platform: "linux".into(),
            enabled: true,
            capabilities: vec![],
            agent: AgentInfo {
                version: None,
                last_seen: None,
                token_hash: None,
            },
            connections: NodeConnections::default(),
            provisioning: None,
            created_at: now,
            updated_at: now,
        };
        assert_eq!(node_status(&node, now, 35), "unknown");
        node.agent.last_seen = Some(now - 20);
        assert_eq!(node_status(&node, now, 35), "online");
        node.agent.last_seen = Some(now - 60);
        assert_eq!(node_status(&node, now, 35), "degraded");
        node.agent.last_seen = Some(now - 200);
        assert_eq!(node_status(&node, now, 35), "offline");
        node.enabled = false;
        assert_eq!(node_status(&node, now, 35), "disabled");
    }

    #[test]
    fn arquivo_corrompido_faz_backup_sem_derrubar_o_master() {
        let dir = temp_dir("corrupt");
        fs::write(dir.join("infrastructure.json"), "{isso nao e json").unwrap();
        let infra = Infrastructure::load(&dir);
        assert_eq!(infra.config_json()["config"]["enabled"], json!(false));
        let backups: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("infrastructure.json.corrupt-")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn alteracoes_geram_auditoria_sem_segredos() {
        let dir = temp_dir("audit");
        let infra = Infrastructure::load(&dir);
        let created = infra.create_node(&valid_node(), "savio").unwrap();
        let id = created["id"].as_str().unwrap();
        infra
            .set_config(&json!({ "enabled": true }), "savio")
            .unwrap();
        infra.delete_node(id, "savio").unwrap();
        let audit = fs::read_to_string(dir.join("infrastructure_audit.jsonl")).unwrap();
        assert!(audit.contains("\"actor\":\"savio\""));
        assert!(audit.contains("\"action\":\"node.create\""));
        assert!(audit.contains("\"action\":\"config.update\""));
        assert!(audit.contains("\"action\":\"node.delete\""));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn enrollment_e_de_uso_unico_e_tokens_ficam_so_como_hash() {
        let dir = temp_dir("enrollment");
        let infra = Infrastructure::load(&dir);
        let created = infra.create_node(&valid_node(), "admin").unwrap();
        let id = created["id"].as_str().unwrap();
        let enrollment = infra.create_enrollment(id, "admin").unwrap();
        let token = enrollment["enrollment"]["token"].as_str().unwrap();
        assert!(token.starts_with("cde_"));
        let saved = fs::read_to_string(dir.join("infrastructure.json")).unwrap();
        assert!(!saved.contains(token));
        assert!(saved.contains("token_hash"));
        assert!(matches!(
            infra.enroll_agent(&json!({
                "node_id": id, "token": "cde_token_errado_123456", "agent_version": "2.1.0",
                "protocol_version": AGENT_PROTOCOL_VERSION,
            })),
            Err(InfraError::Unauthorized(_))
        ));
        let response = infra
            .enroll_agent(&json!({
                "node_id": id, "token": token, "agent_version": "2.1.0",
                "protocol_version": AGENT_PROTOCOL_VERSION,
            }))
            .unwrap();
        let agent_token = response["agent_token"].as_str().unwrap();
        assert!(agent_token.starts_with("cda_"));
        let saved = fs::read_to_string(dir.join("infrastructure.json")).unwrap();
        assert!(!saved.contains(token));
        assert!(!saved.contains(agent_token));
        // Nem o hash permanente aparece no JSON público do Node.
        assert!(infra.node_json_by_id(id, &system_info()).unwrap()["agent"]
            .get("token_hash")
            .is_none());
        // Replay do mesmo enrollment é recusado.
        assert!(matches!(
            infra.enroll_agent(&json!({
                "node_id": id, "token": token, "agent_version": "2.1.0",
                "protocol_version": AGENT_PROTOCOL_VERSION,
            })),
            Err(InfraError::Unauthorized(_))
        ));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn enrollment_expirado_e_protocolo_incompativel_sao_recusados() {
        let dir = temp_dir("enrollment-expired");
        let infra = Infrastructure::load(&dir);
        let created = infra.create_node(&valid_node(), "admin").unwrap();
        let id = created["id"].as_str().unwrap();
        let enrollment = infra.create_enrollment(id, "admin").unwrap();
        let token = enrollment["enrollment"]["token"].as_str().unwrap();
        infra.data.lock().unwrap().enrollments[0]["expires_at"] = json!(0);
        assert!(matches!(
            infra.enroll_agent(&json!({
                "node_id": id, "token": token, "agent_version": "2.1.0",
                "protocol_version": AGENT_PROTOCOL_VERSION,
            })),
            Err(InfraError::Unauthorized(_))
        ));
        assert!(matches!(
            infra.enroll_agent(&json!({
                "node_id": id, "token": token, "agent_version": "2.1.0",
                "protocol_version": 99,
            })),
            Err(InfraError::Conflict(_))
        ));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn ingest_vincula_token_ao_node_e_atualiza_metricas() {
        let dir = temp_dir("ingest-binding");
        let infra = Infrastructure::load(&dir);
        let (first, _, first_token) = enrolled_node(&infra, "node-01", "10.0.0.21");
        let (_, _, second_token) = enrolled_node(&infra, "node-02", "10.0.0.22");
        assert!(matches!(
            infra.ingest("token-invalido-123456", snapshot(&first)),
            Err(InfraError::Unauthorized(_))
        ));
        assert!(matches!(
            infra.ingest(&second_token, snapshot(&first)),
            Err(InfraError::Forbidden(_))
        ));
        let response = infra.ingest(&first_token, snapshot(&first)).unwrap();
        assert_eq!(response["ok"], json!(true));
        let node = infra.node_json_by_id(&first, &system_info()).unwrap();
        assert_eq!(node["status"], json!("online"));
        assert_eq!(node["metrics_summary"]["cpu_pct"], json!(25.5));
        assert_eq!(node["metrics_summary"]["ram_used"], json!(4_000));
        let metrics = infra.metrics_json(&first, 10).unwrap();
        assert_eq!(metrics["count"], json!(1));
        assert_eq!(
            metrics["latest"]["system"]["hostname"],
            json!("node-remoto")
        );
        assert!(matches!(
            infra.ingest(&first_token, snapshot(&first)),
            Err(InfraError::TooMany(_))
        ));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn node_offline_volta_online_na_reconexao_do_agent() {
        let dir = temp_dir("ingest-reconnect");
        let infra = Infrastructure::load(&dir);
        let (id, _, token) = enrolled_node(&infra, "node-01", "10.0.0.21");
        infra.ingest(&token, snapshot(&id)).unwrap();
        // Simula a passagem do tempo sem esperar a janela real de offline.
        infra.data.lock().unwrap().nodes[0].agent.last_seen = Some(now_secs() - 200);
        let offline = infra.test_connection(&id, &system_info()).unwrap();
        assert_eq!(offline["status"], json!("offline"));
        assert_eq!(offline["reachable"], json!(false));
        std::thread::sleep(Duration::from_millis(1100));
        infra.ingest(&token, snapshot(&id)).unwrap();
        let online = infra.test_connection(&id, &system_info()).unwrap();
        assert_eq!(online["status"], json!("online"));
        assert_eq!(online["method"], json!("agent_push"));
        assert_eq!(online["reachable"], json!(true));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn ingest_com_protocolo_incompativel_nao_altera_o_node() {
        let dir = temp_dir("ingest-version");
        let infra = Infrastructure::load(&dir);
        let (id, _, token) = enrolled_node(&infra, "node-01", "10.0.0.21");
        let mut invalid = snapshot(&id);
        invalid.protocol_version = 99;
        assert!(matches!(
            infra.ingest(&token, invalid),
            Err(InfraError::Conflict(_))
        ));
        assert_eq!(
            infra.node_json_by_id(&id, &system_info()).unwrap()["status"],
            json!("unknown")
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn endpoints_do_agent_tem_rate_limit_por_origem() {
        let dir = temp_dir("agent-rate");
        let infra = Infrastructure::load(&dir);
        for _ in 0..60 {
            infra.agent_rate_limit("ip:192.0.2.10").unwrap();
        }
        assert!(matches!(
            infra.agent_rate_limit("ip:192.0.2.10"),
            Err(InfraError::TooMany(_))
        ));
        // Outra origem não é bloqueada junto.
        assert!(infra.agent_rate_limit("ip:192.0.2.11").is_ok());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn papeis_explicitos_protegem_o_ultimo_admin_e_persistem() {
        let dir = temp_dir("roles");
        let infra = Infrastructure::load(&dir);
        // Sem mapa explícito, o comportamento anterior (todos admin) é mantido.
        assert_eq!(infra.role_for("alice"), "admin");
        assert_eq!(infra.roles_json("alice")["mode"], json!("compat_admin"));
        assert!(infra
            .set_roles(
                &json!({ "roles": { "alice": "operator", "bob": "viewer" } }),
                "root"
            )
            .is_err());
        let result = infra
            .set_roles(
                &json!({ "roles": { "alice": "admin", "bob": "viewer" } }),
                "root",
            )
            .unwrap();
        assert_eq!(result["mode"], json!("explicit"));
        assert_eq!(infra.role_for("alice"), "admin");
        assert_eq!(infra.role_for("bob"), "viewer");
        // Usuário autenticado fora do mapa explícito recebe o menor privilégio.
        assert_eq!(infra.role_for("carol"), "viewer");
        infra
            .set_roles(&json!({ "user": "bob", "role": "operator" }), "root")
            .unwrap();
        assert_eq!(infra.role_for("bob"), "operator");
        assert!(infra
            .set_roles(&json!({ "user": "alice", "role": null }), "root")
            .is_err());
        assert!(infra
            .set_roles(&json!({ "user": "bob", "role": "super" }), "root")
            .is_err());
        assert_eq!(infra.roles_json("bob")["current_role"], json!("operator"));
        let reloaded = Infrastructure::load(&dir);
        assert_eq!(reloaded.role_for("bob"), "operator");
        assert_eq!(reloaded.role_for("alice"), "admin");
        let audit = fs::read_to_string(dir.join("infrastructure_audit.jsonl")).unwrap();
        assert!(audit.contains("\"action\":\"access.update\""));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn conexoes_cifram_segredos_e_nao_os_expoem_na_api() {
        let dir = temp_dir("connections-secrets");
        let infra = Infrastructure::load(&dir);
        let created = infra
            .create_node(
                &json!({
                    "name": "r630",
                    "address": "10.0.0.20",
                    "connections": {
                        "docker": { "enabled": true, "socket": "/var/run/docker.sock" },
                        "proxmox": {
                            "enabled": true,
                            "url": "https://pve.local:8006/",
                            "token_id": "root@pam!painel",
                            "token_secret": "segredo-proxmox"
                        },
                        "ipmi": {
                            "enabled": true,
                            "host": "10.0.0.21",
                            "username": "admin",
                            "password": "segredo-ipmi"
                        },
                        "redfish": {
                            "enabled": true,
                            "url": "https://10.0.0.21",
                            "username": "admin",
                            "password": "segredo-redfish"
                        },
                        "wol": {
                            "enabled": true,
                            "mac": "AA-BB-CC-DD-EE-FF",
                            "secure_on": true,
                            "secure_password": "segredo-wol"
                        }
                    }
                }),
                "admin",
            )
            .unwrap();
        let id = created["id"].as_str().unwrap();
        let public = &created["connections"];
        for section in ["proxmox", "ipmi", "redfish", "wol"] {
            assert_eq!(public[section]["configured"], json!(true));
            assert!(public[section].get("token_secret").is_none());
            assert!(public[section].get("password").is_none());
            assert!(public[section].get("secure_password").is_none());
        }
        assert_eq!(public["wol"]["mac"], json!("AA:BB:CC:DD:EE:FF"));
        assert_eq!(public["proxmox"]["url"], json!("https://pve.local:8006"));
        let api = infra.connections_json(id).unwrap();
        let serialized = api.to_string();
        for secret in [
            "segredo-proxmox",
            "segredo-ipmi",
            "segredo-redfish",
            "segredo-wol",
        ] {
            assert!(!serialized.contains(secret));
        }
        let saved: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("infrastructure.json")).unwrap())
                .unwrap();
        let raw = saved.to_string();
        for secret in [
            "segredo-proxmox",
            "segredo-ipmi",
            "segredo-redfish",
            "segredo-wol",
        ] {
            assert!(!raw.contains(secret));
        }
        let connections = &saved["nodes"][0]["connections"];
        assert_eq!(
            infra
                .decrypt_secret(connections["proxmox"]["token_secret_enc"].as_str().unwrap())
                .unwrap(),
            "segredo-proxmox"
        );
        assert_eq!(
            infra
                .decrypt_secret(connections["ipmi"]["password_enc"].as_str().unwrap())
                .unwrap(),
            "segredo-ipmi"
        );
        assert_eq!(
            infra
                .decrypt_secret(connections["redfish"]["password_enc"].as_str().unwrap())
                .unwrap(),
            "segredo-redfish"
        );
        assert_eq!(
            infra
                .decrypt_secret(connections["wol"]["secure_password_enc"].as_str().unwrap())
                .unwrap(),
            "segredo-wol"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(dir.join("infrastructure.key"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn conexoes_rejeitam_destinos_inseguros() {
        let dir = temp_dir("connections-validation");
        let infra = Infrastructure::load(&dir);
        let invalid = [
            json!({ "connections": { "docker": { "socket": "relative.sock" } } }),
            json!({ "connections": { "docker": { "socket": "/var/run/../escape.sock" } } }),
            json!({ "connections": { "proxmox": { "url": "http://pve.local" } } }),
            json!({ "connections": { "proxmox": { "url": "https://user:pass@pve.local" } } }),
            json!({ "connections": { "proxmox": { "url": "https://pve.local/api2" } } }),
            json!({ "connections": { "libvirt": { "uri": "qemu+tcp://host/system" } } }),
            json!({ "connections": { "ipmi": { "enabled": true, "host": "10.0.0.21" } } }),
            json!({ "connections": { "redfish": { "enabled": true, "url": "https://10.0.0.21" } } }),
            json!({ "connections": { "wol": { "enabled": true, "mac": "" } } }),
            json!({ "connections": { "wol": { "broadcast": "nao-e-ip" } } }),
        ];
        for body in invalid {
            assert!(
                infra.update_node(LOCAL_NODE_ID, &body, "admin").is_err(),
                "aceitou configuração inválida: {body}"
            );
        }
        assert!(infra
            .update_node(LOCAL_NODE_ID, &json!({ "name": "outro" }), "admin")
            .is_err());
        assert_eq!(
            infra.update_node(LOCAL_NODE_ID, &json!({}), "admin").unwrap()["id"],
            json!(LOCAL_NODE_ID)
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn exportacao_cifra_token_e_valida_destino_https() {
        let dir = temp_dir("export-jobs");
        let infra = Infrastructure::load(&dir);
        assert!(infra
            .create_export_job(
                &json!({ "name": "sem-url", "destination": "https" }),
                "admin"
            )
            .is_err());
        assert!(infra
            .create_export_job(
                &json!({
                    "name": "http", "destination": "https",
                    "url": "http://example.com/hook"
                }),
                "admin"
            )
            .is_err());
        assert!(infra
            .create_export_job(
                &json!({
                    "name": "query", "destination": "https",
                    "url": "https://example.com/hook?token=1"
                }),
                "admin"
            )
            .is_err());
        assert!(infra
            .create_export_job(&json!({ "name": "x", "format": "xml" }), "admin")
            .is_err());
        assert!(infra
            .create_export_job(&json!({ "name": "x", "interval_secs": 86_401 }), "admin")
            .is_err());
        let job = infra
            .create_export_job(
                &json!({
                    "name": "offsite",
                    "nodes": [LOCAL_NODE_ID],
                    "format": "csv",
                    "destination": "https",
                    "url": "https://example.com/hook",
                    "auth_token": "token-de-exportacao",
                    "interval_secs": 3600
                }),
                "admin",
            )
            .unwrap();
        assert_eq!(job["auth_configured"], json!(true));
        assert_eq!(job["destination"], json!("https"));
        assert_eq!(job["format"], json!("csv"));
        assert!(job.get("auth_token_enc").is_none());
        assert!(job.get("auth_token").is_none());
        let id = job["id"].as_str().unwrap();
        let raw = fs::read_to_string(dir.join("infrastructure.json")).unwrap();
        assert!(!raw.contains("token-de-exportacao"));
        assert!(raw.contains("auth_token_enc"));
        let cleared = infra
            .update_export_job(id, &json!({ "clear_auth": true }), "admin")
            .unwrap();
        assert_eq!(cleared["auth_configured"], json!(false));
        assert!(infra
            .update_export_job("ex_inexistente", &json!({}), "admin")
            .is_err());
        assert_eq!(infra.export_jobs_json()["count"], json!(1));
        let reloaded = Infrastructure::load(&dir);
        assert_eq!(reloaded.export_jobs_json()["count"], json!(1));
        infra.delete_export_job(id, "admin").unwrap();
        assert_eq!(infra.export_jobs_json()["count"], json!(0));
        assert!(infra.delete_export_job(id, "admin").is_err());
        let audit = fs::read_to_string(dir.join("infrastructure_audit.jsonl")).unwrap();
        assert!(audit.contains("\"action\":\"export.create\""));
        assert!(audit.contains("\"action\":\"export.delete\""));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn eventos_persistem_e_respeitam_retencao_e_limite() {
        let dir = temp_dir("events");
        let infra = Infrastructure::load(&dir);
        infra
            .set_config(&json!({ "settings": { "retention_hours": 1 } }), "admin")
            .unwrap();
        infra.record_event(
            Some(LOCAL_NODE_ID),
            "test",
            "info",
            "evento recente",
            json!({ "detalhe": "ok" }),
        );
        let old = json!({
            "at": 0,
            "kind": "test",
            "severity": "info",
            "node_id": LOCAL_NODE_ID,
            "message": "evento antigo",
            "details": {},
        });
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(dir.join("infrastructure_events.jsonl"))
            .unwrap();
        writeln!(file, "{old}").unwrap();
        let events = infra.events_json(10);
        assert_eq!(events["count"], json!(1));
        assert_eq!(events["retention_hours"], json!(1));
        assert_eq!(events["events"][0]["message"], json!("evento recente"));
        infra.record_event(None, "test", "warning", "evento mais novo", Value::Null);
        let latest = infra.events_json(1);
        assert_eq!(latest["count"], json!(1));
        assert_eq!(latest["events"][0]["message"], json!("evento mais novo"));
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn operacoes_validam_runtime_acao_e_confirmacao() {
        let dir = temp_dir("operations-validation");
        let infra = Infrastructure::load(&dir);
        let info = system_info();
        assert!(matches!(
            infra
                .operation(
                    LOCAL_NODE_ID,
                    &json!({ "runtime": "podman", "action": "start", "workload_id": "x" }),
                    "op",
                    &info
                )
                .await,
            Err(InfraError::Invalid(_))
        ));
        assert!(matches!(
            infra
                .operation(
                    LOCAL_NODE_ID,
                    &json!({ "runtime": "docker", "action": "stop", "workload_id": "x" }),
                    "op",
                    &info
                )
                .await,
            Err(InfraError::Invalid(_))
        ));
        let err = infra
            .operation(
                LOCAL_NODE_ID,
                &json!({
                    "runtime": "docker", "action": "start",
                    "workload_id": "x", "confirm": true
                }),
                "op",
                &info,
            )
            .await
            .unwrap_err();
        assert!(err.message().contains("não está habilitado"));
        assert!(matches!(
            infra
                .operation(
                    "nd_inexistente",
                    &json!({
                        "runtime": "docker", "action": "start",
                        "workload_id": "x", "confirm": true
                    }),
                    "op",
                    &info
                )
                .await,
            Err(InfraError::NotFound(_))
        ));
        let remote = infra
            .create_node(
                &json!({
                    "name": "kvm-remoto",
                    "address": "10.0.0.30",
                    "connections": { "libvirt": { "enabled": true } }
                }),
                "admin",
            )
            .unwrap();
        let err = infra
            .operation(
                remote["id"].as_str().unwrap(),
                &json!({ "runtime": "libvirt", "action": "start", "workload_id": "vm-01" }),
                "op",
                &info,
            )
            .await
            .unwrap_err();
        assert!(err.message().contains("não é executado"));
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn energia_separa_status_do_os_e_exige_confirmacao() {
        let dir = temp_dir("power-validation");
        let infra = Infrastructure::load(&dir);
        let info = system_info();
        let status = infra.power_status(LOCAL_NODE_ID, &info).await.unwrap();
        assert_eq!(status["os_status"], json!("online"));
        assert_eq!(status["power_status"], json!("unknown"));
        assert_eq!(status["available"], json!(false));
        assert_eq!(status["actions"], json!([]));
        assert!(infra
            .power_action(
                LOCAL_NODE_ID,
                &json!({ "action": "reboot" }),
                "op",
                &info
            )
            .await
            .is_err());
        let err = infra
            .power_action(
                LOCAL_NODE_ID,
                &json!({ "action": "reboot", "confirm": true }),
                "op",
                &info,
            )
            .await
            .unwrap_err();
        assert!(err.message().contains("Nenhum método"));
        assert!(infra
            .power_action(
                LOCAL_NODE_ID,
                &json!({ "action": "explodir", "confirm": true }),
                "op",
                &info
            )
            .await
            .is_err());
        infra
            .update_node(
                LOCAL_NODE_ID,
                &json!({
                    "connections": {
                        "wol": {
                            "enabled": true,
                            "mac": "AA-BB-CC-DD-EE-FF",
                            "broadcast": "192.168.1.255"
                        }
                    }
                }),
                "admin",
            )
            .unwrap();
        let status = infra.power_status(LOCAL_NODE_ID, &info).await.unwrap();
        assert_eq!(status["method"], json!("wol"));
        assert_eq!(status["available"], json!(true));
        assert_eq!(status["actions"], json!(["wol"]));
        assert_eq!(status["os_status"], json!("online"));
        assert_eq!(status["power_status"], json!("unknown"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn provisionamento_cria_no_importa_deduplicados_e_marca_agent() {
        let dir = temp_dir("provision-store");
        let infra = Infrastructure::load(&dir);
        let spec = ProvisionedNodeSpec {
            name: "Servidor 02".into(),
            address: "10.0.0.20".into(),
            platform: "linux".into(),
            info: ProvisionInfo {
                method: Some("ssh".into()),
                ssh_user: Some("admin".into()),
                ssh_port: Some(2222),
                panel_found: true,
                panel_path: Some("/opt/painel".into()),
                panel_service: Some("active".into()),
                panel_settings: Some(json!({ "power_idle_w": 10.0 })),
                ..ProvisionInfo::default()
            },
            imported: vec![
                ImportedNode {
                    name: "Servidor A".into(),
                    address: "10.0.0.30".into(),
                    platform: "linux".into(),
                    enabled: true,
                    source_id: Some("nd_a".into()),
                },
                ImportedNode {
                    name: "Duplicado".into(),
                    address: "10.0.0.30".into(),
                    platform: "linux".into(),
                    enabled: true,
                    source_id: None,
                },
                ImportedNode {
                    name: "Mesmo host".into(),
                    address: "10.0.0.20".into(),
                    platform: "linux".into(),
                    enabled: true,
                    source_id: None,
                },
            ],
        };
        let node = infra.create_provisioned_node(spec, "admin").unwrap();
        let id = node["id"].as_str().unwrap().to_string();
        assert_eq!(node["provisioning"]["method"], json!("ssh"));
        assert_eq!(node["provisioning"]["agent_installed"], json!(false));
        assert_eq!(node["provisioning"]["imported_nodes"], json!(1));
        assert_eq!(node["provisioning"]["ssh_user"], json!("admin"));
        assert!(node["provisioning"].get("password").is_none());
        let listed = infra.nodes_json(&system_info());
        let nodes = listed["nodes"].as_array().unwrap();
        // local + provisionado + 1 importado
        assert_eq!(nodes.len(), 3);
        let imported = nodes.iter().find(|n| n["address"] == json!("10.0.0.30")).unwrap();
        assert_eq!(imported["provisioning"]["method"], json!("imported"));
        assert_eq!(imported["provisioning"]["panel_path"], json!("/opt/painel"));
        let imported_id = imported["id"].as_str().unwrap().to_string();

        let updated = infra.mark_agent_installed(&id, "admin").unwrap();
        assert_eq!(updated["provisioning"]["agent_installed"], json!(true));
        assert_eq!(updated["provisioning"]["imported_nodes"], json!(1));
        let reloaded = Infrastructure::load(&dir);
        let listed = reloaded.nodes_json(&system_info());
        let found = listed["nodes"].as_array().unwrap().iter().find(|n| n["id"] == json!(id)).unwrap();
        assert_eq!(found["provisioning"]["agent_installed"], json!(true));
        assert!(reloaded.address_in_use("10.0.0.30", None));
        assert!(!reloaded.address_in_use("10.0.0.30", Some(&imported_id)));
        let _ = fs::remove_dir_all(dir);
    }
}
