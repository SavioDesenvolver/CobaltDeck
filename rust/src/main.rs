//! CobaltDeck em Rust — Fase 1 da migração.
//!
//! Servidor HTTP/HTTPS (axum/tokio + rustls) que replica os contratos JSON do
//! backend Python e serve o mesmo frontend em `static/` sem alterações.
//! Variáveis idênticas: PANEL_HOST, PANEL_PORT, PANEL_DATA_DIR,
//! PANEL_STATIC_DIR, PANEL_DEV_AUTH, PANEL_TLS_CERT, PANEL_TLS_KEY.

mod auth;
mod disks;
mod energy;
mod files;
mod ipmi;
mod infra;
mod media;
mod metrics;
mod mounts;
mod pyd;
mod netproc;
mod procs;
mod routes;
mod settings;
mod terminal;
mod transfers;
mod update;
mod ws;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use tower_http::services::ServeDir;

use metrics::Sample;

fn data_dir() -> PathBuf {
    let wanted = PathBuf::from(std::env::var("PANEL_DATA_DIR").unwrap_or_else(|_| "/var/lib/painel".into()));
    if wanted.is_dir() || std::fs::create_dir_all(&wanted).is_ok() {
        let probe = wanted.join(".write-test");
        if std::fs::write(&probe, b"ok").is_ok() {
            let _ = std::fs::remove_file(&probe);
            return wanted;
        }
    }
    let fallback = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../data");
    let _ = std::fs::create_dir_all(&fallback);
    eprintln!("aviso: sem permissão em {}; usando {}", wanted.display(), fallback.display());
    fallback
}

fn static_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("PANEL_STATIC_DIR") {
        return PathBuf::from(dir);
    }
    // Resolve o frontend sem depender do caminho de compilação (que pode estar
    // congelado em cache de outra máquina): binário ao lado de `static/`,
    // diretório atual e, por último, o layout de desenvolvimento do crate.
    let candidates = [
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join("static"))),
        std::env::current_dir().ok().map(|dir| dir.join("static")),
        Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../static")),
    ];
    for candidate in candidates.into_iter().flatten() {
        if candidate.join("index.html").is_file() {
            return candidate;
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../static")
}

/// Raiz das montagens SMB (`PANEL_MOUNT_ROOT`, padrão /mnt/painel).
fn mount_root() -> PathBuf {
    std::env::var("PANEL_MOUNT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/mnt/painel"))
}

const CSP: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; \
media-src 'self' blob:; frame-src 'self'; connect-src 'self' ws: wss:; frame-ancestors 'none'; \
base-uri 'none'; form-action 'self'";

/// Corpo JSON fixo do FastAPI/Starlette para erros de roteamento.
fn json_error(resp: &mut Response, method: &Method, status: StatusCode, body: &'static str) {
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    // O corpo foi trocado; não deixe um Content-Length antigo (0) truncá-lo.
    h.remove(header::CONTENT_LENGTH);
    h.remove(header::ALLOW);
    *resp.body_mut() = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(body)
    };
}

/// Mesmos headers do middleware Python (inclui no-store para /api) e a mesma
/// semântica de erro do Starlette/FastAPI quando o roteador não casa:
/// - 404 de rota/arquivo inexistente → `{"detail":"Not Found"}`;
/// - método não permitido → 405 JSON com `Allow: GET, HEAD` (o mount estático
///   sempre aceita GET/HEAD). O axum/ServeDir respondem corpo vazio, então
///   normalizamos aqui para manter o contrato idêntico ao Python.
async fn security_headers(req: Request, next: Next) -> Response {
    let is_api = req.uri().path().starts_with("/api/");
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let mut resp = next.run(req).await;

    let is_read = method == Method::GET || method == Method::HEAD;
    match resp.status() {
        // GET/HEAD que não casam com uma rota caem no mount estático no
        // Python (404), mesmo quando o caminho existe só para escrita; o axum
        // responderia 405. Replica o fall-through.
        StatusCode::METHOD_NOT_ALLOWED if is_read => {
            json_error(&mut resp, &method, StatusCode::NOT_FOUND, r#"{"detail":"Not Found"}"#);
        }
        StatusCode::METHOD_NOT_ALLOWED => {
            json_error(&mut resp, &method, StatusCode::METHOD_NOT_ALLOWED, r#"{"detail":"Method Not Allowed"}"#);
            resp.headers_mut().insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        }
        StatusCode::NOT_FOUND => {
            // Só reescreve o 404 "vazio" do roteador/estático; handlers de API
            // já devolvem JSON próprio (montagem/arquivo não encontrado etc.).
            let vazio = resp.headers().get(header::CONTENT_TYPE).is_none();
            if vazio {
                json_error(&mut resp, &method, StatusCode::NOT_FOUND, r#"{"detail":"Not Found"}"#);
            }
        }
        _ => {}
    }
    // Quirk do Python: `HEAD /` não é servido (o `@app.get("/")` só aceita GET
    // e o StaticFiles sem html=True devolve 404 para diretório).
    if method == Method::HEAD && path == "/" && resp.status().is_success() {
        json_error(&mut resp, &method, StatusCode::NOT_FOUND, r#"{"detail":"Not Found"}"#);
    }

    let h = resp.headers_mut();
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    h.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
    h.insert("Referrer-Policy", HeaderValue::from_static("same-origin"));
    if let Ok(v) = HeaderValue::from_str(CSP) {
        h.insert("Content-Security-Policy", v);
    }
    // Como o Starlette/FastAPI: `text/*` sem charset recebe `; charset=utf-8`
    // (arquivos estáticos e download/view de texto).
    if let Some(ct) = h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
        if ct.starts_with("text/") && !ct.to_ascii_lowercase().contains("charset=") {
            if let Ok(v) = HeaderValue::from_str(&format!("{ct}; charset=utf-8")) {
                h.insert(header::CONTENT_TYPE, v);
            }
        }
    }
    if is_api {
        h.insert("Cache-Control", HeaderValue::from_static("no-store"));
    }
    resp
}

/// O `MethodRouter` do axum injeta `Allow` DEPOIS do handler (por isso o
/// middleware interno não consegue removê-lo). Esta camada externa fixa o
/// cabeçalho no contrato do Starlette: 405 sempre `GET, HEAD`; 404 sem `Allow`.
async fn normalize_allow(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    match resp.status() {
        StatusCode::METHOD_NOT_ALLOWED => {
            resp.headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        }
        StatusCode::NOT_FOUND => {
            resp.headers_mut().remove(header::ALLOW);
        }
        _ => {}
    }
    resp
}

async fn shutdown_signal(state: routes::SharedState) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
        // Reinício automático pedido pelo atualizador (Fase update).
        _ = state.updater.restart_notified() => {
            eprintln!("atualização aplicada — encerrando para reiniciar");
        },
    }
    // Como o lifespan do Python: grava o balde da hora em curso ao desligar.
    state.energy.flush(true);
    eprintln!("balde de energia gravado; encerrando");
}

#[tokio::main]
async fn main() {
    let host = std::env::var("PANEL_HOST").unwrap_or_else(|_| "0.0.0.0".into());
    let port: u16 = std::env::var("PANEL_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(9443);
    // Como o `run.py`: usa PANEL_TLS_CERT/PANEL_TLS_KEY (com os mesmos padrões)
    // e só ativa HTTPS quando os DOIS arquivos existem; senão, HTTP puro.
    let cert = std::env::var("PANEL_TLS_CERT")
        .unwrap_or_else(|_| "/etc/painel/tls/cert.pem".into());
    let key = std::env::var("PANEL_TLS_KEY")
        .unwrap_or_else(|_| "/etc/painel/tls/key.pem".into());
    let tls = Path::new(&cert).is_file() && Path::new(&key).is_file();
    let data = data_dir();
    let static_path = static_dir();
    if !static_path.join("index.html").exists() {
        eprintln!(
            "aviso: index.html não encontrado em {}; defina PANEL_STATIC_DIR",
            static_path.display()
        );
    }

    let settings = Arc::new(settings::Settings::load(&data));
    let prefs = Arc::new(settings::UserPrefs::load(&data));

    let sys = sysinfo::System::new_all();
    let system_info = metrics::system_info(&sys);

    let latest: Arc<RwLock<Option<Sample>>> = Arc::new(RwLock::new(None));
    let sampler = Arc::new(metrics::Sampler::new(latest.clone()));
    let energy_rec = Arc::new(energy::EnergyRecorder::new(&data, latest.clone()));
    let ipmi = ipmi::IpmiService::new(&data);
    let disks_svc = disks::InventoryService::new();
    let netproc = Arc::new(netproc::NetworkProcessMonitor::new());
    let mounts = Arc::new(mounts::MountManager::new(&data, &mount_root()));
    let transfers = Arc::new(transfers::TransferManager::new(&data, mounts.clone()));
    let media = Arc::new(media::MediaManager::new(&data));
    let updater = Arc::new(update::UpdateManager::new(&data));
    // Data Center Mode nasce desligado; o arquivo é separado de settings.json.
    let infra = Arc::new(infra::Infrastructure::load(&data));

    let state: routes::SharedState = Arc::new(routes::AppState {
        auth: auth::Auth::new(),
        settings: settings.clone(),
        prefs,
        sampler: sampler.clone(),
        system_info,
        energy: energy_rec.clone(),
        ipmi: ipmi.clone(),
        disks: disks_svc.clone(),
        netproc,
        transfers,
        media,
        updater: updater.clone(),
        infra,
        mounts,
        tls,
        procs: sampler.procs.clone(),
    });

    // Tarefas de fundo: amostrador (1 s), contador de energia (5 s), IPMI
    // (2,5 s) e verificação automática de atualizações.
    tokio::spawn(metrics::run_sampler(sys, sampler.clone(), settings.clone()));
    tokio::spawn(energy_rec.clone().run(settings.clone()));
    // Verificação periódica (e, se configurado, instalação) pelo GitHub.
    tokio::spawn(updater.run_automation());
    // Exportações agendadas: a regra só executa quando habilitada e vencida.
    {
        let infra = state.infra.clone();
        let system_info = state.system_info.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                infra.run_due_export_jobs(&system_info).await;
            }
        });
    }
    if std::env::var("PANEL_MOCK_IPMI").is_ok() || (ipmi::which_ipmitool() && ipmi::has_ipmi_device()) {
        ipmi.start_loop();
    }

    let static_svc = ServeDir::new(&static_path);
    let inner = routes::router(state.clone())
        .fallback_service(static_svc)
        .layer(axum::middleware::from_fn(security_headers));
    // O axum finaliza `Allow`/Content-Length no `RouteFuture` de topo, FORA
    // do Router interno; só um Router por fora enxerga a resposta final.
    let app = axum::Router::new()
        .fallback_service(inner)
        .layer(axum::middleware::from_fn(normalize_allow));

    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], port)));

    if tls {
        eprintln!("HTTPS ativo em https://{addr}");
    } else {
        eprintln!("Sem certificado TLS: o painel vai responder em HTTP puro. Use só em rede confiável.");
    }

    let listener = bind_with_retry(addr).await;
    if tls {
        let config = match axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert, &key).await {
            Ok(c) => c,
            Err(exc) => {
                eprintln!("erro ao carregar o certificado TLS ({cert}, {key}): {exc}");
                std::process::exit(1);
            }
        };
        // O uvicorn (Python) fala HTTP/1.1 (h11/httptools), sem HTTP/2. Mantém
        // o mesmo contrato anunciando só http/1.1 no ALPN; o modo automático do
        // hyper (sem `http1_only`) preserva o upgrade de WebSocket.
        {
            let base = config.get_inner();
            let mut sc = (*base).clone();
            sc.alpn_protocols = vec![b"http/1.1".to_vec()];
            config.reload_from_config(std::sync::Arc::new(sc));
        }
        let handle = axum_server::Handle::new();
        let handle2 = handle.clone();
        let state2 = state.clone();
        tokio::spawn(async move {
            shutdown_signal(state2).await;
            // Tempo para conexões em andamento terminarem (o Python usa o
            // graceful shutdown padrão do uvicorn).
            handle2.graceful_shutdown(Some(std::time::Duration::from_secs(5)));
        });
        let server = match axum_server::from_tcp_rustls(listener, config) {
            Ok(s) => s,
            Err(exc) => {
                eprintln!("erro ao iniciar o servidor TLS: {exc}");
                std::process::exit(1);
            }
        };
        // O ALPN acima anuncia só http/1.1; NÃO usar `http1_only()` aqui, pois
        // ele desabilita upgrades (WebSocket). O modo automático do hyper
        // aceita HTTP/1.1 e mantém o upgrade, como o uvicorn.
        if let Err(exc) = server.handle(handle).serve(app.into_make_service()).await {
            eprintln!("erro no servidor: {exc}");
        }
    } else {
        let listener = match tokio::net::TcpListener::from_std(listener) {
            Ok(l) => l,
            Err(exc) => {
                eprintln!("erro ao iniciar o servidor: {exc}");
                return;
            }
        };
        if let Err(exc) = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal(state.clone()))
            .await
        {
            eprintln!("erro no servidor: {exc}");
        }
    }
    // Atualização automática: trocou o binário e pediu reinício? Reexecuta.
    if state.updater.restart_requested() {
        state.updater.perform_restart();
    }
}

/// Bind com retry (usado pelo reinício automático: o processo novo espera o
/// antigo liberar a porta). PANEL_BIND_RETRY = tentativas (padrão 1).
async fn bind_with_retry(addr: SocketAddr) -> std::net::TcpListener {
    let attempts: u32 = std::env::var("PANEL_BIND_RETRY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .max(1);
    for tentativa in 1..=attempts {
        match std::net::TcpListener::bind(addr) {
            Ok(l) => {
                // `axum_server::from_tcp` e `TcpListener::from_std` exigem modo
                // não bloqueante.
                if let Err(exc) = l.set_nonblocking(true) {
                    panic!("falha ao configurar a porta: {exc}");
                }
                return l;
            }
            Err(exc) if tentativa < attempts => {
                eprintln!("porta {addr} ocupada ({exc}); tentando de novo ({tentativa}/{attempts})…");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            Err(exc) => panic!("falha ao vincular a porta: {exc}"),
        }
    }
    unreachable!()
}
