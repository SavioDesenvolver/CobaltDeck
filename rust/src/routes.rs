//! Rotas HTTP da Fase 1 da migração — paridade de JSON com `app/main.py`.
//!
//! Fase 1 cobre: login/me, system, processes, settings/preferences, energia e
//! /ws/metrics. Fase 2: discos, IPMI. Fase 3: arquivos, montagens,
//! transferências, terminal PTY, mídias.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Query, State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::auth::{Auth, COOKIE, SESSION_TTL};
use crate::disks::InventoryService;
use crate::ipmi::IpmiService;
use crate::netproc::NetworkProcessMonitor;
use crate::settings::{Settings, UserPrefs};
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

fn ok_json(value: Value) -> Response {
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
        .route("/ws/metrics", get(ws_metrics))
        .route(
            "/api/{*rest}",
            get(api_not_found).post(api_not_found).put(api_not_found).delete(api_not_found),
        )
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

fn secure_cookie(headers: &HeaderMap) -> bool {
    headers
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
    if secure_cookie(&headers) {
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

async fn ws_metrics(
    State(state): State<SharedState>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    ws::metrics_socket(state, headers, upgrade).await
}

/// Endpoints ainda não migrados: JSON 404 (o fallback estático devolveria HTML).
pub async fn api_not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({ "detail": "Not Found" }))).into_response()
}
