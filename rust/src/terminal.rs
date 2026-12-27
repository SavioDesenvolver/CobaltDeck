//! Terminal PTY por WebSocket — port de `app/terminal.py`.
//!
//! Cada sessão abre um PTY (`posix_openpt` + `fork`/`execve`) do shell do
//! usuário autenticado, com UID/GID e grupos suplementares corretos (o painel
//! roda como root e faz `setgroups`/`setgid`/`setuid` no filho, como o
//! `os.initgroups`/`os.setgid`/`os.setuid` do Python).
//!
//! Protocolo idêntico (JSON):
//! ```text
//! cliente -> servidor: {"t":"d","data":"texto"}
//!                      {"t":"resize","cols":N,"rows":M}
//!                      {"t":"ping"}            (ignorado, como no Python)
//! servidor -> cliente: {"t":"d","data":"texto"}
//!                      {"t":"exit","code":N}
//!                      {"t":"err","msg":"..."}
//! ```
//!
//! O mestre do PTY é lido por uma thread bloqueante (poll de 250 ms, igual ao
//! `select(timeout=0.25)` do Python) que envia os bytes por canal; o laço
//! assíncrono faz o select entre mensagens do cliente e saída do PTY.

use std::ffi::{CStr, CString};
use std::io;
use std::os::raw::{c_char, c_int, c_void};
use std::os::unix::io::RawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::ws::{Message, WebSocket};
use serde_json::json;

/// Eventos enviados da thread de leitura para o laço assíncrono.
enum PtyEvent {
    Data(Vec<u8>),
    Exit(i32),
}

/// Dados do usuário necessários para montar a sessão (equivale ao `pwd` do
/// Python + `_pick_shell`).
struct UserInfo {
    uid: libc::uid_t,
    gid: libc::gid_t,
    shell: String,
    home: String,
    groups: Vec<libc::gid_t>,
}

impl UserInfo {
    /// `pwd.getpwnam(user)` + `_pick_shell` + `os.initgroups`.
    fn lookup(user: &str) -> Option<Self> {
        let c_user = CString::new(user).ok()?;
        let (uid, gid, pw_shell, pw_dir) = unsafe { getpwnam(&c_user)? };
        let shell = pick_shell(&pw_shell);
        // `pw.pw_dir if Path(pw.pw_dir).is_dir() else "/"`.
        let home = if Path::new(&pw_dir).is_dir() { pw_dir } else { "/".to_string() };
        let groups = unsafe { supplementary_groups(&c_user, gid) };
        Some(Self { uid, gid, shell, home, groups })
    }
}

/// `getpwnam_r` com buffer; devolve (uid, gid, shell, home).
unsafe fn getpwnam(name: &CStr) -> Option<(libc::uid_t, libc::gid_t, String, String)> {
    let mut pwd: libc::passwd = std::mem::zeroed();
    let mut buf = vec![0i8; 16384];
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let rc = libc::getpwnam_r(name.as_ptr(), &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result);
    if rc != 0 || result.is_null() {
        return None;
    }
    let shell = if pwd.pw_shell.is_null() {
        String::new()
    } else {
        CStr::from_ptr(pwd.pw_shell).to_string_lossy().into_owned()
    };
    let home = if pwd.pw_dir.is_null() {
        String::new()
    } else {
        CStr::from_ptr(pwd.pw_dir).to_string_lossy().into_owned()
    };
    Some((pwd.pw_uid, pwd.pw_gid, shell, home))
}

/// `_pick_shell`: usa o shell do passwd se for arquivo executável; senão
/// /bin/bash, /bin/sh; por último /bin/sh (mesmo que não exista, como no Python).
fn pick_shell(pw_shell: &str) -> String {
    for candidate in [pw_shell, "/bin/bash", "/bin/sh"] {
        if candidate.is_empty() {
            continue;
        }
        let caminho = Path::new(candidate);
        if caminho.is_file() && is_executable(candidate) {
            return candidate.to_string();
        }
    }
    "/bin/sh".to_string()
}

fn is_executable(path: &str) -> bool {
    match CString::new(path) {
        Ok(c) => unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 },
        Err(_) => false,
    }
}

/// Lista de grupos do usuário (inclui o primário), como `os.initgroups`.
unsafe fn supplementary_groups(name: &CStr, primary: libc::gid_t) -> Vec<libc::gid_t> {
    let mut n: c_int = 16;
    let mut groups = vec![0 as libc::gid_t; n as usize];
    if libc::getgrouplist(name.as_ptr(), primary, groups.as_mut_ptr(), &mut n) < 0 {
        groups.resize(n.max(1) as usize, 0);
        let mut n2 = groups.len() as c_int;
        if libc::getgrouplist(name.as_ptr(), primary, groups.as_mut_ptr(), &mut n2) < 0 {
            return vec![primary];
        }
        groups.truncate(n2.max(0) as usize);
    } else {
        groups.truncate(n.max(0) as usize);
    }
    groups
}

/// PTY criado e filho em execução. O `master` é um RawFd (Copy): o laço
/// assíncrono usa para escrever/redimensionar; a thread de leitura é dona do
/// fechamento/limpeza.
struct Pty {
    master: RawFd,
    pid: libc::pid_t,
}

/// Resultado de uma leitura com timeout.
enum Leitura {
    Dados(Vec<u8>),
    SemDados,
    Fim,
}

impl Pty {
    /// Abre o PTY e dá fork+exec no shell. Cuidado: entre `fork` e `execve`
    /// só chamamos funções async-signal-safe com ponteiros pré-calculados
    /// (nenhuma alocação/mutex no filho).
    fn spawn(info: &UserInfo, user: &str) -> io::Result<Self> {
        // --- prepara tudo antes do fork (o filho só usa ponteiros) ---
        let shell_c = CString::new(info.shell.clone())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "shell inválido"))?;
        let home_c = CString::new(info.home.clone())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "home inválido"))?;
        let base = Path::new(&info.shell)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "sh".to_string());
        let argv0 = CString::new(format!("-{base}"))
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "argv0 inválido"))?;
        let argv: [*const c_char; 2] = [argv0.as_ptr(), std::ptr::null()];
        let envp = build_env(info, user);
        let mut envp_ptrs: Vec<*const c_char> = envp.iter().map(|c| c.as_ptr()).collect();
        envp_ptrs.push(std::ptr::null());
        let (ngroups, groups_ptr) = (info.groups.len() as c_int, info.groups.as_ptr());

        // --- abre o mestre do PTY ---
        let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        if master < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::grantpt(master) } != 0 || unsafe { libc::unlockpt(master) } != 0 {
            let e = io::Error::last_os_error();
            unsafe { libc::close(master) };
            return Err(e);
        }
        let mut nome_escravo = [0 as c_char; 256];
        if unsafe { libc::ptsname_r(master, nome_escravo.as_mut_ptr(), nome_escravo.len()) } != 0 {
            let e = io::Error::last_os_error();
            unsafe { libc::close(master) };
            return Err(e);
        }
        let escravo_path = unsafe { CStr::from_ptr(nome_escravo.as_ptr()) }.to_owned();

        // --- fork ---
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            let e = io::Error::last_os_error();
            unsafe { libc::close(master) };
            return Err(e);
        }
        if pid == 0 {
            // Filho: apenas syscalls async-signal-safe até o execve.
            unsafe {
                let mut ok = libc::setsid() >= 0;
                let slave = libc::open(escravo_path.as_ptr(), libc::O_RDWR);
                if slave < 0 {
                    libc::_exit(1);
                }
                ok = ok && libc::ioctl(slave, libc::TIOCSCTTY, 0) >= 0;
                ok = ok
                    && libc::dup2(slave, 0) >= 0
                    && libc::dup2(slave, 1) >= 0
                    && libc::dup2(slave, 2) >= 0;
                libc::close(master);
                if slave > 2 {
                    libc::close(slave);
                }
                if !ok {
                    libc::_exit(1);
                }
                // initgroups + setgid + setuid (qualquer falha encerra).
                if libc::setgroups(ngroups as usize, groups_ptr) != 0
                    || libc::setgid(info.gid) != 0
                    || libc::setuid(info.uid) != 0
                    || libc::chdir(home_c.as_ptr()) != 0
                {
                    libc::_exit(1);
                }
                libc::execve(shell_c.as_ptr(), argv.as_ptr(), envp_ptrs.as_ptr());
                libc::_exit(1);
            }
        }

        // --- pai: configura o mestre como não bloqueante ---
        unsafe {
            let flags = libc::fcntl(master, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
        Ok(Self { master, pid })
    }

    /// `_read_pty_chunk`: poll de 250 ms; `SemDados` no timeout, `Fim` em
    /// EOF/erro (EIO quando o filho fecha o escravo, como no Python).
    fn ler_com_timeout(&self) -> Leitura {
        let mut pfd = libc::pollfd {
            fd: self.master,
            events: libc::POLLIN,
            revents: 0,
        };
        let r = unsafe { libc::poll(&mut pfd, 1, 250) };
        if r < 0 {
            return if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                Leitura::SemDados
            } else {
                Leitura::Fim
            };
        }
        if r == 0 {
            return Leitura::SemDados;
        }
        let mut buf = [0u8; 8192];
        let n = unsafe { libc::read(self.master, buf.as_mut_ptr() as *mut c_void, buf.len()) };
        if n > 0 {
            Leitura::Dados(buf[..n as usize].to_vec())
        } else if n == 0 {
            Leitura::Fim
        } else {
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                // EWOULDBLOCK == EAGAIN no Linux.
                Some(libc::EAGAIN) | Some(libc::EINTR) => Leitura::SemDados,
                _ => Leitura::Fim,
            }
        }
    }

    /// `_cleanup_child`: SIGHUP no grupo, fecha o mestre e reapeia o filho
    /// (com SIGKILL de fallback para não deixar zumbis).
    fn cleanup(self) -> i32 {
        unsafe {
            libc::killpg(self.pid, libc::SIGHUP);
        }
        let code = reap(self.pid);
        unsafe {
            libc::close(self.master);
        }
        code
    }
}

/// Reapeia o filho devolvendo `waitstatus_to_exitcode` (código ou -sinal).
fn reap(pid: libc::pid_t) -> i32 {
    let mut status: c_int = 0;
    // Espera até 2 s; se o shell ignorar SIGHUP, força SIGKILL.
    for _ in 0..200 {
        let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if r == pid {
            return exit_code(status);
        }
        if r < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return 0;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    unsafe {
        libc::killpg(pid, libc::SIGKILL);
        if libc::waitpid(pid, &mut status, 0) != pid {
            return 0;
        }
    }
    exit_code(status)
}

fn exit_code(status: c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        -libc::WTERMSIG(status)
    } else {
        0
    }
}

/// Ambiente de login. Mantém o locale e evita repassar credenciais do serviço.
fn build_env(info: &UserInfo, user: &str) -> Vec<CString> {
    use std::collections::BTreeMap;
    let mut env: BTreeMap<String, String> = std::env::vars_os()
        .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
        .filter(|(k, _)| matches!(k.as_str(), "LANG" | "LANGUAGE" | "TZ") || k.starts_with("LC_"))
        .collect();
    let lang = env.get("LANG").cloned().unwrap_or_else(|| "pt_BR.UTF-8".to_string());
    let overrides = [
        ("HOME", info.home.clone()),
        ("USER", user.to_string()),
        ("LOGNAME", user.to_string()),
        ("SHELL", info.shell.clone()),
        ("TERM", "xterm-256color".to_string()),
        ("COLORTERM", "truecolor".to_string()),
        ("LANG", lang),
        (
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
        ),
    ];
    for (k, v) in overrides {
        env.insert(k.to_string(), v);
    }
    env.into_iter()
        .filter_map(|(k, v)| CString::new(format!("{k}={v}")).ok())
        .collect()
}

/// Envia um JSON; devolve `false` se o socket caiu.
async fn enviar(socket: &mut WebSocket, valor: serde_json::Value) -> bool {
    socket.send(Message::text(valor.to_string())).await.is_ok()
}

/// Atende uma sessão de terminal já autenticada (usuário vem da sessão).
pub async fn handle(mut socket: WebSocket, user: String) {
    let Some(info) = UserInfo::lookup(&user) else {
        // `pwd.getpwnam` KeyError do Python: f"Usuário {user!r} não encontrado."
        // (o `!r` de uma str usa aspas simples).
        let _ = enviar(
            &mut socket,
            json!({ "t": "err", "msg": format!("Usuário '{user}' não encontrado.") }),
        )
        .await;
        return;
    };

    let pty = match Pty::spawn(&info, &user) {
        Ok(p) => p,
        Err(exc) => {
            // Equivale ao ImportError do Python (sistema sem PTY).
            eprintln!("terminal: falha ao abrir PTY: {exc}");
            let _ = enviar(
                &mut socket,
                json!({ "t": "err", "msg": "Terminal não disponível neste sistema operacional." }),
            )
            .await;
            return;
        }
    };
    let master = pty.master;

    let cancelado = Arc::new(AtomicBool::new(false));
    let flag = cancelado.clone();
    // Cadeado que ordena escrita/redimensionamento × fechamento do mestre.
    // Sem ele, uma mensagem do cliente processada logo após o EOF poderia
    // escrever num fd já fechado e reutilizado por outra thread.
    let encerrado = Arc::new(Mutex::new(false));
    let encerrado_thread = encerrado.clone();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PtyEvent>();

    // Thread de leitura bloqueante (dona do fechamento/limpeza do PTY).
    std::thread::spawn(move || {
        loop {
            if flag.load(Ordering::Relaxed) {
                break;
            }
            match pty.ler_com_timeout() {
                Leitura::Dados(bytes) => {
                    if tx.send(PtyEvent::Data(bytes)).is_err() {
                        break;
                    }
                }
                Leitura::SemDados => continue,
                Leitura::Fim => break,
            }
        }
        let code = {
            // Marca o fim e fecha o fd com o cadeado tomado: qualquer escrita
            // concorrente vê o flag ou termina antes do close.
            let mut fim = encerrado_thread.lock().unwrap_or_else(|e| e.into_inner());
            *fim = true;
            pty.cleanup()
        };
        let _ = tx.send(PtyEvent::Exit(code));
    });

    loop {
        tokio::select! {
            cliente = socket.recv() => {
                match cliente {
                    Some(Ok(Message::Text(texto))) => {
                        tratar_mensagem(&mut socket, master, &encerrado, texto.as_str()).await;
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                        // Cliente desconectou: a thread encerra o filho pelo flag.
                        cancelado.store(true, Ordering::Relaxed);
                        return;
                    }
                    Some(Ok(_)) => {} // binário/ping/pong ignorados
                }
            }
            evento = rx.recv() => {
                match evento {
                    Some(PtyEvent::Data(bytes)) => {
                        let texto = String::from_utf8_lossy(&bytes).into_owned();
                        if !enviar(&mut socket, json!({ "t": "d", "data": texto })).await {
                            cancelado.store(true, Ordering::Relaxed);
                            return;
                        }
                    }
                    Some(PtyEvent::Exit(code)) => {
                        let _ = enviar(&mut socket, json!({ "t": "exit", "code": code })).await;
                        return;
                    }
                    None => {
                        cancelado.store(true, Ordering::Relaxed);
                        return;
                    }
                }
            }
        }
    }
}

/// Trata uma mensagem JSON do cliente (`d`, `resize`; `ping` é ignorado).
async fn tratar_mensagem(
    socket: &mut WebSocket,
    master: RawFd,
    encerrado: &Arc<Mutex<bool>>,
    texto: &str,
) {
    let Ok(msg) = serde_json::from_str::<serde_json::Value>(texto) else {
        return;
    };
    match msg["t"].as_str() {
        Some("d") => {
            if let Some(data) = msg["data"].as_str() {
                if !data.is_empty() {
                    let bytes = data.as_bytes().to_vec();
                    let guarda = encerrado.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        escrever_seguro(&guarda, master, &bytes)
                    })
                    .await;
                }
            }
        }
        Some("resize") => {
            let cols = msg["cols"].as_i64().unwrap_or(80);
            let rows = msg["rows"].as_i64().unwrap_or(24);
            let _ = socket; // sem resposta, como no Python
            redimensionar_seguro(encerrado, master, cols, rows);
        }
        _ => {}
    }
}

/// Escreve no mestre somente se o PTY ainda não foi encerrado (o cadeado
/// também impede que o fd seja fechado no meio da escrita).
fn escrever_seguro(encerrado: &Mutex<bool>, master: RawFd, data: &[u8]) {
    let fim = encerrado.lock().unwrap_or_else(|e| e.into_inner());
    if *fim {
        return;
    }
    escrever_fd(master, data);
}

/// Versão livre de `Pty::escrever` para uso em `spawn_blocking`.
fn escrever_fd(master: RawFd, data: &[u8]) {
    let mut off = 0;
    while off < data.len() {
        let n = unsafe {
            libc::write(master, data[off..].as_ptr() as *const c_void, data.len() - off)
        };
        if n > 0 {
            off += n as usize;
        } else {
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                // EWOULDBLOCK == EAGAIN no Linux.
                Some(libc::EAGAIN) => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Some(libc::EINTR) => continue,
                _ => break,
            }
        }
    }
}

fn redimensionar_fd(master: RawFd, cols: i64, rows: i64) {
    let cols = cols.clamp(10, 500) as u16;
    let rows = rows.clamp(4, 200) as u16;
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(master, libc::TIOCSWINSZ, &ws);
    }
}

/// Redimensiona somente se o PTY ainda não foi encerrado.
fn redimensionar_seguro(encerrado: &Mutex<bool>, master: RawFd, cols: i64, rows: i64) {
    let fim = encerrado.lock().unwrap_or_else(|e| e.into_inner());
    if *fim {
        return;
    }
    redimensionar_fd(master, cols, rows);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn pick_shell_prefere_passwd_e_cai_para_bin_sh() {
        // Caminho inexistente é ignorado: cai para /bin/bash (se houver) ou
        // /bin/sh, exatamente como a ordem do `_pick_shell` do Python.
        let esperado = if Path::new("/bin/bash").is_file() && is_executable("/bin/bash") {
            "/bin/bash"
        } else {
            "/bin/sh"
        };
        assert_eq!(pick_shell("/nao/existe/sh"), esperado);
        // Shell válido do passwd é usado.
        if Path::new("/bin/bash").is_file() {
            assert_eq!(pick_shell("/bin/bash"), "/bin/bash");
        }
    }

    #[test]
    fn env_tem_os_overrides_do_python() {
        let info = UserInfo {
            uid: 0,
            gid: 0,
            shell: "/bin/sh".into(),
            home: "/root".into(),
            groups: vec![0],
        };
        let env: Vec<String> = build_env(&info, "root")
            .into_iter()
            .map(|c| c.to_string_lossy().into_owned())
            .collect();
        for esperado in [
            "HOME=/root",
            "USER=root",
            "LOGNAME=root",
            "SHELL=/bin/sh",
            "TERM=xterm-256color",
            "COLORTERM=truecolor",
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        ] {
            assert!(env.iter().any(|e| e == esperado), "faltou {esperado} em {env:?}");
        }
    }

    #[test]
    fn resize_clampa_igual_ao_python() {
        // Não dá para ler o winsize sem um PTY real; validamos a fórmula.
        let f = |c: i64| c.clamp(10, 500);
        assert_eq!(f(1), 10);
        assert_eq!(f(80), 80);
        assert_eq!(f(9999), 500);
        let g = |r: i64| r.clamp(4, 200);
        assert_eq!(g(1), 4);
        assert_eq!(g(24), 24);
        assert_eq!(g(9999), 200);
    }

    #[test]
    fn escrita_apos_encerrado_e_ignorada() {
        // Com o flag ligado, nem chega a tocar no fd (poderia estar fechado).
        let encerrado = Mutex::new(true);
        escrever_seguro(&encerrado, -1, b"x");
        redimensionar_seguro(&encerrado, -1, 80, 24);

        // Com o flag desligado, escreve no fd normalmente.
        let c = CString::new("/dev/null").unwrap();
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_WRONLY) };
        assert!(fd >= 0);
        let aberto = Mutex::new(false);
        escrever_seguro(&aberto, fd, b"teste\n");
        unsafe {
            libc::close(fd);
        }
    }

    #[test]
    fn lookup_do_usuario_atual() {
        // root sempre existe em Linux; o teste não exige shell interativo.
        if let Some(info) = UserInfo::lookup("root") {
            assert_eq!(info.uid, 0);
            assert!(!info.shell.is_empty());
            assert!(!info.groups.is_empty());
        }
    }

    /// E2E real do PTY: sobe um /bin/sh, escreve comandos e confere a saída e
    /// o código de saída. Requer root (setgroups/setuid); fora de root, pula.
    #[test]
    fn pty_executa_shell_e_devolve_saida() {
        unsafe {
            if libc::geteuid() != 0 {
                return;
            }
        }
        let info = UserInfo {
            uid: 0,
            gid: 0,
            shell: "/bin/sh".into(),
            home: "/".into(),
            groups: vec![0],
        };
        let pty = Pty::spawn(&info, "root").expect("spawn do PTY");
        redimensionar_fd(pty.master, 120, 40);
        escrever_fd(pty.master, b"echo MARCADOR_PTY_123\n");
        escrever_fd(pty.master, b"exit 7\n");

        let mut saida = String::new();
        let limite = Instant::now() + Duration::from_secs(5);
        // Lê até ver a marca; a limpeza final devolve o código.
        loop {
            if Instant::now() > limite {
                break;
            }
            match pty.ler_com_timeout() {
                Leitura::Dados(b) => {
                    saida.push_str(&String::from_utf8_lossy(&b));
                    if saida.contains("MARCADOR_PTY_123") {
                        break;
                    }
                }
                Leitura::SemDados => continue,
                Leitura::Fim => break,
            }
        }
        assert!(saida.contains("MARCADOR_PTY_123"), "saída inesperada: {saida:?}");
        // O shell pode ter saído com 7; aceitamos 7 ou 0 (SIGHUP/limpeza).
        let code = pty.cleanup();
        assert!(code == 7 || code == 0 || code < 0, "código inesperado: {code}");
    }
}
