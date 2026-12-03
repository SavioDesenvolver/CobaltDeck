//! Autenticação: sessões em memória, rate-limit por IP e login de desenvolvimento.
//!
//! Paridade com `app/auth.py`: mesmo cookie (`painel_session`), TTL de 12 h,
//! 5 erros → 60 s de bloqueio por IP. O PAM real entra na Fase 2; por ora o
//! login vale `PANEL_DEV_AUTH=usuario:senha` (igual ao Python).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use rand::RngCore;

pub const COOKIE: &str = "painel_session";
pub const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
const MAX_FAILS: u32 = 5;
const LOCKOUT_SECS: u64 = 60;

#[derive(Default)]
struct Inner {
    sessions: HashMap<String, (String, Instant)>,
    throttle: HashMap<IpAddr, (u32, Instant)>,
}

pub struct Auth {
    inner: Mutex<Inner>,
}

impl Auth {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { inner: Mutex::new(Inner::default()) })
    }

    /// Cria uma sessão e devolve o token (sempre purge antes, como no Python).
    pub fn create_session(&self, user: &str) -> String {
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let mut g = self.inner.lock().unwrap();
        purge(&mut g.sessions);
        g.sessions.insert(token.clone(), (user.to_string(), Instant::now() + SESSION_TTL));
        token
    }

    /// Devolve o usuário do token, renovando o TTL (comportamento do Python).
    pub fn get_session(&self, token: Option<&str>) -> Option<String> {
        let token = token?;
        let mut g = self.inner.lock().unwrap();
        let (user, expires) = g.sessions.get_mut(token)?;
        if *expires < Instant::now() {
            g.sessions.remove(token);
            return None;
        }
        *expires = Instant::now() + SESSION_TTL;
        Some(user.clone())
    }

    pub fn delete_session(&self, token: Option<&str>) {
        if let Some(t) = token {
            self.inner.lock().unwrap().sessions.remove(t);
        }
    }

    pub fn locked_for(&self, ip: IpAddr) -> u64 {
        let g = self.inner.lock().unwrap();
        match g.throttle.get(&ip) {
            Some((_, until)) => {
                let remaining = until.duration_since(Instant::now());
                if remaining.as_secs() > 0 || !remaining.is_zero() {
                    remaining.as_secs() + 1
                } else {
                    0
                }
            }
            None => 0,
        }
    }

    pub fn failure(&self, ip: IpAddr) {
        let mut g = self.inner.lock().unwrap();
        let (fails, until) = g.throttle.entry(ip).or_insert((0, Instant::now()));
        *fails += 1;
        if *fails >= MAX_FAILS {
            *until = Instant::now() + Duration::from_secs(LOCKOUT_SECS);
            *fails = 0;
        }
    }

    pub fn success(&self, ip: IpAddr) {
        self.inner.lock().unwrap().throttle.remove(&ip);
    }

    /// Autenticação: "ok" | "bad". Fase 1: apenas credenciais de desenvolvimento.
    pub fn authenticate(&self, username: &str, password: &str) -> &'static str {
        if username.is_empty() || password.is_empty() || username.len() > 64 || password.len() > 1024 {
            return "bad";
        }
        match dev_credentials() {
            Some((dev_user, dev_pass)) => {
                let ok_user = subtle_eq(username.as_bytes(), dev_user.as_bytes());
                let ok_pass = subtle_eq(password.as_bytes(), dev_pass.as_bytes());
                if ok_user && ok_pass {
                    "ok"
                } else {
                    "bad"
                }
            }
            None => {
                // Sem PANEL_DEV_AUTH e sem PAM (Fase 2): recusa com aviso claro.
                tracing_warn_once();
                "bad"
            }
        }
    }
}

fn subtle_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn dev_credentials() -> Option<(String, String)> {
    let raw = std::env::var("PANEL_DEV_AUTH").ok()?;
    let (user, pass) = raw.split_once(':')?;
    Some((user.to_string(), pass.to_string()))
}

fn purge(sessions: &mut HashMap<String, (String, Instant)>) {
    let now = Instant::now();
    sessions.retain(|_, (_, exp)| *exp >= now);
}

use std::sync::Once;
static WARN: Once = Once::new();
fn tracing_warn_once() {
    WARN.call_once(|| {
        eprintln!(
            "aviso: PANEL_DEV_AUTH não definido e PAM chega na Fase 2 da migração Rust; login recusado"
        );
    });
}

/// Extrai o valor do cookie de sessão de um cabeçalho `Cookie`.
pub fn cookie_from(header: Option<&str>, name: &str) -> Option<String> {
    let header = header?;
    for part in header.split(';') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix(&format!("{name}=")) {
            return Some(value.to_string());
        }
    }
    None
}
