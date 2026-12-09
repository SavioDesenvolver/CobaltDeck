//! Rotas HTTP da Fase 1 da migração — paridade de JSON com `app/main.py`.
//!
//! Fase 1 cobre: login/me, system, processes, settings/preferences, energia e
//! /ws/metrics. Fase 2: discos, IPMI. Fase 3: arquivos, montagens,
//! transferências e terminal PTY (mídias e TLS pendentes).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::auth::{Auth, COOKIE, SESSION_TTL};
use crate::disks::InventoryService;
use crate::files;
use crate::ipmi::IpmiService;
use crate::mounts::{self, MountManager};
use crate::netproc::NetworkProcessMonitor;
use crate::settings::{Settings, UserPrefs};
use crate::transfers::TransferManager;
use crate::update::UpdateManager;
use crate::{energy, metrics, procs, ws};

pub struct AppState {
    pub auth: Arc<Auth>,
    pub settings: Arc<Settings>,
    pub prefs: Arc<UserPrefs>,
    pub sampler: Arc<metrics::Sampler>,
    pub system_info: Value,
    pub energy: Arc<energy::EnergyRecorder>,
    pub ipmi: Arc<IpmiService>,
    pub disks: Arc<InventoryService>,
    pub netproc: Arc<NetworkProcessMonitor>,
    pub transfers: Arc<TransferManager>,
    pub media: Arc<crate::media::MediaManager>,
    pub updater: Arc<UpdateManager>,
    pub mounts: Arc<MountManager>,
    /// Servindo HTTPS diretamente (equivale a `request.url.scheme == "https"`).
    pub tls: bool,
    pub procs: Arc<Mutex<sysinfo::System>>,
}

pub type SharedState = Arc<AppState>;

pub fn api_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "detail": message }))).into_response()
}

pub fn unauthorized() -> Response {
    api_error(StatusCode::UNAUTHORIZED, "Sessão expirada. Entre de novo.")
}

/// `Depends(current_user)` do Python: valida o cookie e devolve o usuário.
pub fn require_user(state: &AppState, headers: &HeaderMap) -> Result<String, Response> {
    let token = crate::auth::cookie_from(headers.get(header::COOKIE).and_then(|v| v.to_str().ok()), COOKIE);
    state
        .auth
        .get_session(token.as_deref())
        .ok_or_else(unauthorized)
}

pub fn ok_json(value: Value) -> Response {
    (StatusCode::OK, Json(value)).into_response()
}

pub fn router(state: SharedState) -> Router {
    Router::new()
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/me", get(me))
        .route("/api/system", get(get_system))
        .route("/api/processes", get(get_processes))
        .route("/api/settings", get(get_settings).post(post_settings))
        .route("/api/preferences", get(get_prefs).post(post_prefs))
        .route("/api/energy/summary", get(energy_summary))
        .route("/api/energy/history", get(energy_history))
        .route("/api/energy/profile", get(energy_profile))
        .route("/api/ipmi", get(get_ipmi))
        .route("/api/ipmi/fan", post(post_ipmi_fan))
        .route("/api/disks", get(get_disks))
        .route("/api/network/processes", get(get_network_processes))
        .route("/api/files/places", get(files_places))
        .route("/api/files/list", get(files_list))
        .route("/api/files/mkdir", post(files_mkdir))
        .route("/api/files/rename", post(files_rename))
        .route("/api/files/delete", post(files_delete))
        .route("/api/files/upload", post(files_upload))
        .route("/api/files/download", get(files_download))
        .route("/api/files/view", get(files_view))
        .route("/api/files/mounts", get(files_mounts).post(files_mounts_create))
        .route("/api/files/mounts/{mount_id}/remount", post(files_mounts_remount))
        .route("/api/files/mounts/{mount_id}", axum::routing::delete(files_mounts_delete))
        .route("/api/files/move", post(files_move))
        .route("/api/files/copy", post(files_copy))
        .route("/api/transfers", get(get_transfers).post(post_transfers).delete(delete_transfers))
        .route("/api/transfers/{job_id}/cancel", post(post_transfer_cancel))
        .route("/api/media/devices", get(media_devices))
        .route("/api/media/jobs", get(media_jobs_list).delete(media_jobs_clear))
        .route("/api/media/jobs/{job_id}", get(media_job_detail))
        .route("/api/media/jobs/{job_id}/cancel", post(media_job_cancel))
        .route("/api/media/lto/control", post(media_lto_control))
        .route("/api/media/lto/list", post(media_lto_list))
        .route("/api/media/lto/read", post(media_lto_read))
        .route("/api/media/lto/write", post(media_lto_write))
        .route("/api/media/optical/control", post(media_optical_control))
        .route("/api/media/optical/read_iso", post(media_optical_read_iso))
        .route("/api/media/optical/write_iso", post(media_optical_write_iso))
        .route("/api/media/optical/write_files", post(media_optical_write_files))
        .route("/api/update/status", get(crate::update::update_status))
        .route("/api/update/check", post(crate::update::update_check))
        .route("/api/update/apply", post(crate::update::update_apply))
        .route("/ws/metrics", get(ws_metrics))
        .route("/ws/terminal", get(ws_terminal))
        .with_state(state)
}

// --------------------------------------------------------------------------
// Autenticação
// --------------------------------------------------------------------------
struct LoginBody {
    username: String,
    password: String,
}

fn parse_login(body: &[u8]) -> Result<LoginBody, Response> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|_| api_error(StatusCode::UNPROCESSABLE_ENTITY, "JSON inválido."))?;
    Ok(LoginBody {
        username: v["username"].as_str().unwrap_or("").to_string(),
        password: v["password"].as_str().unwrap_or("").to_string(),
    })
}

fn secure_cookie(state: &AppState, headers: &HeaderMap) -> bool {
    // Python: `request.url.scheme == "https" or x-forwarded-proto == "https"`.
    state.tls
        || headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .map(|v| v == "https")
            .unwrap_or(false)
}

async fn login(State(state): State<SharedState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    let ip = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .or_else(|| headers.get(header::HOST).and_then(|v| v.to_str().ok()).and_then(|h| h.split(':').next()?.parse().ok()))
        .unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));

    let wait = state.auth.locked_for(ip);
    if wait > 0 {
        return api_error(StatusCode::TOO_MANY_REQUESTS, &format!("Muitas tentativas. Tente de novo em {wait} s."));
    }
    let creds = match parse_login(&body) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let username = creds.username.trim().to_string();
    match state.auth.authenticate(&username, &creds.password) {
        "ok" => {}
        "forbidden" => {
            state.auth.failure(ip);
            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            return api_error(
                StatusCode::FORBIDDEN,
                "Este usuário não tem permissão para usar o painel. Peça para adicioná-lo ao grupo sudo.",
            );
        }
        _ => {
            state.auth.failure(ip);
            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            return api_error(StatusCode::UNAUTHORIZED, "Usuário ou senha incorretos.");
        }
    }
    state.auth.success(ip);
    let token = state.auth.create_session(&username);
    let mut cookie = format!(
        "{COOKIE}={token}; Max-Age={}; Path=/; HttpOnly; SameSite=Strict",
        SESSION_TTL.as_secs()
    );
    if secure_cookie(&state, &headers) {
        cookie.push_str("; Secure");
    }
    let mut resp = ok_json(json!({ "user": username }));
    resp.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).unwrap_or(HeaderValue::from_static("")),
    );
    resp
}

async fn logout(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let token = crate::auth::cookie_from(headers.get(header::COOKIE).and_then(|v| v.to_str().ok()), COOKIE);
    state.auth.delete_session(token.as_deref());
    let mut resp = ok_json(json!({ "ok": true }));
    resp.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&format!("{COOKIE}=; Max-Age=0; Path=/; HttpOnly; SameSite=Strict"))
            .unwrap_or(HeaderValue::from_static("")),
    );
    resp
}

async fn me(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let Ok(user) = require_user(&state, &headers) else {
        return unauthorized();
    };
    let home = procs::home_dir(&user);
    ok_json(json!({ "user": user, "home": home }))
}

// --------------------------------------------------------------------------
// Dados
// --------------------------------------------------------------------------
async fn get_system(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    ok_json(state.system_info.clone())
}

#[derive(serde::Deserialize, Default)]
pub struct ProcessQuery {
    #[serde(default)]
    sort: Option<String>,
    #[serde(default)]
    limit: Option<String>,
}

async fn get_processes(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<ProcessQuery>,
) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let sort = q.sort.as_deref().unwrap_or("cpu");
    if sort != "cpu" && sort != "mem" {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "sort inválido (use cpu ou mem).");
    }
    let limit: usize = q
        .limit
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60)
        .clamp(1, 200);
    ok_json(json!({ "rows": procs::rows(&state.procs, sort, limit) }))
}

// --------------------------------------------------------------------------
// Configurações e preferências
// --------------------------------------------------------------------------
async fn get_settings(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let latest = state.sampler.latest.read().unwrap().clone();
    let power = latest.map(|s| json!({ "w": (s.power.w * 10.0).round() / 10.0, "label": s.power.label, "estimated": s.power.estimated }));
    ok_json(json!({ "settings": state.settings.get(), "power": power }))
}

async fn post_settings(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let patch: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return api_error(StatusCode::UNPROCESSABLE_ENTITY, "JSON inválido."),
    };
    match state.settings.update(&patch) {
        Ok(settings) => ok_json(json!({ "settings": settings })),
        Err(msg) => api_error(StatusCode::UNPROCESSABLE_ENTITY, &msg),
    }
}

async fn get_prefs(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let user = match require_user(&state, &headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    ok_json(state.prefs.get(&user))
}

async fn post_prefs(State(state): State<SharedState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    let user = match require_user(&state, &headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "JSON inválido.");
    };
    let accent = v["accent"].as_str().map(|s| s.to_string());
    match state.prefs.set_accent(&user, accent.as_deref()) {
        Ok(prefs) => ok_json(prefs),
        Err(msg) => api_error(StatusCode::UNPROCESSABLE_ENTITY, &msg),
    }
}

// --------------------------------------------------------------------------
// Energia
// --------------------------------------------------------------------------
/// Erro de query no mesmo formato do Pydantic/FastAPI (detail como lista).
fn query_error(kind: &str, msg: &str, field: &str, input: &str, ctx: Value) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({ "detail": [{
            "type": kind, "loc": ["query", field], "msg": msg,
            "input": input, "ctx": ctx,
        }]})),
    )
        .into_response()
}

fn q_usize(query: &HashMap<String, String>, name: &str, default: usize, lo: usize, hi: usize) -> Result<usize, Response> {

    match query.get(name) {
        None => Ok(default),
        Some(raw) => match raw.parse::<usize>() {
            Ok(v) if v < lo => Err(query_error(
                "greater_than_equal",
                &format!("Input should be greater than or equal to {lo}"),
                name,
                raw,
                json!({ "ge": lo }),
            )),
            Ok(v) if v > hi => Err(query_error(
                "less_than_equal",
                &format!("Input should be less than or equal to {hi}"),
                name,
                raw,
                json!({ "le": hi }),
            )),
            Ok(v) => Ok(v),
            Err(_) => Err(query_error(
                "int_parsing",
                "Input should be a valid integer, unable to parse string as an integer",
                name,
                raw,
                json!({}),
            )),
        },
    }
}

async fn energy_summary(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    ok_json(state.energy.summary(&state.settings))
}

async fn energy_history(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let grouping = q.get("grouping").map(|s| s.as_str()).unwrap_or("day");
    if !matches!(grouping, "hour" | "day" | "week" | "month" | "year") {
        return query_error(
            "string_pattern_mismatch",
            "String should match pattern '^(hour|day|week|month|year)$'",
            "grouping",
            grouping,
            json!({ "pattern": "^(hour|day|week|month|year)$" }),
        );
    }
    let days = match q_usize(&q, "days", 30, 1, 1000) {
        Ok(d) => d,
        Err(r) => return r,
    };
    match state.energy.history(grouping, days as i64, &state.settings) {
        Ok(v) => ok_json(v),
        Err(msg) => api_error(StatusCode::UNPROCESSABLE_ENTITY, &msg),
    }
}

async fn energy_profile(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let days = match q_usize(&q, "days", 30, 1, 365) {
        Ok(d) => d,
        Err(r) => return r,
    };
    ok_json(state.energy.profile(days as i64, &state.settings))
}

// --------------------------------------------------------------------------
// IPMI (energia, tensões, ventoinhas)
// --------------------------------------------------------------------------
async fn get_ipmi(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let state2 = state.clone();
    let snap = tokio::task::spawn_blocking(move || state2.ipmi.snapshot(false))
        .await
        .unwrap_or_else(|_| state.ipmi.snapshot(true));
    let latest = state.sampler.latest.read().unwrap().clone();
    let mut snap = snap;
    snap["fallback_power"] = match latest.map(|s| json!({ "w": (s.power.w * 10.0).round() / 10.0, "label": s.power.label, "estimated": s.power.estimated })) {
        Some(p) => p,
        None => Value::Null,
    };
    ok_json(snap)
}

async fn post_ipmi_fan(State(state): State<SharedState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "JSON inválido.");
    };
    let mode = v["mode"].as_str().unwrap_or("").to_string();
    let target_pct = v["target_pct"].as_u64().map(|n| n as u32);
    let profile = v["profile"].as_str().map(|s| s.to_string());
    let state2 = state.clone();
    let res = tokio::task::spawn_blocking(move || state2.ipmi.set_fan(&mode, target_pct, profile.as_deref()))
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(fan_control) => ok_json(json!({ "fan_control": fan_control })),
        Err(msg) => {
            // Mesma semântica do Python: 422 para valor inválido, 400 para falha na BMC.
            if msg.starts_with("Modo inválido") || msg.starts_with("Perfil de ventoinha inválido") {
                api_error(StatusCode::UNPROCESSABLE_ENTITY, &msg)
            } else {
                api_error(StatusCode::BAD_REQUEST, &msg)
            }
        }
    }
}

async fn get_network_processes(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    // Python: local=... resolve=... (query bool; default False/True)
    let local = matches!(q.get("local").map(|s| s.as_str()), Some("1") | Some("true") | Some("True"));
    let resolve = !matches!(q.get("resolve").map(|s| s.as_str()), Some("0") | Some("false") | Some("False"));
    let state2 = state.clone();
    let snap = tokio::task::spawn_blocking(move || state2.netproc.snapshot(local, resolve))
        .await
        .unwrap_or_else(|_| json!({ "rows": [], "rates": false }));
    let mut snap = snap;
    snap["tool"] = json!(state.netproc.available);
    ok_json(snap)
}

// --------------------------------------------------------------------------
// Gerenciador de arquivos (local + SMB montado + FTP remoto)
// --------------------------------------------------------------------------
async fn files_places(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let Ok(user) = require_user(&state, &headers) else {
        return unauthorized();
    };
    let home = procs::home_dir(&user);
    let inv = state.disks.get();
    let lista_mounts = tokio::task::spawn_blocking({
        let mounts = state.mounts.clone();
        move || mounts.list_mounts()
    })
    .await
    .unwrap_or_default();
    ok_json(files::places(&home, &inv, lista_mounts))
}

async fn files_list(State(state): State<SharedState>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let path = q.get("path").cloned().unwrap_or_else(|| "/".into());
    let path = if path.is_empty() { "/".to_string() } else { path };
    let state2 = state.clone();
    let out = tokio::task::spawn_blocking(move || files::list_dir(&path, &state2.mounts))
        .await
        .unwrap_or_else(|_| json!({ "error": "falha interna", "entries": [] }));
    if let Some(err) = out["error"].as_str() {
        return api_error(StatusCode::BAD_REQUEST, err);
    }
    ok_json(out)
}

async fn files_mkdir(State(state): State<SharedState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    let Ok(user) = require_user(&state, &headers) else {
        return unauthorized();
    };
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "JSON inválido.");
    };
    let (path, name) = (v["path"].as_str().unwrap_or("").to_string(), v["name"].as_str().unwrap_or("").to_string());
    let user2 = user.clone();
    let state2 = state.clone();
    let out = tokio::task::spawn_blocking(move || files::make_dir(&path, &name, &user2, &state2.mounts))
        .await
        .unwrap_or_else(|_| json!({ "error": "falha interna" }));
    if let Some(err) = out["error"].as_str() {
        return api_error(StatusCode::BAD_REQUEST, err);
    }
    ok_json(out)
}

async fn files_rename(State(state): State<SharedState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "JSON inválido.");
    };
    let (path, new_name) = (v["path"].as_str().unwrap_or("").to_string(), v["new_name"].as_str().unwrap_or("").to_string());
    let state2 = state.clone();
    let out = tokio::task::spawn_blocking(move || files::rename_entry(&path, &new_name, &state2.mounts))
        .await
        .unwrap_or_else(|_| json!({ "error": "falha interna" }));
    if let Some(err) = out["error"].as_str() {
        return api_error(StatusCode::BAD_REQUEST, err);
    }
    ok_json(out)
}

async fn files_delete(State(state): State<SharedState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "JSON inválido.");
    };
    let path = v["path"].as_str().unwrap_or("").to_string();
    let state2 = state.clone();
    let out = tokio::task::spawn_blocking(move || files::delete_entry(&path, &state2.mounts))
        .await
        .unwrap_or_else(|_| json!({ "error": "falha interna" }));
    if let Some(err) = out["error"].as_str() {
        return api_error(StatusCode::BAD_REQUEST, err);
    }
    ok_json(out)
}

/// `GET /api/files/mounts` — lista gerenciadas + montagens de rede externas.
async fn files_mounts(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let mounts = tokio::task::spawn_blocking({
        let mounts = state.mounts.clone();
        move || mounts.list_mounts()
    })
    .await
    .unwrap_or_default();
    ok_json(json!({ "mounts": mounts }))
}

/// `POST /api/files/mounts` — cria montagem SMB ou FTP (mesmos códigos do
/// Python: 422 validação, 400 falha de execução).
async fn files_mounts_create(State(state): State<SharedState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "JSON inválido.");
    };
    let kind = v["kind"].as_str().unwrap_or("").to_string();
    if kind != "smb" && kind != "ftp" {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "Tipo de montagem inválido (use 'smb' ou 'ftp').");
    }
    let mounts = state.mounts.clone();
    let resultado = tokio::task::spawn_blocking(move || {
        if kind == "smb" {
            mounts.add_smb(
                v["name"].as_str().unwrap_or(""),
                v["host"].as_str().unwrap_or(""),
                v["share"].as_str().unwrap_or(""),
                v["username"].as_str().unwrap_or(""),
                v["password"].as_str().unwrap_or(""),
                v["domain"].as_str().unwrap_or(""),
                v["port"].as_u64().unwrap_or(445) as u16,
            )
        } else {
            mounts.add_ftp(
                v["name"].as_str().unwrap_or(""),
                v["host"].as_str().unwrap_or(""),
                v["port"].as_u64().unwrap_or(21) as u16,
                v["username"].as_str().unwrap_or(""),
                v["password"].as_str().unwrap_or(""),
                v["tls"].as_bool().unwrap_or(false),
                v["base_path"].as_str().unwrap_or("/"),
            )
        }
    })
    .await
    .unwrap_or_else(|_| Err("falha interna".into()));
    match resultado {
        Ok(mount) => ok_json(json!({ "mount": mount })),
        Err(msg) => api_error(StatusCode::BAD_REQUEST, &msg),
    }
}

/// `POST /api/files/mounts/{mount_id}/remount` — remonta SMB.
async fn files_mounts_remount(
    State(state): State<SharedState>,
    headers: HeaderMap,
    axum::extract::Path(mount_id): axum::extract::Path<String>,
) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let mounts = state.mounts.clone();
    let resultado = tokio::task::spawn_blocking(move || mounts.remount_smb(&mount_id))
        .await
        .unwrap_or_else(|_| Err("falha interna".into()));
    match resultado {
        Ok(mount) => ok_json(json!({ "mount": mount })),
        Err(msg) => {
            if msg.contains("não encontrado") {
                api_error(StatusCode::NOT_FOUND, &msg)
            } else {
                api_error(StatusCode::BAD_REQUEST, &msg)
            }
        }
    }
}

/// `DELETE /api/files/mounts/{mount_id}` — desmonta e remove.
async fn files_mounts_delete(
    State(state): State<SharedState>,
    headers: HeaderMap,
    axum::extract::Path(mount_id): axum::extract::Path<String>,
) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let mounts = state.mounts.clone();
    let resultado = tokio::task::spawn_blocking(move || mounts.remove_mount(&mount_id))
        .await
        .unwrap_or_else(|_| Err("falha interna".into()));
    match resultado {
        Ok(ok) => ok_json(ok),
        Err(msg) => {
            if msg == "Montagem não encontrada." {
                api_error(StatusCode::NOT_FOUND, &msg)
            } else {
                api_error(StatusCode::BAD_REQUEST, &msg)
            }
        }
    }
}

// --------------------------------------------------------------------------
// Transferências em segundo plano (local↔local; FTP entra na fase 3b)
// --------------------------------------------------------------------------
async fn get_transfers(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    ok_json(json!({ "jobs": state.transfers.list_jobs() }))
}

/// Corpo comum de `/api/transfers` (op, sources, dst_dir) e `/api/files/move`
/// + `/api/files/copy` (src, dst_dir).
fn parse_corpo_xfer(v: &Value) -> (Option<String>, Vec<String>, Option<String>) {
    let op = v["op"].as_str().map(str::to_string);
    let sources = v["sources"].as_array().map(|a| {
        a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect::<Vec<_>>()
    });
    let dst_dir = v["dst_dir"].as_str().map(str::to_string);
    (op, sources.unwrap_or_default(), dst_dir)
}

async fn post_transfers(State(state): State<SharedState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    let user = match require_user(&state, &headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "JSON inválido.");
    };
    let (op, sources, dst_dir) = parse_corpo_xfer(&v);
    let (Some(op), Some(dst_dir)) = (op, dst_dir) else {
        // Python: pydantic exige op/sources/dst_dir → 422
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "JSON inválido.");
    };
    match state.transfers.enqueue(&op, sources, &dst_dir, &user) {
        Ok(job) => ok_json(json!({ "job": job })),
        Err(msg) => api_error(StatusCode::UNPROCESSABLE_ENTITY, &msg),
    }
}

async fn post_transfer_cancel(
    State(state): State<SharedState>,
    headers: HeaderMap,
    axum::extract::Path(job_id): axum::extract::Path<String>,
) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    match state.transfers.cancel(&job_id) {
        Some(job) => ok_json(json!({ "job": job })),
        None => api_error(StatusCode::NOT_FOUND, "Transferência não encontrada."),
    }
}

async fn delete_transfers(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    ok_json(state.transfers.clear_finished())
}

/// `/api/files/move` e `/api/files/copy`: um único item, erro 400 (como o
/// Python, que captura ValueError → 400 nestas rotas).
async fn arquivos_xfer(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
    op: &str,
) -> Response {
    let user = match require_user(&state, &headers) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "JSON inválido.");
    };
    let Some(src) = v["src"].as_str().map(str::to_string) else {
        // Python: pydantic exige src/dst_dir → 422
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "JSON inválido.");
    };
    let Some(dst_dir) = v["dst_dir"].as_str().map(str::to_string) else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "JSON inválido.");
    };
    match state.transfers.enqueue(op, vec![src], &dst_dir, &user) {
        Ok(job) => ok_json(job),
        Err(msg) => api_error(StatusCode::BAD_REQUEST, &msg),
    }
}

async fn files_move(State(state): State<SharedState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    arquivos_xfer(State(state), headers, body, "move").await
}

async fn files_copy(State(state): State<SharedState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    arquivos_xfer(State(state), headers, body, "copy").await
}

/// Sobe o campo `file` do multipart para `dest` (chunks de 1 MiB, como o Python).
async fn stream_upload_to_file(field: &mut axum::extract::multipart::Field<'_>, dest: &Path) -> Result<u64, String> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::File::create(dest).await.map_err(|e| e.to_string())?;
    let mut size: u64 = 0;
    loop {
        match field.chunk().await {
            Ok(Some(chunk)) => {
                file.write_all(&chunk).await.map_err(|e| e.to_string())?;
                size += chunk.len() as u64;
            }
            Ok(None) => break,
            Err(e) => return Err(e.to_string()),
        }
    }
    file.flush().await.map_err(|e| e.to_string())?;
    Ok(size)
}

async fn files_upload(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    mut multipart: axum::extract::Multipart,
) -> Response {
    let Ok(user) = require_user(&state, &headers) else {
        return unauthorized();
    };
    let Some(path) = q.get("path").cloned() else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "path obrigatório.");
    };
    loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                if field.name() == Some("file") {
                    // O corpo precisa ser lido dentro deste loop (streaming).
                    let safe = field
                        .file_name()
                        .map(|n| Path::new(n).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default())
                        .unwrap_or_default();
                    if safe.is_empty() || safe == "." || safe == ".." {
                        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "Nome de arquivo inválido.");
                    }
                    // Ramo FTP (main.py: temporário local + STOR; erro → 400)
                    if path.starts_with("ftp://") {
                        let tmp = std::env::temp_dir().join(format!(
                            "painel-up-{}-{}",
                            std::process::id(),
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.subsec_nanos())
                                .unwrap_or(0)
                        ));
                        let size = match stream_upload_to_file(&mut { field }, &tmp).await {
                            Ok(s) => s,
                            Err(msg) => {
                                let _ = std::fs::remove_file(&tmp);
                                return api_error(StatusCode::BAD_REQUEST, &msg);
                            }
                        };
                        let mounts = state.mounts.clone();
                        let tmp2 = tmp.clone();
                        let resultado =
                            tokio::task::spawn_blocking(move || files::ftp_upload_file(&path, &safe, &tmp2, &mounts))
                                .await
                                .unwrap_or_else(|_| Err("falha interna".into()));
                        let _ = std::fs::remove_file(&tmp);
                        return match resultado {
                            Ok(dest_uri) => ok_json(json!({ "ok": true, "path": dest_uri, "size": size })),
                            Err(msg) => api_error(StatusCode::BAD_REQUEST, &msg),
                        };
                    }
                    let dest = std::path::Path::new(&path).join(&safe);
                    match stream_upload_to_file(&mut { field }, &dest).await {
                        Ok(size) => {
                            files::chown_to_user(&dest, &user);
                            return ok_json(json!({
                                "ok": true, "path": dest.display().to_string(), "size": size,
                            }));
                        }
                        Err(msg) => return api_error(StatusCode::FORBIDDEN, &msg),
                    }
                }
            }
            Ok(None) => break,
            Err(e) => return api_error(StatusCode::UNPROCESSABLE_ENTITY, &e.to_string()),
        }
    }
    api_error(StatusCode::UNPROCESSABLE_ENTITY, "Campo 'file' ausente.")
}

/// `_serve_file` do Python: FTP baixa para temporário e serve; local abre
/// direto. `anexo` define attachment (download) ou inline (view).
async fn servir_arquivo(state: &SharedState, path: &str, anexo: bool) -> Response {
    let disposicao = if anexo { "attachment" } else { "inline" };
    if mounts::is_ftp_path(path) {
        let mounts = state.mounts.clone();
        let p = path.to_string();
        let baixado = tokio::task::spawn_blocking(move || files::ftp_download_to_temp(&p, &mounts))
            .await
            .unwrap_or_else(|_| Err("falha interna".into()));
        let (tmp, name, mime) = match baixado {
            Ok(v) => v,
            Err(msg) => return api_error(StatusCode::NOT_FOUND, &msg),
        };
        match tokio::fs::File::open(&tmp).await {
            Ok(file) => {
                let stream = tokio_util::io::ReaderStream::new(file);
                let mut resp = Response::new(axum::body::Body::from_stream(stream));
                resp.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_str(&mime).unwrap_or(header::HeaderValue::from_static("application/octet-stream")));
                if let Ok(v) = header::HeaderValue::from_str(&format!("{}; filename=\"{}\"", disposicao, name.replace('"', ""))) {
                    resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
                }
                resp
            }
            Err(e) => api_error(StatusCode::FORBIDDEN, &e.to_string()),
        }
    } else {
        let p = std::path::PathBuf::from(path);
        let Ok(meta) = tokio::fs::metadata(&p).await else {
            return api_error(StatusCode::NOT_FOUND, "Arquivo não encontrado.");
        };
        if !meta.is_file() {
            return api_error(StatusCode::NOT_FOUND, "Arquivo não encontrado.");
        }
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "arquivo".into());
        let mime = files::get_mime(path, true);
        match tokio::fs::File::open(&p).await {
            Ok(file) => {
                let stream = tokio_util::io::ReaderStream::new(file);
                let mut resp = Response::new(axum::body::Body::from_stream(stream));
                resp.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_str(&mime).unwrap_or(header::HeaderValue::from_static("application/octet-stream")));
                if let Ok(v) = header::HeaderValue::from_str(&format!("{}; filename=\"{}\"", disposicao, name.replace('"', ""))) {
                    resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
                }
                resp
            }
            Err(e) => api_error(StatusCode::FORBIDDEN, &e.to_string()),
        }
    }
}

async fn files_download(State(state): State<SharedState>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let Some(path) = q.get("path").cloned() else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "path obrigatório.");
    };
    servir_arquivo(&state, &path, true).await
}

async fn files_view(State(state): State<SharedState>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let Some(path) = q.get("path").cloned() else {
        return api_error(StatusCode::UNPROCESSABLE_ENTITY, "path obrigatório.");
    };
    servir_arquivo(&state, &path, false).await
}

async fn get_disks(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if require_user(&state, &headers).is_err() {
        return unauthorized();
    }
    let state2 = state.clone();
    let inv = tokio::task::spawn_blocking(move || state2.disks.get())
        .await
        .unwrap_or_else(|_| state.disks.get());
    ok_json(inv)
}

// --------------------------------------------------------------------------
// Mídias removíveis: fitas LTO e CD/DVD (recurso beta)
// --------------------------------------------------------------------------
/// `Depends(require_beta_media)`: sessão válida + recurso habilitado nas
/// configurações; caso contrário, 403 com a mesma mensagem do Python.
fn require_beta_media(state: &AppState, headers: &HeaderMap) -> Result<String, Response> {
    let user = require_user(state, headers)?;
    let beta = state
        .settings
        .get()
        .get("beta_media_drives")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !beta {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "O suporte beta a fitas LTO e CD/DVD está desativado em Configurações.",
        ));
    }
    Ok(user)
}

/// `_run_media_job` (422 para ValueError; 400 para FileNotFound/Exists/Runtime).
fn media_error(exc: crate::media::MediaError) -> Response {
    use crate::media::MediaError;
    match exc {
        MediaError::Value(msg) => api_error(StatusCode::UNPROCESSABLE_ENTITY, &msg),
        MediaError::NotFound(msg) | MediaError::Exists(msg) | MediaError::Runtime(msg) => {
            api_error(StatusCode::BAD_REQUEST, &msg)
        }
        MediaError::Cancelled => api_error(StatusCode::BAD_REQUEST, "Cancelada pelo usuário."),
    }
}

fn media_json(body: &[u8]) -> Result<Value, Response> {
    serde_json::from_slice(body)
        .map_err(|_| api_error(StatusCode::UNPROCESSABLE_ENTITY, "JSON inválido."))
}

fn media_body_string(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn media_body_bool(v: &Value, key: &str, default: bool) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn media_body_list(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|m| m.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn media_falha_interna() -> crate::media::MediaError {
    crate::media::MediaError::Runtime("falha interna".into())
}

async fn media_devices(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(resp) = require_beta_media(&state, &headers) {
        return resp;
    }
    let inv = tokio::task::spawn_blocking(crate::media::list_media_inventory)
        .await
        .unwrap_or_else(|_| json!({ "lto": [], "optical": [], "tools": {}, "mock": false }));
    ok_json(inv)
}

async fn media_jobs_list(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(resp) = require_beta_media(&state, &headers) {
        return resp;
    }
    ok_json(json!({ "jobs": state.media.list_jobs() }))
}

async fn media_jobs_clear(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(resp) = require_beta_media(&state, &headers) {
        return resp;
    }
    ok_json(state.media.clear_finished())
}

async fn media_job_detail(
    State(state): State<SharedState>,
    headers: HeaderMap,
    axum::extract::Path(job_id): axum::extract::Path<String>,
) -> Response {
    if let Err(resp) = require_beta_media(&state, &headers) {
        return resp;
    }
    match state.media.get_job(&job_id) {
        Ok(job) => ok_json(json!({ "job": job })),
        Err(crate::media::MediaError::NotFound(msg)) => api_error(StatusCode::NOT_FOUND, &msg),
        Err(exc) => media_error(exc),
    }
}

async fn media_job_cancel(
    State(state): State<SharedState>,
    headers: HeaderMap,
    axum::extract::Path(job_id): axum::extract::Path<String>,
) -> Response {
    if let Err(resp) = require_beta_media(&state, &headers) {
        return resp;
    }
    match state.media.cancel(&job_id) {
        Ok(job) => ok_json(json!({ "job": job })),
        Err(crate::media::MediaError::NotFound(msg)) => api_error(StatusCode::NOT_FOUND, &msg),
        Err(exc) => media_error(exc),
    }
}

async fn media_lto_control(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let user = match require_beta_media(&state, &headers) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let v = match media_json(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let device = media_body_string(&v, "device");
    let action = media_body_string(&v, "action");

    if action == "status" {
        let out = tokio::task::spawn_blocking(move || crate::media::lto_quick_status(&device))
            .await
            .unwrap_or_else(|_| Err(media_falha_interna()));
        return match out {
            Ok(status) => ok_json(status),
            Err(exc) => media_error(exc),
        };
    }

    let action = if action == "eject" { "offline".to_string() } else { action };
    let media = state.media.clone();
    let out = tokio::task::spawn_blocking(move || media.enqueue_lto_control(&device, &action, &user))
        .await
        .unwrap_or_else(|_| Err(media_falha_interna()));
    match out {
        Ok(job) => ok_json(json!({ "job": job })),
        Err(exc) => media_error(exc),
    }
}

async fn media_lto_list(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let user = match require_beta_media(&state, &headers) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let v = match media_json(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let device = media_body_string(&v, "device");
    let rewind_first = media_body_bool(&v, "rewind_first", true);
    let block_factor = v.get("block_factor").cloned();
    let media = state.media.clone();
    let out = tokio::task::spawn_blocking(move || {
        media.enqueue_lto_list(&device, rewind_first, block_factor.as_ref(), &user)
    })
    .await
    .unwrap_or_else(|_| Err(media_falha_interna()));
    match out {
        Ok(job) => ok_json(json!({ "job": job })),
        Err(exc) => media_error(exc),
    }
}

async fn media_lto_read(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let user = match require_beta_media(&state, &headers) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let v = match media_json(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let device = media_body_string(&v, "device");
    let dst_dir = media_body_string(&v, "dst_dir");
    let rewind_first = media_body_bool(&v, "rewind_first", true);
    let members = media_body_list(&v, "members");
    let block_factor = v.get("block_factor").cloned();
    let media = state.media.clone();
    let out = tokio::task::spawn_blocking(move || {
        media.enqueue_lto_read(
            &device,
            &dst_dir,
            rewind_first,
            members,
            block_factor.as_ref(),
            &user,
        )
    })
    .await
    .unwrap_or_else(|_| Err(media_falha_interna()));
    match out {
        Ok(job) => ok_json(json!({ "job": job })),
        Err(exc) => media_error(exc),
    }
}

async fn media_lto_write(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let user = match require_beta_media(&state, &headers) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let v = match media_json(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let device = media_body_string(&v, "device");
    let sources = media_body_list(&v, "sources");
    let mode = v
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("append")
        .to_string();
    let block_factor = v.get("block_factor").cloned();
    let media = state.media.clone();
    let out = tokio::task::spawn_blocking(move || {
        media.enqueue_lto_write(&device, sources, &mode, block_factor.as_ref(), &user)
    })
    .await
    .unwrap_or_else(|_| Err(media_falha_interna()));
    match out {
        Ok(job) => ok_json(json!({ "job": job })),
        Err(exc) => media_error(exc),
    }
}

async fn media_optical_control(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let user = match require_beta_media(&state, &headers) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let v = match media_json(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let device = media_body_string(&v, "device");
    let action = media_body_string(&v, "action");

    if action == "blank_fast" || action == "blank_all" {
        let mode = if action == "blank_fast" { "fast" } else { "all" };
        let media = state.media.clone();
        let out = tokio::task::spawn_blocking(move || media.enqueue_optical_blank(&device, mode, &user))
            .await
            .unwrap_or_else(|_| Err(media_falha_interna()));
        return match out {
            Ok(job) => ok_json(json!({ "job": job })),
            Err(exc) => media_error(exc),
        };
    }

    let out = tokio::task::spawn_blocking(move || crate::media::optical_control(&device, &action))
        .await
        .unwrap_or_else(|_| Err(media_falha_interna()));
    match out {
        Ok(resultado) => ok_json(resultado),
        Err(exc) => media_error(exc),
    }
}

async fn media_optical_read_iso(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let user = match require_beta_media(&state, &headers) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let v = match media_json(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let device = media_body_string(&v, "device");
    let dst_dir = media_body_string(&v, "dst_dir");
    let filename = v
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or("disco.iso")
        .to_string();
    let media = state.media.clone();
    let out = tokio::task::spawn_blocking(move || {
        media.enqueue_optical_read_iso(&device, &dst_dir, &filename, &user)
    })
    .await
    .unwrap_or_else(|_| Err(media_falha_interna()));
    match out {
        Ok(job) => ok_json(json!({ "job": job })),
        Err(exc) => media_error(exc),
    }
}

async fn media_optical_write_iso(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let user = match require_beta_media(&state, &headers) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let v = match media_json(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let device = media_body_string(&v, "device");
    let iso_path = media_body_string(&v, "iso_path");
    let eject_after = media_body_bool(&v, "eject_after", true);
    let speed = v.get("speed").cloned();
    let media = state.media.clone();
    let out = tokio::task::spawn_blocking(move || {
        media.enqueue_optical_write_iso(&device, &iso_path, speed.as_ref(), eject_after, &user)
    })
    .await
    .unwrap_or_else(|_| Err(media_falha_interna()));
    match out {
        Ok(job) => ok_json(json!({ "job": job })),
        Err(exc) => media_error(exc),
    }
}

async fn media_optical_write_files(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let user = match require_beta_media(&state, &headers) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let v = match media_json(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let device = media_body_string(&v, "device");
    let sources = media_body_list(&v, "sources");
    let volume_label = v
        .get("volume_label")
        .and_then(Value::as_str)
        .unwrap_or("COBALTDECK")
        .to_string();
    let multisession = media_body_bool(&v, "multisession", false);
    let eject_after = media_body_bool(&v, "eject_after", true);
    let speed = v.get("speed").cloned();
    let media = state.media.clone();
    let out = tokio::task::spawn_blocking(move || {
        media.enqueue_optical_write_files(
            &device,
            sources,
            &volume_label,
            multisession,
            speed.as_ref(),
            eject_after,
            &user,
        )
    })
    .await
    .unwrap_or_else(|_| Err(media_falha_interna()));
    match out {
        Ok(job) => ok_json(json!({ "job": job })),
        Err(exc) => media_error(exc),
    }
}

async fn ws_metrics(
    State(state): State<SharedState>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    // GET sem upgrade (ou com cabeçalhos inválidos) não é uma rota WebSocket
    // para o Starlette: cai no mount estático e vira 404 JSON.
    match upgrade {
        Ok(u) => ws::metrics_socket(state, headers, u).await,
        Err(_) => api_error(StatusCode::NOT_FOUND, "Not Found"),
    }
}

async fn ws_terminal(
    State(state): State<SharedState>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    match upgrade {
        Ok(u) => ws::terminal_socket(state, headers, u).await,
        Err(_) => api_error(StatusCode::NOT_FOUND, "Not Found"),
    }
}
