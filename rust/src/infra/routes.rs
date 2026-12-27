//! Rotas `/api/v1/infrastructure/*`.
//!
//! No MVP, todos os usuários autenticados pertencem ao grupo permitido pelo
//! painel (`PANEL_ALLOWED_GROUPS`) e equivalem a administradores. As funções de
//! autorização ficam centralizadas aqui para receber os papéis
//! viewer/operator/admin junto com as operações das próximas fases.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::routes::{api_error, ok_json, require_user, SharedState};

use super::model::{clean_name, now_secs, InfraError, ProvisionedNodeSpec, LOCAL_NODE_ID};
use super::protocol::{AgentSnapshot, AGENT_PROTOCOL_VERSION, ENROLLMENT_TTL_SECS};
use super::provision::{self, ProvisionContext, SshProvisioner};

const MAX_BODY_BYTES: usize = 256 * 1024;

fn infra_error(error: InfraError) -> Response {
    let status = match error {
        InfraError::Invalid(_) => StatusCode::BAD_REQUEST,
        InfraError::NotFound(_) => StatusCode::NOT_FOUND,
        InfraError::Unauthorized(_) => StatusCode::UNAUTHORIZED,
        InfraError::Forbidden(_) => StatusCode::FORBIDDEN,
        InfraError::Conflict(_) => StatusCode::CONFLICT,
        InfraError::TooMany(_) => StatusCode::TOO_MANY_REQUESTS,
        InfraError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        InfraError::Upstream(_) => StatusCode::BAD_GATEWAY,
    };
    api_error(status, error.message())
}

/// Autorização administrativa no backend; o frontend nunca é a barreira.
fn role_rank(role: &str) -> u8 {
    match role {
        "admin" => 3,
        "operator" => 2,
        _ => 1,
    }
}

fn require_at_least(
    state: &SharedState,
    headers: &HeaderMap,
    minimum: &str,
) -> Result<String, Response> {
    let user = require_user(state, headers)?;
    let role = state.infra.role_for(&user);
    if role_rank(&role) < role_rank(minimum) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "Seu papel não permite esta operação.",
        ));
    }
    Ok(user)
}

fn require_admin(state: &SharedState, headers: &HeaderMap) -> Result<String, Response> {
    require_at_least(state, headers, "admin")
}

fn require_operator(state: &SharedState, headers: &HeaderMap) -> Result<String, Response> {
    require_at_least(state, headers, "operator")
}

fn require_viewer(state: &SharedState, headers: &HeaderMap) -> Result<String, Response> {
    require_at_least(state, headers, "viewer")
}

fn parse_body(body: &Bytes) -> Result<Value, Response> {
    serde_json::from_slice(body)
        .map_err(|_| api_error(StatusCode::BAD_REQUEST, "Corpo JSON inválido."))
}

fn agent_rate_key(headers: &HeaderMap, fallback: String) -> String {
    headers
        .get("x-real-ip")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 64)
        .map(|value| format!("ip:{value}"))
        .unwrap_or(fallback)
}

pub async fn config_get(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let user = match require_viewer(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let role = state.infra.role_for(&user);
    let mut value = state.infra.config_json();
    value["access"] = json!({ "user": user, "role": role });
    ok_json(value)
}

pub async fn config_patch(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match state.infra.set_config(&value, &actor) {
        Ok(config) => ok_json(config),
        Err(error) => infra_error(error),
    }
}

pub async fn nodes_list(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_viewer(&state, &headers) {
        return response;
    }
    ok_json(state.infra.nodes_json(&state.system_info))
}

pub async fn node_create(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match state.infra.create_node(&value, &actor) {
        Ok(node) => (StatusCode::CREATED, Json(json!({ "node": node }))).into_response(),
        Err(error) => infra_error(error),
    }
}

/// Provisiona um servidor remoto por SSH: instala e conecta o Agent e, quando
/// já existe um CobaltDeck no servidor, importa os metadados não secretos.
/// Credenciais SSH são usadas somente nesta requisição e nunca são persistidas.
pub async fn node_provision(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let request = match provision::parse_request(&value) {
        Ok(request) => request,
        Err(message) => return api_error(StatusCode::BAD_REQUEST, &message),
    };
    if request.node_id.as_deref() == Some(LOCAL_NODE_ID) {
        return infra_error(InfraError::Forbidden("O Master não pode ser provisionado por SSH.".into()));
    }
    let _reservation = match state.infra.reserve_provision(&request.address, request.node_id.as_deref()) {
        Ok(reservation) => reservation,
        Err(error) => return infra_error(error),
    };
    let master_url = match provision::resolve_master_url(&headers, state.tls) {
        Ok(url) => url,
        Err(message) => return api_error(StatusCode::BAD_REQUEST, &message),
    };
    let fingerprint = match provision::master_fingerprint() {
        Ok(value) => value,
        Err(message) => return api_error(StatusCode::BAD_REQUEST, &message),
    };
    let agent_binary = match provision::find_agent_binary() {
        Ok(path) => path,
        Err(message) => return api_error(StatusCode::CONFLICT, &message),
    };

    if let Some(node_id) = &request.node_id {
        match state.infra.node_enabled(node_id) {
            Ok(true) => {}
            Ok(false) => {
                return api_error(
                    StatusCode::CONFLICT,
                    "Habilite o servidor antes de instalar o Agent.",
                )
            }
            Err(error) => return infra_error(error),
        }
        if state.infra.address_in_use(&request.address, Some(node_id)) {
            return api_error(
                StatusCode::CONFLICT,
                "Já existe outro servidor cadastrado com este endereço.",
            );
        }
    } else if state.infra.address_in_use(&request.address, None) {
        return api_error(
            StatusCode::CONFLICT,
            "Já existe um servidor cadastrado com este endereço.",
        );
    }

    let ctx = ProvisionContext {
        data_dir: state.infra.data_dir().to_path_buf(),
        master_url,
        fingerprint,
        agent_binary,
        ssh_bin: ProvisionContext::default_ssh_bin(),
    };
    let session = match SshProvisioner::new(ctx, request) {
        Ok(session) => session,
        Err(message) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, &message),
    };
    let probe = match session.probe().await {
        Ok(probe) => probe,
        Err(message) => {
            state.infra.audit(&actor, "provision.probe", session.request().node_id.as_deref(), "error", Value::Null);
            return api_error(StatusCode::BAD_GATEWAY, &message);
        }
    };
    if let Err(message) = probe.validate_environment() {
        return api_error(StatusCode::BAD_REQUEST, &message);
    }

    let now = now_secs();
    let address = session.request().address.clone();
    let ssh_user = session.request().ssh_user.clone();
    let ssh_port = session.request().ssh_port;
    let name = session
        .request()
        .name
        .clone()
        .or_else(|| clean_name(&probe.hostname).ok())
        .unwrap_or_else(|| address.clone());
    let platform = session
        .request()
        .platform
        .clone()
        .unwrap_or_else(|| "linux".into());
    let info = probe.panel_info(&ssh_user, ssh_port, &address, now);
    let imported = probe.imported_nodes(&address);
    let spec = ProvisionedNodeSpec {
        name,
        address: address.clone(),
        platform,
        info,
        imported,
    };
    let created = match &session.request().node_id {
        Some(node_id) => state
            .infra
            .update_provisioned_node(node_id, spec, &actor),
        None => state.infra.create_provisioned_node(spec, &actor),
    };
    let node = match created {
        Ok(node) => node,
        Err(error) => return infra_error(error),
    };
    let Some(node_id) = node["id"].as_str().map(str::to_string) else {
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "O servidor foi salvo sem identificador.",
        );
    };

    let enrollment = match state.infra.create_enrollment(&node_id, &actor) {
        Ok(value) => value,
        Err(error) => {
            let _ = state
                .infra
                .mark_provision_error(&node_id, &error.message(), &actor);
            return infra_error(error);
        }
    };
    let Some(token) = enrollment["enrollment"]["token"].as_str() else {
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Não foi possível gerar o token de enrollment.",
        );
    };
    if let Err(error) = session.install_agent(&node_id, token).await {
        let _ = state
            .infra
            .mark_provision_error(&node_id, &error, &actor);
        let node_after = state
            .infra
            .node_json_by_id(&node_id, &state.system_info)
            .unwrap_or(Value::Null);
        state.infra.record_event(
            Some(&node_id),
            "provision.failed",
            "error",
            &format!("Falha ao instalar o Agent em {address}: {error}"),
            json!({ "error": error.chars().take(200).collect::<String>() }),
        );
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "detail": error,
                "node_id": node_id,
                "node": node_after,
            })),
        )
            .into_response();
    }
    let node = match state.infra.mark_agent_installed(&node_id, &actor) {
        Ok(node) => node,
        Err(error) => return infra_error(error),
    };
    let imported_count = node["provisioning"]["imported_nodes"]
        .as_u64()
        .unwrap_or(0);
    state.infra.record_event(
        Some(&node_id),
        "node.provisioned",
        "info",
        if probe.panel_found {
            "Servidor adicionado e Agent instalado; painel existente encontrado e dados importados."
        } else {
            "Servidor adicionado e Agent instalado automaticamente."
        },
        json!({
            "hostname": probe.hostname,
            "panel_found": probe.panel_found,
            "imported_nodes": imported_count,
        }),
    );
    ok_json(json!({
        "node": node,
        "probe": {
            "hostname": probe.hostname,
            "os": probe.os,
            "arch": probe.arch,
            "panel_found": probe.panel_found,
            "panel_path": probe.panel_path,
            "panel_service": probe.panel_service,
            "panel_settings": probe.panel_settings.as_ref().and_then(provision::extract_panel_settings),
            "warnings": probe.warnings,
        },
    }))
}

pub async fn node_get(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = require_viewer(&state, &headers) {
        return response;
    }
    match state.infra.node_json_by_id(&id, &state.system_info) {
        Some(node) => ok_json(json!({ "node": node })),
        None => api_error(StatusCode::NOT_FOUND, "Node não encontrado."),
    }
}

pub async fn node_update(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match state.infra.update_node(&id, &value, &actor) {
        Ok(node) => {
            if id == LOCAL_NODE_ID {
                if let Some(full) = state.infra.node_json_by_id(&id, &state.system_info) {
                    return ok_json(json!({ "node": full }));
                }
            }
            ok_json(json!({ "node": node }))
        }
        Err(error) => infra_error(error),
    }
}

pub async fn node_delete(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let actor = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    match state.infra.delete_node(&id, &actor) {
        Ok(()) => ok_json(json!({ "ok": true, "id": id })),
        Err(error) => infra_error(error),
    }
}

pub async fn enrollment_create(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let actor = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    match state.infra.create_enrollment(&id, &actor) {
        Ok(enrollment) => (StatusCode::CREATED, Json(enrollment)).into_response(),
        Err(error) => infra_error(error),
    }
}

pub async fn connection_test(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let actor = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    match state.infra.test_connection(&id, &state.system_info) {
        Ok(result) => {
            state.infra.audit(
                &actor,
                "connection.test",
                Some(&id),
                if result["reachable"].as_bool() == Some(true) {
                    "ok"
                } else {
                    "unavailable"
                },
                Value::Null,
            );
            ok_json(result)
        }
        Err(error) => infra_error(error),
    }
}

pub async fn capabilities(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = require_viewer(&state, &headers) {
        return response;
    }
    match state.infra.capabilities_json(&id, &state.system_info) {
        Ok(value) => ok_json(value),
        Err(error) => infra_error(error),
    }
}

pub async fn metrics(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = require_viewer(&state, &headers) {
        return response;
    }
    let limit = match query.get("limit") {
        Some(raw) => match raw.parse::<usize>() {
            Ok(value) if (1..=360).contains(&value) => value,
            _ => {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "limit deve ser um inteiro entre 1 e 360.",
                )
            }
        },
        None => 60,
    };
    if id == LOCAL_NODE_ID {
        let sample = state.sampler.latest.read().unwrap().clone();
        let now = now_secs();
        let latest = sample.map(|sample| {
            json!({
                "received_at": now,
                "sent_at": sample.ts as i64,
                "system": state.system_info,
                "metrics": {
                    "cpu_pct": sample.cpu,
                    "ram_used": sample.ram_used,
                    "ram_total": sample.ram_total,
                    "swap_used": sample.swap_used,
                    "swap_total": sample.swap_total,
                    "load": sample.load,
                    "uptime_secs": state.system_info["boot_time"].as_u64().map(|boot| (now.max(0) as u64).saturating_sub(boot)),
                    "net_up_bps": sample.up.max(0.0) as u64,
                    "net_down_bps": sample.down.max(0.0) as u64,
                    "disks": [],
                }
            })
        });
        return ok_json(json!({
            "node_id": id,
            "count": usize::from(latest.is_some()),
            "latest": latest.clone(),
            "metrics": latest.map(|point| vec![point]).unwrap_or_default(),
        }));
    }
    match state.infra.metrics_json(&id, limit) {
        Ok(value) => ok_json(value),
        Err(error) => infra_error(error),
    }
}

/// Informações públicas para o enrollment: o fingerprint não é segredo e
/// permite ao administrador validar o certificado autoassinado do Master.
pub async fn agent_master(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_admin(&state, &headers) {
        return response;
    }
    let mut fingerprint = None;
    let mut certificate_error = None;
    if state.tls {
        let cert =
            std::env::var("PANEL_TLS_CERT").unwrap_or_else(|_| "/etc/painel/tls/cert.pem".into());
        match std::fs::read(&cert)
            .map_err(|exc| exc.to_string())
            .and_then(|pem| certificate_fingerprint(&pem))
        {
            Ok(value) => fingerprint = Some(value),
            Err(error) => certificate_error = Some(error),
        }
    }
    ok_json(json!({
        "protocol_version": AGENT_PROTOCOL_VERSION,
        "enrollment_ttl_secs": ENROLLMENT_TTL_SECS,
        "tls": state.tls,
        "certificate_sha256": fingerprint,
        "certificate_error": certificate_error,
    }))
}

/// Primeiro contato do Agent: não usa sessão de usuário, somente o token de
/// enrollment de uso único no corpo tipado.
pub async fn agent_enroll(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let fallback = value
        .get("node_id")
        .and_then(Value::as_str)
        .map(|id| format!("enroll:{id}"))
        .unwrap_or_else(|| "enroll:desconhecido".into());
    if let Err(error) = state
        .infra
        .agent_rate_limit(&agent_rate_key(&headers, fallback))
    {
        return infra_error(error);
    }
    match state.infra.enroll_agent(&value) {
        Ok(response) => ok_json(response),
        Err(error) => infra_error(error),
    }
}

/// Push autenticado por Bearer. Não abre nenhuma porta de entrada no Node.
pub async fn agent_ingest(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(token) = token else {
        return api_error(StatusCode::UNAUTHORIZED, "Agent não autenticado.");
    };
    let fallback = format!("ingest:{:x}", Sha256::digest(token.as_bytes()));
    if let Err(error) = state
        .infra
        .agent_rate_limit(&agent_rate_key(&headers, fallback))
    {
        return infra_error(error);
    }
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let snapshot: AgentSnapshot = match serde_json::from_value(value) {
        Ok(snapshot) => snapshot,
        Err(_) => return api_error(StatusCode::BAD_REQUEST, "Snapshot do Agent inválido."),
    };
    match state.infra.ingest(token, snapshot) {
        Ok(response) => ok_json(response),
        Err(error) => infra_error(error),
    }
}

pub async fn overview(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_viewer(&state, &headers) {
        return response;
    }
    let sample = state.sampler.latest.read().unwrap().clone();
    ok_json(state.infra.overview(&state.system_info, sample.as_ref()))
}

pub async fn access_get(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let user = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    ok_json(state.infra.roles_json(&user))
}

pub async fn access_patch(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match state.infra.set_roles(&value, &actor) {
        Ok(result) => ok_json(result),
        Err(error) => infra_error(error),
    }
}

pub async fn connections_get(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = require_viewer(&state, &headers) {
        return response;
    }
    match state.infra.connections_json(&id) {
        Ok(value) => ok_json(json!({ "node_id": id, "connections": value })),
        Err(error) => infra_error(error),
    }
}

pub async fn workloads_get(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = require_viewer(&state, &headers) {
        return response;
    }
    match state.infra.workloads_json(&id, &state.system_info).await {
        Ok(value) => ok_json(value),
        Err(error) => infra_error(error),
    }
}

pub async fn operation_post(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_operator(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match state
        .infra
        .operation(&id, &value, &actor, &state.system_info)
        .await
    {
        Ok(result) => ok_json(result),
        Err(error) => infra_error(error),
    }
}

pub async fn logs_get(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path((id, runtime, workload_id)): Path<(String, String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = require_viewer(&state, &headers) {
        return response;
    }
    if runtime != "docker" {
        return ok_json(json!({
            "available": false,
            "detail": "Logs por workload estão disponíveis apenas para Docker local nesta versão.",
        }));
    }
    let tail = query
        .get("tail")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(200)
        .clamp(1, 1000);
    let (node, local) = match state.infra.node_runtime(&id, &state.system_info) {
        Ok(value) => value,
        Err(error) => return infra_error(error),
    };
    if !local {
        return ok_json(json!({
            "available": false,
            "detail": "Logs de containers remotos exigem suporte do Agent e não estão disponíveis nesta versão.",
        }));
    }
    if !node.connections.docker.enabled {
        return api_error(StatusCode::BAD_REQUEST, "Conector Docker não habilitado.");
    }
    match crate::infra::docker::logs(&node.connections.docker.socket, &workload_id, tail).await {
        Ok(logs) => ok_json(json!({
            "available": true,
            "runtime": "docker",
            "workload_id": workload_id,
            "tail": tail,
            "logs": logs,
        })),
        Err(error) => infra_error(InfraError::Io(error)),
    }
}

pub async fn console_get(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path((id, runtime, workload_id)): Path<(String, String, String)>,
) -> Response {
    let user = match require_viewer(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    state.infra.audit(
        &user,
        "console.request",
        Some(&id),
        "unavailable",
        json!({ "runtime": runtime, "workload_id": workload_id }),
    );
    ok_json(json!({
        "node_id": id,
        "runtime": runtime,
        "workload_id": workload_id,
        "available": false,
        "protocol": null,
        "reason": "Console VNC/SPICE exige proxy seguro com token temporário e revogação; não está disponível nesta versão. Nenhuma porta VNC/SPICE é exposta.",
    }))
}

pub async fn power_get(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = require_viewer(&state, &headers) {
        return response;
    }
    match state.infra.power_status(&id, &state.system_info).await {
        Ok(value) => ok_json(value),
        Err(error) => infra_error(error),
    }
}

pub async fn power_post(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_operator(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match state
        .infra
        .power_action(&id, &value, &actor, &state.system_info)
        .await
    {
        Ok(result) => ok_json(result),
        Err(error) => infra_error(error),
    }
}

pub async fn events_get(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = require_viewer(&state, &headers) {
        return response;
    }
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(100);
    ok_json(state.infra.events_json(limit))
}

pub async fn audit_get(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = require_admin(&state, &headers) {
        return response;
    }
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(100);
    ok_json(state.infra.audit_json(limit))
}

pub async fn export_jobs_list(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_viewer(&state, &headers) {
        return response;
    }
    ok_json(state.infra.export_jobs_json())
}

pub async fn export_jobs_create(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match state.infra.create_export_job(&value, &actor) {
        Ok(job) => (StatusCode::CREATED, Json(json!({ "job": job }))).into_response(),
        Err(error) => infra_error(error),
    }
}

pub async fn export_jobs_patch(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match state.infra.update_export_job(&id, &value, &actor) {
        Ok(job) => ok_json(json!({ "job": job })),
        Err(error) => infra_error(error),
    }
}

pub async fn export_jobs_delete(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let actor = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    match state.infra.delete_export_job(&id, &actor) {
        Ok(()) => ok_json(json!({ "ok": true, "id": id })),
        Err(error) => infra_error(error),
    }
}

pub async fn export_jobs_run(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let actor = match require_operator(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    match state
        .infra
        .run_export_job(&id, &state.system_info, &actor)
        .await
    {
        Ok(result) => ok_json(result),
        Err(error) => infra_error(error),
    }
}

fn export_format(format: Option<&str>) -> Result<&str, Response> {
    match format.unwrap_or("json") {
        value @ ("json" | "csv" | "prometheus") => Ok(value),
        _ => Err(api_error(
            StatusCode::BAD_REQUEST,
            "format deve ser json, csv ou prometheus.",
        )),
    }
}

fn export_nodes(query: &HashMap<String, String>) -> Result<Option<Vec<String>>, Response> {
    let Some(raw) = query.get("nodes").map(String::as_str).filter(|v| !v.trim().is_empty()) else {
        return Ok(None);
    };
    let mut nodes = Vec::new();
    for id in raw.split(',').map(str::trim) {
        if id.is_empty()
            || id.len() > 64
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            return Err(api_error(StatusCode::BAD_REQUEST, "nodes contém um ID inválido."));
        }
        nodes.push(id.to_string());
    }
    if nodes.len() > 256 {
        return Err(api_error(StatusCode::BAD_REQUEST, "nodes excede 256 itens."));
    }
    Ok(Some(nodes))
}

pub async fn export_download(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = require_viewer(&state, &headers) {
        return response;
    }
    let format = match export_format(query.get("format").map(String::as_str)) {
        Ok(format) => format,
        Err(response) => return response,
    };
    let nodes = match export_nodes(&query) {
        Ok(nodes) => nodes,
        Err(response) => return response,
    };
    let (body, content_type, extension) = match format {
        "csv" => (
            state.infra.export_csv(nodes.as_deref()),
            "text/csv; charset=utf-8",
            "csv",
        ),
        "prometheus" => (
            state.infra.prometheus(&state.system_info),
            "text/plain; version=0.0.4; charset=utf-8",
            "prom",
        ),
        _ => {
            let value = state.infra.export_bundle(nodes.as_deref(), &state.system_info);
            (
                serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".into()),
                "application/json; charset=utf-8",
                "json",
            )
        }
    };
    let mut response = (StatusCode::OK, body).into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(content_type) {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    if let Ok(value) = axum::http::HeaderValue::from_str(&format!(
        "attachment; filename=\"cobaltdeck-export-{}.{extension}\"",
        now_secs()
    )) {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

pub async fn prometheus_export(
    State(state): State<SharedState>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_viewer(&state, &headers) {
        return response;
    }
    let body = state.infra.prometheus(&state.system_info);
    let mut response = (StatusCode::OK, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    response
}

pub(super) fn certificate_fingerprint(pem: &[u8]) -> Result<String, String> {
    let der = openssl::x509::X509::from_pem(pem)
        .and_then(|cert| cert.to_der())
        .map_err(|_| "certificado PEM inválido".to_string())?;
    Ok(format!("{:x}", Sha256::digest(der)))
}

pub fn router() -> Router<SharedState> {
    Router::new()
        .route(
            "/api/v1/infrastructure/config",
            get(config_get).patch(config_patch),
        )
        .route(
            "/api/v1/infrastructure/access",
            get(access_get).patch(access_patch),
        )
        .route("/api/v1/infrastructure/overview", get(overview))
        .route("/api/v1/infrastructure/events", get(events_get))
        .route("/api/v1/infrastructure/audit", get(audit_get))
        .route("/api/v1/infrastructure/export/download", get(export_download))
        .route(
            "/api/v1/infrastructure/metrics/prometheus",
            get(prometheus_export),
        )
        .route(
            "/api/v1/infrastructure/export-jobs",
            get(export_jobs_list).post(export_jobs_create),
        )
        .route(
            "/api/v1/infrastructure/export-jobs/{job_id}",
            axum::routing::patch(export_jobs_patch).delete(export_jobs_delete),
        )
        .route(
            "/api/v1/infrastructure/export-jobs/{job_id}/run",
            axum::routing::post(export_jobs_run),
        )
        .route(
            "/api/v1/infrastructure/nodes",
            get(nodes_list).post(node_create),
        )
        .route(
            "/api/v1/infrastructure/nodes/provision",
            axum::routing::post(node_provision),
        )
        .route(
            "/api/v1/infrastructure/nodes/{node_id}",
            get(node_get).patch(node_update).delete(node_delete),
        )
        .route(
            "/api/v1/infrastructure/nodes/{node_id}/connections",
            get(connections_get),
        )
        .route(
            "/api/v1/infrastructure/nodes/{node_id}/enrollment",
            axum::routing::post(enrollment_create),
        )
        .route(
            "/api/v1/infrastructure/nodes/{node_id}/test-connection",
            axum::routing::post(connection_test),
        )
        .route(
            "/api/v1/infrastructure/nodes/{node_id}/capabilities",
            get(capabilities),
        )
        .route(
            "/api/v1/infrastructure/nodes/{node_id}/metrics",
            get(metrics),
        )
        .route(
            "/api/v1/infrastructure/nodes/{node_id}/workloads",
            get(workloads_get),
        )
        .route(
            "/api/v1/infrastructure/nodes/{node_id}/operations",
            axum::routing::post(operation_post),
        )
        .route(
            "/api/v1/infrastructure/nodes/{node_id}/workloads/{runtime}/{workload_id}/logs",
            get(logs_get),
        )
        .route(
            "/api/v1/infrastructure/nodes/{node_id}/workloads/{runtime}/{workload_id}/console",
            get(console_get),
        )
        .route(
            "/api/v1/infrastructure/nodes/{node_id}/power",
            get(power_get).post(power_post),
        )
        .route("/api/v1/infrastructure/agent/master", get(agent_master))
        .route(
            "/api/v1/infrastructure/agent/enroll",
            axum::routing::post(agent_enroll),
        )
        .route(
            "/api/v1/infrastructure/agent/ingest",
            axum::routing::post(agent_ingest),
        )
        // As cargas da API são pequenas; rejeita payloads abusivos antes do
        // parse JSON sem alterar os limites das rotas existentes.
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
}
