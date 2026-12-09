//! CobaltDeck em Rust — Fase 1 da migração.
//!
//! Servidor HTTP (axum/tokio) que replica os contratos JSON do backend Python
//! e serve o mesmo frontend em `static/` sem alterações. Variáveis idênticas:
//! PANEL_HOST, PANEL_PORT, PANEL_DATA_DIR, PANEL_STATIC_DIR, PANEL_DEV_AUTH.
//! TLS e módulos restantes (discos, IPMI, arquivos, terminal) entram nas
//! próximas fases — veja rust/MIGRACAO.md.

mod auth;
mod disks;
mod energy;
mod files;
mod ipmi;
mod media;
mod metrics;
mod mounts;
mod netproc;
mod procs;
mod routes;
mod settings;
mod terminal;
mod transfers;
mod update;
mod ws;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use axum::extract::Request;
use axum::http::HeaderValue;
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
    std::env::var("PANEL_STATIC_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../static"))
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

/// Mesmos headers do middleware Python (inclui no-store para /api).
async fn security_headers(req: Request, next: Next) -> Response {
    let is_api = req.uri().path().starts_with("/api/");
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    h.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
    h.insert("Referrer-Policy", HeaderValue::from_static("same-origin"));
    if let Ok(v) = HeaderValue::from_str(CSP) {
        h.insert("Content-Security-Policy", v);
    }
    if is_api {
        h.insert("Cache-Control", HeaderValue::from_static("no-store"));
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
        updater,
        mounts,
        procs: sampler.procs.clone(),
    });

    // Tarefas de fundo: amostrador (1 s), contador de energia (5 s) e IPMI (2,5 s).
    tokio::spawn(metrics::run_sampler(sys, sampler.clone(), settings.clone()));
    tokio::spawn(energy_rec.clone().run(settings.clone()));
    if std::env::var("PANEL_MOCK_IPMI").is_ok() || (ipmi::which_ipmitool() && ipmi::has_ipmi_device()) {
        ipmi.start_loop();
    }

    let static_svc = ServeDir::new(&static_path);
    let app = routes::router(state.clone())
        .fallback_service(static_svc)
        .layer(axum::middleware::from_fn(security_headers));

    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], port)));
    eprintln!("CobaltDeck (Rust, Fase 1) em http://{addr}");
    if std::env::var("PANEL_TLS_CERT").is_ok() || std::env::var("PANEL_TLS_KEY").is_ok() {
        eprintln!("aviso: TLS ainda não implementado na Fase 1 da migração — respondendo em HTTP puro");
    }

    let listener = bind_with_retry(addr).await;
    if let Err(exc) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(state.clone()))
        .await
    {
        eprintln!("erro no servidor: {exc}");
    }
    // Atualização automática: trocou o binário e pediu reinício? Reexecuta.
    if state.updater.restart_requested() {
        state.updater.perform_restart();
    }
}

/// Bind com retry (usado pelo reinício automático: o processo novo espera o
/// antigo liberar a porta). PANEL_BIND_RETRY = tentativas (padrão 1).
async fn bind_with_retry(addr: SocketAddr) -> tokio::net::TcpListener {
    let attempts: u32 = std::env::var("PANEL_BIND_RETRY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .max(1);
    for tentativa in 1..=attempts {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => return l,
            Err(exc) if tentativa < attempts => {
                eprintln!("porta {addr} ocupada ({exc}); tentando de novo ({tentativa}/{attempts})…");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            Err(exc) => panic!("falha ao vincular a porta: {exc}"),
        }
    }
    unreachable!()
}
