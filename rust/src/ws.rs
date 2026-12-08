//! WebSocket de métricas (`/ws/metrics`) — paridade com `app/main.py`.
//!
//! Mesmo protocolo: `hello` com sistema + histórico, depois `sample` a cada
//! leitura nova; o token do cookie é capturado no handshake e revalidado a
//! cada iteração, fechando com 4401 quando a sessão expira (como no Python).

use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::{header, HeaderMap};
use axum::response::IntoResponse;
use serde_json::json;

use crate::auth;
use crate::routes::SharedState;
use crate::terminal;

/// Rejeição de handshake WebSocket como no Python: `websocket.close(4401)`
/// antes do `accept()` vira **HTTP 403** no Starlette (corpo vazio).
fn ws_rejeitado() -> axum::response::Response {
    axum::http::StatusCode::FORBIDDEN.into_response()
}

pub async fn metrics_socket(state: SharedState, headers: HeaderMap, upgrade: WebSocketUpgrade) -> axum::response::Response {
    // Mesma checagem de origem do Python: ausente é permitido; presente, precisa bater com o Host.
    let origin_ok = match headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        None => true,
        Some(origin) => {
            let origin_host = url_host(origin);
            let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
            origin_host == host
        }
    };
    let token = auth::cookie_from(headers.get(header::COOKIE).and_then(|v| v.to_str().ok()), auth::COOKIE);
    let session_valid = state.auth.get_session(token.as_deref()).is_some();

    if !origin_ok || !session_valid {
        return ws_rejeitado();
    }
    upgrade.on_upgrade(move |socket| handle_socket(socket, state, token))
}

/// `/ws/terminal`: mesma checagem de origem e sessão do Python (4401 em caso
/// de falha); o usuário vem da sessão e o PTY é aberto em `terminal`.
pub async fn terminal_socket(state: SharedState, headers: HeaderMap, upgrade: WebSocketUpgrade) -> axum::response::Response {
    let origin_ok = match headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        None => true,
        Some(origin) => {
            let origin_host = url_host(origin);
            let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
            origin_host == host
        }
    };
    let token = auth::cookie_from(headers.get(header::COOKIE).and_then(|v| v.to_str().ok()), auth::COOKIE);
    let user = match state.auth.get_session(token.as_deref()) {
        Some(u) => u,
        None => return ws_rejeitado(),
    };
    if !origin_ok {
        return ws_rejeitado();
    }
    upgrade.on_upgrade(move |socket| terminal::handle(socket, user))
}

fn url_host(origin: &str) -> String {
    origin
        .trim_start_matches("ws://")
        .trim_start_matches("wss://")
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .split('/')
        .next()
        .unwrap_or("")
        .to_string()
}

async fn handle_socket(mut socket: WebSocket, state: SharedState, token: Option<String>) {
    // hello com o snapshot estático e o histórico atual.
    let hello = json!({
        "type": "hello",
        "system": state.system_info,
        "history": state.sampler.history_list(),
    });
    if socket.send(Message::text(hello.to_string())).await.is_err() {
        return;
    }

    let mut last_ts = 0.0f64;
    loop {
        tokio::time::sleep(Duration::from_millis(400)).await;
        // Sessão ainda viva? (revogação em logout encerra o stream, como no Python)
        if state.auth.get_session(token.as_deref()).is_none() {
            let _ = socket
                .send(Message::Close(Some(CloseFrame {
                    code: 4401,
                    reason: "Sessão expirada".into(),
                })))
                .await;
            return;
        }
        let sample = state.sampler.latest.read().unwrap().clone();
        if let Some(sample) = sample {
            if sample.ts != last_ts {
                last_ts = sample.ts;
                let mut payload = sample.to_json();
                payload["type"] = json!("sample");
                if socket.send(Message::text(payload.to_string())).await.is_err() {
                    return;
                }
            }
        }
        // Drena mensagens do cliente (ping/close) sem bloquear o loop.
        loop {
            match tokio::time::timeout(Duration::from_millis(1), socket.recv()).await {
                Ok(Some(Ok(_msg))) => continue, // mensagem ignorada
                Ok(Some(Err(_))) | Ok(None) => return, // erro ou stream encerrado
                Err(_) => break,                // timeout: volta ao laço principal
            }
        }
    }
}
