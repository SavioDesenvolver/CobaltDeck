//! Autenticação: sessões em memória, rate-limit por IP e login de desenvolvimento.
//!
//! Paridade com `app/auth.py`: mesmo cookie (`painel_session`), TTL de 12 h,
//! 5 erros → 60 s de bloqueio por IP. O PAM real entra na Fase 2; por ora o
//! login vale `PANEL_DEV_AUTH=usuario:senha` (igual ao Python).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock};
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

    /// Autenticação: "ok" | "bad". PANEL_DEV_AUTH vence (paridade com o Python);
    /// sem dev auth, usa o PAM real do sistema (usuários do Debian).
    pub fn authenticate(&self, username: &str, password: &str) -> &'static str {
        if username.is_empty() || password.is_empty() || username.len() > 64 || password.len() > 1024 {
            return "bad";
        }
        if let Some((dev_user, dev_pass)) = dev_credentials() {
            let ok_user = subtle_eq(username.as_bytes(), dev_user.as_bytes());
            let ok_pass = subtle_eq(password.as_bytes(), dev_pass.as_bytes());
            return if ok_user && ok_pass { "ok" } else { "bad" };
        }
        let service = std::env::var("PANEL_PAM_SERVICE").unwrap_or_else(|_| "login".into());
        match pam_authenticate(&service, username, password) {
            PamResult::Ok => {
                if in_allowed_group(username) {
                    "ok"
                } else {
                    eprintln!(
                        "aviso: login recusado para {username:?}: senha correta, mas o usuário não está nos grupos permitidos"
                    );
                    "forbidden"
                }
            }
            PamResult::Denied => "bad",
            PamResult::Unavailable => {
                // Equivalente ao Python sem python-pam instalado.
                WARN.call_once(|| {
                    eprintln!("aviso: PAM indisponível (libpam não carregada) — login recusado");
                });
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

// --------------------------------------------------------------------------
// PAM real via dlopen (paridade com python-pam, sem headers nem crate)
// --------------------------------------------------------------------------
pub enum PamResult {
    Ok,
    Denied,
    Unavailable, // libpam ausente
}

const PAM_SUCCESS: i32 = 0;
const PAM_PROMPT_ECHO_OFF: i32 = 1;
/// Grupos autorizados (PANEL_ALLOWED_GROUPS); root sempre pode — como no Python.
fn in_allowed_group(username: &str) -> bool {
    let allowed: Vec<String> = std::env::var("PANEL_ALLOWED_GROUPS")
        .unwrap_or_else(|_| "sudo,root,wheel".into())
        .split(',')
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty())
        .collect();
    if allowed.is_empty() {
        return true;
    }
    unsafe {
        let c_user = match std::ffi::CString::new(username) {
            Ok(c) => c,
            Err(_) => return false,
        };
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0i8; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        if libc::getpwnam_r(c_user.as_ptr(), &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result) != 0
            || result.is_null()
        {
            return false;
        }
        if pwd.pw_uid == 0 {
            return true;
        }
        let mut groups: Vec<libc::gid_t> = vec![0; 64];
        let mut n = groups.len() as libc::c_int;
        if libc::getgrouplist(c_user.as_ptr(), pwd.pw_gid, groups.as_mut_ptr(), &mut n) < 0 {
            groups.resize(n.max(0) as usize, 0);
            let mut n2 = groups.len() as libc::c_int;
            if libc::getgrouplist(c_user.as_ptr(), pwd.pw_gid, groups.as_mut_ptr(), &mut n2) < 0 {
                return false;
            }
            groups.truncate(n2.max(0) as usize);
        } else {
            groups.truncate(n.max(0) as usize);
        }
        groups.iter().any(|gid| {
            let g = unsafe { libc::getgrgid(*gid) };
            !g.is_null()
                && allowed.contains(&unsafe { std::ffi::CStr::from_ptr((*g).gr_name) }.to_string_lossy().to_string())
        })
    }
}

type PamConvFn =
    unsafe extern "C" fn(i32, *mut *const PamMessage, *mut *mut PamResponse, *mut std::ffi::c_void) -> i32;

#[repr(C)]
struct PamMessage {
    msg_style: i32,
    msg: *const std::ffi::c_char,
}
#[repr(C)]
struct PamResponse {
    resp: *mut std::ffi::c_char,
    resp_retcode: i32,
}
#[repr(C)]
struct PamConv {
    conv: PamConvFn,
    appdata_ptr: *mut std::ffi::c_void,
}

struct PamCtx {
    password: std::ffi::CString,
}

unsafe extern "C" fn conv_cb(
    num_msg: i32,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata: *mut std::ffi::c_void,
) -> i32 {
    if appdata.is_null() || num_msg <= 0 {
        return 19; // PAM_CONV_ERR
    }
    let ctx = &*(appdata as *const PamCtx);
    let block = libc::calloc(num_msg as usize, std::mem::size_of::<PamResponse>()) as *mut PamResponse;
    if block.is_null() {
        return 19;
    }
    for i in 0..num_msg as usize {
        let m = *msg.add(i);
        if (*m).msg_style == PAM_PROMPT_ECHO_OFF {
            let copy = libc::malloc(ctx.password.as_bytes_with_nul().len());
            if !copy.is_null() {
                std::ptr::copy_nonoverlapping(ctx.password.as_ptr() as *const u8, copy as *mut u8, ctx.password.as_bytes_with_nul().len());
                (*block.add(i)).resp = copy as *mut std::ffi::c_char;
            }
        }
    }
    *resp = block;
    PAM_SUCCESS
}

/// Autentica via PAM carregando `libpam.so.0` em runtime (dlopen).
fn pam_authenticate(service: &str, user: &str, password: &str) -> PamResult {
    static FN_CACHE: OnceLock<Option<PamFns>> = OnceLock::new();
    struct PamFns {
        start: unsafe extern "C" fn(*const std::ffi::c_char, *const std::ffi::c_char, *const PamConv, *mut *mut std::ffi::c_void) -> i32,
        authenticate: unsafe extern "C" fn(*mut std::ffi::c_void, i32) -> i32,
        end: unsafe extern "C" fn(*mut std::ffi::c_void, i32) -> i32,
    }

    let fns = FN_CACHE.get_or_init(|| unsafe {
        let handle = libc::dlopen(b"libpam.so.0\0".as_ptr() as *const std::ffi::c_char, libc::RTLD_NOW);
        if handle.is_null() {
            return None;
        }
        let sym = |name: &[u8]| -> *mut std::ffi::c_void {
            libc::dlsym(handle, name.as_ptr() as *const std::ffi::c_char)
        };
        let start = sym(b"pam_start\0");
        let authenticate = sym(b"pam_authenticate\0");
        let end = sym(b"pam_end\0");
        if start.is_null() || authenticate.is_null() || end.is_null() {
            return None;
        }
        Some(PamFns {
            start: std::mem::transmute(start),
            authenticate: std::mem::transmute(authenticate),
            end: std::mem::transmute(end),
        })
    });

    let Some(fns) = fns else { return PamResult::Unavailable };

    let Ok(c_service) = std::ffi::CString::new(service) else { return PamResult::Denied };
    let Ok(c_user) = std::ffi::CString::new(user) else { return PamResult::Denied };
    let Ok(c_pass) = std::ffi::CString::new(password) else { return PamResult::Denied };
    let ctx = PamCtx { password: c_pass };
    let conv = PamConv { conv: conv_cb, appdata_ptr: &ctx as *const PamCtx as *mut std::ffi::c_void };
    unsafe {
        let mut handle: *mut std::ffi::c_void = std::ptr::null_mut();
        if (fns.start)(c_service.as_ptr(), c_user.as_ptr(), &conv, &mut handle) != PAM_SUCCESS {
            return PamResult::Denied;
        }
        let rc = (fns.authenticate)(handle, 0);
        (fns.end)(handle, rc);
        if rc == PAM_SUCCESS {
            PamResult::Ok
        } else {
            PamResult::Denied
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_lifecycle_and_expiry() {
        let auth = Auth::new();
        let token = auth.create_session("savio");
        assert_eq!(auth.get_session(Some(&token)), Some("savio".to_string()));
        auth.delete_session(Some(&token));
        assert_eq!(auth.get_session(Some(&token)), None);
        // token inválido / ausente
        assert_eq!(auth.get_session(Some("lixo")), None);
        assert_eq!(auth.get_session(None), None);
    }

    #[test]
    fn dev_auth_credentials_and_lengths() {
        std::env::set_var("PANEL_DEV_AUTH", "dev:segredo");
        let auth = Auth::new();
        assert_eq!(auth.authenticate("dev", "segredo"), "ok");
        assert_eq!(auth.authenticate("dev", "errada"), "bad");
        assert_eq!(auth.authenticate("", "segredo"), "bad");
        assert_eq!(auth.authenticate("dev", ""), "bad");
        let long = "x".repeat(1025);
        assert_eq!(auth.authenticate("dev", &long), "bad");
        std::env::remove_var("PANEL_DEV_AUTH");
    }

    #[test]
    fn throttle_locks_after_five_failures() {
        let auth = Auth::new();
        let ip: std::net::IpAddr = "10.0.0.9".parse().unwrap();
        for _ in 0..4 {
            auth.failure(ip);
            assert_eq!(auth.locked_for(ip), 0);
        }
        auth.failure(ip); // quinto erro → bloqueio
        assert!(auth.locked_for(ip) > 0);
        auth.success(ip); // acerto limpa o estado
        assert_eq!(auth.locked_for(ip), 0);
    }

    #[test]
    fn cookie_parsing_like_python() {
        let header = "painel_session=abc123; other=x";
        assert_eq!(cookie_from(Some(header), "painel_session"), Some("abc123".into()));
        assert_eq!(cookie_from(Some(header), "outro"), None);
        assert_eq!(cookie_from(None, "painel_session"), None);
    }

    #[test]
    fn subtle_eq_matches_constant_time_compare() {
        assert!(subtle_eq(b"abc", b"abc"));
        assert!(!subtle_eq(b"abc", b"abd"));
        assert!(!subtle_eq(b"abc", b"abcd"));
    }
}
