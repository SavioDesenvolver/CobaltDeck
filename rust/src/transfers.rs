//! Transferências em segundo plano no servidor — port de `app/transfers.py`
//! (parte local: local↔local — cobre também caminhos SMB montados; as
//! ramificações FTP entram com o MountManager na fase 3b).
//!
//! Mesmas mensagens de erro, mesmo formato de job (inclusive o `current_file`
//! retido pelo "move instantâneo", como no Python) e a mesma persistência em
//! `DATA_DIR/transfers.json` (jobs interrompidos viram erro ao reiniciar).

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::files;

const CHUNK: usize = 256 * 1024; // 256 KiB, como o Python
const MAX_PERSISTIDOS: usize = 100; // página salva/lida do transfers.json
const LISTA_MAX: usize = 50; // list_jobs devolve no máximo 50
const WORKERS: usize = 2; // ThreadPoolExecutor(max_workers=2)

#[derive(Debug)]
enum XferError {
    Cancelled,
    Msg(String),
}

fn agora() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// `round()` do Python para inteiro (half-to-even via formatação decimal).
fn round_int(v: f64) -> u64 {
    format!("{:.0}", v).parse::<u64>().unwrap_or(0)
}

/// `Path(p).name` (ou basename da URI remota), com o fallback "raiz".
fn basename(p: &str) -> String {
    if let Some(resto) = p.strip_prefix("ftp://") {
        let remota = resto.split_once('/').map(|(_, r)| r).unwrap_or("");
        let nome = remota.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        if nome.is_empty() { "raiz".into() } else { nome.into() }
    } else {
        Path::new(p)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "raiz".into())
    }
}

/// `Path.resolve()` tolerante: canoniza se existir, senão normaliza lexically.
fn resolve_lax(p: &str) -> String {
    if let Ok(c) = fs::canonicalize(p) {
        return c.display().to_string();
    }
    let mut out = PathBuf::from("/");
    for comp in Path::new(p).components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    out.display().to_string()
}

/// `_join`: junta base + nome (FTP: URI remota; local: caminho).
fn junta(base: &str, nome: &str) -> String {
    if let Some(resto) = base.strip_prefix("ftp://") {
        let (id, remota) = match resto.split_once('/') {
            Some((a, b)) => (a, format!("/{b}")),
            None => (resto, "/".to_string()),
        };
        let unida = format!("{}/{nome}", remota.trim_end_matches('/'));
        format!("ftp://{id}{}", if unida.starts_with('/') { unida } else { format!("/{unida}") })
    } else {
        Path::new(base).join(nome).display().to_string()
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Job {
    id: String,
    op: String,
    label: String,
    sources: Vec<String>,
    dst_dir: String,
    user: String,
    status: String,
    bytes_done: u64,
    bytes_total: u64,
    files_done: u64,
    files_total: u64,
    current_file: String,
    speed_bps: u64,
    created_at: f64,
    started_at: Option<f64>,
    finished_at: Option<f64>,
    error: Option<String>,
}

impl Job {
    fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

struct Inner {
    jobs: HashMap<String, Job>,
    cancels: HashMap<String, Arc<AtomicBool>>,
    last_flush: Option<Instant>,
    path: PathBuf,
}

impl Inner {
    /// `_save`: grava os últimos 100 jobs (throttle de 1 s, atômico via .tmp).
    fn save(&mut self, force: bool) {
        let t = Instant::now();
        if !force && self.last_flush.map(|f| t.duration_since(f).as_secs_f64() < 1.0).unwrap_or(false) {
            return;
        }
        self.last_flush = Some(t);
        let mut items: Vec<&Job> = self.jobs.values().collect();
        // ordem de criação, como a inserção no dict do Python
        items.sort_by(|a, b| a.created_at.partial_cmp(&b.created_at).unwrap_or(std::cmp::Ordering::Equal));
        let inicio = items.len().saturating_sub(MAX_PERSISTIDOS);
        let itens: Vec<&Job> = items.into_iter().skip(inicio).collect();
        let Ok(texto) = serde_json::to_string_pretty(&itens) else { return };
        let tmp = self.path.with_extension("tmp"); // "transfers.tmp", como with_suffix(".tmp")
        if fs::write(&tmp, texto).is_ok() {
            let _ = fs::rename(&tmp, &self.path);
        }
    }

    /// `_load`: últimos 100; queued/running viram erro de reinício.
    fn load(&mut self) {
        let Ok(texto) = fs::read_to_string(&self.path) else { return };
        let Ok(entradas) = serde_json::from_str::<Vec<Value>>(&texto) else { return };
        for v in entradas.into_iter().rev().take(MAX_PERSISTIDOS).collect::<Vec<_>>().into_iter().rev() {
            if v.get("id").and_then(Value::as_str).map(str::is_empty).unwrap_or(true) {
                continue;
            }
            let Ok(mut job) = serde_json::from_value::<Job>(v) else { continue };
            if job.status == "queued" || job.status == "running" {
                job.status = "error".into();
                job.error = Some("Interrompida pelo reinício do servidor.".into());
                job.finished_at = Some(agora());
            }
            self.jobs.insert(job.id.clone(), job);
        }
    }
}

fn trava(inner: &Arc<Mutex<Inner>>) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(PoisonError::into_inner)
}

fn update_job(inner: &Arc<Mutex<Inner>>, id: &str, f: impl FnOnce(&mut Job), force: bool) {
    let mut g = trava(inner);
    if let Some(job) = g.jobs.get_mut(id) {
        f(job);
        g.save(force);
    }
}

/// Gestor de transferências: fila com 2 workers, cancelamento cooperativo e
/// persistência em `DATA_DIR/transfers.json`.
pub struct TransferManager {
    inner: Arc<Mutex<Inner>>,
    semaforo: Arc<tokio::sync::Semaphore>,
}

impl TransferManager {
    pub fn new(data_dir: &Path) -> Self {
        let mut inner = Inner {
            jobs: HashMap::new(),
            cancels: HashMap::new(),
            last_flush: None,
            path: data_dir.join("transfers.json"),
        };
        inner.load();
        Self {
            inner: Arc::new(Mutex::new(inner)),
            semaforo: Arc::new(tokio::sync::Semaphore::new(WORKERS)),
        }
    }

    pub fn list_jobs(&self) -> Vec<Value> {
        let g = trava(&self.inner);
        let mut jobs: Vec<&Job> = g.jobs.values().collect();
        jobs.sort_by(|a, b| b.created_at.partial_cmp(&a.created_at).unwrap_or(std::cmp::Ordering::Equal));
        jobs.iter().take(LISTA_MAX).map(|j| j.to_json()).collect()
    }

    /// `enqueue`: valida e agenda; erros de validação voltam como `Err` (422/400).
    pub fn enqueue(&self, op: &str, sources: Vec<String>, dst_dir: &str, user: &str) -> Result<Value, String> {
        if op != "copy" && op != "move" {
            return Err("Operação inválida: use 'copy' ou 'move'.".into());
        }
        if sources.is_empty() {
            return Err("Nenhum item de origem informado.".into());
        }
        let mut dst_resolvido = dst_dir.to_string();
        if !dst_resolvido.starts_with("ftp://") {
            let dp = fs::canonicalize(dst_dir).map_err(|_| "O destino precisa ser uma pasta existente.".to_string())?;
            if !dp.is_dir() {
                return Err("O destino precisa ser uma pasta existente.".into());
            }
            dst_resolvido = dp.display().to_string();
        }
        if op == "move" {
            for src in &sources {
                let resolvida = if src.starts_with("ftp://") { src.clone() } else { resolve_lax(src) };
                if junta(&dst_resolvido, &basename(src)) == resolvida {
                    return Err("A origem e o destino são os mesmos.".into());
                }
            }
        }

        let job_id: String = (0..6).map(|_| format!("{:02x}", rand::random::<u8>())).collect();
        let label = if sources.len() == 1 { basename(&sources[0]) } else { format!("{} itens", sources.len()) };
        let job = Job {
            id: job_id.clone(),
            op: op.into(),
            label,
            sources: sources.clone(),
            dst_dir: dst_resolvido,
            user: user.into(),
            status: "queued".into(),
            bytes_done: 0,
            bytes_total: 0,
            files_done: 0,
            files_total: 0,
            current_file: String::new(),
            speed_bps: 0,
            created_at: agora(),
            started_at: None,
            finished_at: None,
            error: None,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut g = trava(&self.inner);
            g.jobs.insert(job_id.clone(), job.clone());
            g.cancels.insert(job_id.clone(), cancel.clone());
            g.save(true);
        }
        let inner = self.inner.clone();
        let semaforo = self.semaforo.clone();
        tokio::spawn(async move {
            let _perm = semaforo.acquire().await;
            let _ = tokio::task::spawn_blocking(move || run_job(inner, job_id)).await;
        });
        Ok(job.to_json())
    }

    /// `cancel`: sinaliza; job em fila vira "cancelled" na hora.
    pub fn cancel(&self, job_id: &str) -> Option<Value> {
        let mut g = trava(&self.inner);
        if let Some(ev) = g.cancels.get(job_id) {
            ev.store(true, Ordering::Relaxed);
        }
        let mut gravar = false;
        let job = g.jobs.get_mut(job_id)?;
        if job.status == "queued" {
            job.status = "cancelled".into();
            job.finished_at = Some(agora());
            gravar = true;
        }
        let snapshot = job.to_json();
        if gravar {
            g.save(true);
        }
        Some(snapshot)
    }

    /// `clear_finished`: mantém só queued/running.
    pub fn clear_finished(&self) -> Value {
        let mut g = trava(&self.inner);
        g.jobs.retain(|_, j| j.status == "queued" || j.status == "running");
        let vivos: std::collections::HashSet<String> = g.jobs.keys().cloned().collect();
        g.cancels.retain(|id, _| vivos.contains(id));
        g.save(true);
        json!({ "ok": true })
    }
}

// --------------------------------------------------------------------------
// Execução do job (thread bloqueante, como o worker do Python)
// --------------------------------------------------------------------------
fn run_job(inner: Arc<Mutex<Inner>>, id: String) {
    let (sources, dst_dir, op, cancel) = {
        let g = trava(&inner);
        let Some(cancel) = g.cancels.get(&id).cloned() else { return };
        let Some(job) = g.jobs.get(&id) else { return };
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        (job.sources.clone(), job.dst_dir.clone(), job.op.clone(), cancel)
    };

    update_job(&inner, &id, |j| {
        j.status = "running".into();
        j.started_at = Some(agora());
    }, false);

    match executar(&inner, &id, &op, &sources, &dst_dir, &cancel) {
        Ok(()) => {}
        Err(XferError::Cancelled) => finalizar(&inner, &id, "cancelled", Some("Cancelada pelo usuário.".into()), |_| {}),
        Err(XferError::Msg(m)) => finalizar(&inner, &id, "error", Some(m), |_| {}),
    }
}

fn finalizar(inner: &Arc<Mutex<Inner>>, id: &str, status: &str, erro: Option<String>, campos: impl FnOnce(&mut Job)) {
    update_job(inner, id, |j| {
        j.status = status.into();
        j.finished_at = Some(agora());
        j.speed_bps = 0;
        if let Some(e) = erro {
            j.error = Some(e);
        }
        campos(j);
    }, true);
}

fn executar(
    inner: &Arc<Mutex<Inner>>,
    id: &str,
    op: &str,
    sources: &[String],
    dst_dir: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<(), XferError> {
    // 1. Atalho instantâneo: mover no mesmo sistema de arquivos local
    if op == "move"
        && !dst_dir.starts_with("ftp://")
        && sources.iter().all(|s| !s.starts_with("ftp://"))
        && mov_instantanea(inner, id, sources, dst_dir, cancel)?
    {
        finalizar(inner, id, "done", None, |_| {});
        return Ok(());
    }

    // 2. Planeja todos os arquivos (pastas recursivas)
    let (plano, total_bytes) = montar_plano(sources, dst_dir, cancel)?;
    update_job(inner, id, |j| {
        j.files_total = plano.len() as u64;
        j.bytes_total = total_bytes;
    }, false);

    let mut prog = Progresso {
        inner: inner.clone(),
        id: id.to_string(),
        cancel: cancel.clone(),
        bytes_done: 0,
        last_t: Instant::now(),
        last_b: 0,
        speed: 0,
    };
    let mut files_done: u64 = 0;
    for item in &plano {
        if prog.cancel.load(Ordering::Relaxed) {
            return Err(XferError::Cancelled);
        }
        let nome = item.nome.clone();
        update_job(inner, id, |j| j.current_file = nome, false);
        if item.tipo == "dir" {
            garantir_dir(&item.dst)?;
        } else {
            transferir_arquivo(&item.src, &item.dst, &mut prog)?;
        }
        files_done += 1;
        let bytes_done = prog.bytes_done;
        let speed = prog.speed;
        update_job(inner, id, |j| {
            j.files_done = files_done;
            j.bytes_done = bytes_done;
            j.speed_bps = speed;
        }, false);
    }

    if op == "move" {
        for src in sources {
            if prog.cancel.load(Ordering::Relaxed) {
                return Err(XferError::Cancelled);
            }
            remover_origem(src)?;
        }
    }

    finalizar(inner, id, "done", None, |j| {
        j.bytes_done = prog.bytes_done;
        j.files_done = files_done;
        j.current_file = String::new();
    });
    Ok(())
}

/// Progresso com taxa calculada a cada ≥0,4 s (como o `on_chunk` do Python).
struct Progresso {
    inner: Arc<Mutex<Inner>>,
    id: String,
    cancel: Arc<AtomicBool>,
    bytes_done: u64,
    last_t: Instant,
    last_b: u64,
    speed: u64,
}

impl Progresso {
    fn chunk(&mut self, n: u64) -> Result<(), XferError> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(XferError::Cancelled);
        }
        self.bytes_done += n;
        let t = Instant::now();
        let dt = t.duration_since(self.last_t).as_secs_f64();
        if dt >= 0.4 {
            self.speed = round_int((self.bytes_done - self.last_b) as f64 / dt);
            self.last_t = t;
            self.last_b = self.bytes_done;
            let inner = self.inner.clone();
            let id = self.id.clone();
            let (b, s) = (self.bytes_done, self.speed);
            update_job(&inner, &id, |j| {
                j.bytes_done = b;
                j.speed_bps = s;
            }, false);
        }
        Ok(())
    }
}

/// Mudança instantânea no mesmo dispositivo: valida tudo, depois renomeia.
fn mov_instantanea(
    inner: &Arc<Mutex<Inner>>,
    id: &str,
    sources: &[String],
    dst_dir: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<bool, XferError> {
    let dp = resolve_lax(dst_dir);
    let dp_p = Path::new(&dp);
    let dst_dev = fs::metadata(dp_p)
        .map_err(|e| XferError::Msg(files::py_os_error(&e, Some(dp_p))))?
        .dev();
    let mut origens: Vec<(PathBuf, String)> = Vec::new();
    for src in sources {
        let sp = resolve_lax(src);
        let sp_p = Path::new(&sp);
        if !sp_p.exists() {
            return Err(XferError::Msg(format!("Origem não encontrada: {src}")));
        }
        let dev = fs::metadata(sp_p)
            .map_err(|e| XferError::Msg(files::py_os_error(&e, Some(sp_p))))?
            .dev();
        if dev != dst_dev {
            return Ok(false);
        }
        // Python: sp == dst_p or sp in dst_p.parents (sp é ancestral do destino)
        if dp_p.starts_with(&sp) {
            return Err(XferError::Msg("Não é possível mover uma pasta para dentro dela mesma.".into()));
        }
        let nome = Path::new(&sp)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "raiz".into());
        origens.push((sp_p.to_path_buf(), nome));
    }
    for (i, (sp, nome)) in origens.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(XferError::Cancelled);
        }
        let destino = dp_p.join(nome);
        if destino.exists() {
            return Err(XferError::Msg(format!("Já existe '{nome}' no destino.")));
        }
        let i1 = i as u64;
        update_job(inner, id, |j| {
            j.current_file = nome.clone();
            j.files_total = sources.len() as u64;
            j.files_done = i1;
        }, false);
        fs::rename(sp, &destino).map_err(|e| XferError::Msg(files::py_os_error(&e, Some(sp))))?;
        update_job(inner, id, |j| j.files_done = i1 + 1, false);
    }
    Ok(true)
}

#[derive(Debug)]
struct ItemPlano {
    tipo: &'static str, // "dir" | "file"
    src: String,        // vazio para dirs
    dst: String,
    nome: String,
}

/// `_build_plan`: percorre as origens e lista todos os arquivos com tamanho.
fn montar_plano(sources: &[String], dst_dir: &str, cancel: &Arc<AtomicBool>) -> Result<(Vec<ItemPlano>, u64), XferError> {
    let mut plano: Vec<ItemPlano> = Vec::new();
    let mut total: u64 = 0;
    for src in sources {
        if cancel.load(Ordering::Relaxed) {
            return Err(XferError::Cancelled);
        }
        let nome = files::validate_entry_name(&basename(src)).map_err(XferError::Msg)?;
        let destino = junta(dst_dir, &nome);
        // (ramo FTP do Python chega com o MountManager — caminhos ftp:// não
        // existem até lá: POST /api/files/mounts ainda não está migrado)
        let sp = resolve_lax(src);
        let sp_p = Path::new(&sp);
        if !sp_p.exists() {
            return Err(XferError::Msg(format!("Origem não encontrada: {src}")));
        }
        if !dst_dir.starts_with("ftp://") {
            let dp = fs::canonicalize(dst_dir)
                .map_err(|e| XferError::Msg(files::py_os_error(&e, Some(Path::new(dst_dir)))))?;
            // Python: sp == dp or sp in dp.parents
            if dp.starts_with(&sp) {
                return Err(XferError::Msg("Não é possível copiar/mover uma pasta para dentro dela mesma.".into()));
            }
        }
        let meta = fs::metadata(sp_p).map_err(|e| XferError::Msg(files::py_os_error(&e, Some(sp_p))))?;
        let eh_link = sp_p.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false);
        if meta.is_dir() && !eh_link {
            plano.push(ItemPlano { tipo: "dir", src: String::new(), dst: destino.clone(), nome });
            total += caminhar_local(sp_p, &destino, &mut plano, cancel)?;
        } else {
            total += meta.len();
            plano.push(ItemPlano { tipo: "file", src: sp, dst: destino, nome });
        }
    }
    Ok((plano, total))
}

/// `os.walk` (topdown): por diretório visitado planeja sorted(dirs) e depois
/// sorted(files); erros de leitura são engolidos (onerror=None); symlinks de
/// diretório são planejados como pasta vazia, sem recursão.
fn caminhar_local(raiz: &Path, destino_raiz: &str, plano: &mut Vec<ItemPlano>, cancel: &Arc<AtomicBool>) -> Result<u64, XferError> {
    let mut total: u64 = 0;
    let mut pilha: Vec<(PathBuf, String)> = vec![(raiz.to_path_buf(), destino_raiz.to_string())];
    while let Some((atual, dst_atual)) = pilha.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(XferError::Cancelled);
        }
        let Ok(ler) = fs::read_dir(&atual) else { continue }; // os.walk sem onerror: pula
        let mut dirs: Vec<(PathBuf, String, bool)> = Vec::new(); // (caminho, nome, é-symlink)
        let mut arqs: Vec<(PathBuf, String)> = Vec::new();
        for entrada in ler {
            let Ok(entrada) = entrada else { continue };
            let caminho = entrada.path();
            let nome = entrada.file_name().to_string_lossy().into_owned();
            let link = entrada.file_type().map(|t| t.is_symlink()).unwrap_or(false);
            let eh_dir = fs::metadata(&caminho).map(|m| m.is_dir()).unwrap_or(false);
            if eh_dir {
                dirs.push((caminho, nome, link));
            } else {
                arqs.push((caminho, nome));
            }
        }
        dirs.sort_by(|a, b| a.1.cmp(&b.1));
        arqs.sort_by(|a, b| a.1.cmp(&b.1));
        let junta_dest = |base: &str, nome: &str| Path::new(base).join(nome).display().to_string();
        for (_, nome, _) in &dirs {
            plano.push(ItemPlano { tipo: "dir", src: String::new(), dst: junta_dest(&dst_atual, nome), nome: nome.clone() });
        }
        for (c, nome) in &arqs {
            let sz = fs::metadata(c).map(|m| m.len()).unwrap_or(0); // quebrado → 0, como o Python
            total += sz;
            plano.push(ItemPlano { tipo: "file", src: c.display().to_string(), dst: junta_dest(&dst_atual, nome), nome: nome.clone() });
        }
        // recursão na ordem do scandir (pilha invertida para manter a ordem)
        for (c, nome, link) in dirs.into_iter().rev() {
            if !link {
                pilha.push((c, junta_dest(&dst_atual, &nome)));
            }
        }
    }
    Ok(total)
}

fn garantir_dir(dst: &str) -> Result<(), XferError> {
    fs::create_dir_all(dst).map_err(|e| XferError::Msg(files::py_os_error(&e, Some(Path::new(dst)))))
}

/// Cópia local→local em chunks de 256 KiB com `copystat` no final.
fn transferir_arquivo(src: &str, dst: &str, prog: &mut Progresso) -> Result<(), XferError> {
    let sp = Path::new(src);
    let dp = Path::new(dst);
    if let Some(pai) = dp.parent() {
        fs::create_dir_all(pai).map_err(|e| XferError::Msg(files::py_os_error(&e, Some(pai))))?;
    }
    let mut rfh = fs::File::open(sp).map_err(|e| XferError::Msg(files::py_os_error(&e, Some(sp))))?;
    let mut wfh = fs::File::create(dp).map_err(|e| XferError::Msg(files::py_os_error(&e, Some(dp))))?;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = rfh.read(&mut buf).map_err(|e| XferError::Msg(files::py_os_error(&e, Some(sp))))?;
        if n == 0 {
            break;
        }
        wfh.write_all(&buf[..n]).map_err(|e| XferError::Msg(files::py_os_error(&e, Some(dp))))?;
        prog.chunk(n as u64)?;
    }
    copystat(sp, dp);
    Ok(())
}

/// `shutil.copystat`: mode + atime/mtime (falhas ignoradas).
fn copystat(src: &Path, dst: &Path) {
    let Ok(meta) = fs::metadata(src) else { return };
    let _ = fs::set_permissions(dst, meta.permissions());
    let Ok(c) = std::ffi::CString::new(dst.as_os_str().to_string_lossy().as_bytes()) else { return };
    let times = [
        libc::timespec { tv_sec: meta.atime(), tv_nsec: meta.atime_nsec() },
        libc::timespec { tv_sec: meta.mtime(), tv_nsec: meta.mtime_nsec() },
    ];
    unsafe {
        libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0);
    }
}

/// `_remove_source`: pasta real → rmtree; arquivo/symlink → unlink; ausente → ok.
fn remover_origem(src: &str) -> Result<(), XferError> {
    let sp = Path::new(src);
    let meta = match sp.symlink_metadata() {
        Ok(m) => m,
        Err(_) => return Ok(()), // nem arquivo nem symlink → nada a fazer
    };
    if meta.is_dir() {
        files::rmtree(sp).map_err(|e| XferError::Msg(files::py_os_error(&e, Some(sp))))
    } else {
        fs::remove_file(sp).map_err(|e| XferError::Msg(files::py_os_error(&e, Some(sp))))
    }
}

// --------------------------------------------------------------------------
// Testes
// --------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn dir_teste(nome: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cobalt-xfer-{}-{nome}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    async fn espera_status(tm: &TransferManager, id: &str, alvos: &[&str], timeout: Duration) -> Option<Value> {
        let ini = Instant::now();
        while ini.elapsed() < timeout {
            for j in tm.list_jobs() {
                if j["id"].as_str() == Some(id) && alvos.contains(&j["status"].as_str().unwrap_or("")) {
                    return Some(j);
                }
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        None
    }

    fn semeia(raiz: &Path) {
        fs::create_dir_all(raiz.join("sub")).unwrap();
        fs::write(raiz.join("a.txt"), "alpha\n").unwrap();
        fs::write(raiz.join("sub").join("b.bin"), vec![7u8; 3000]).unwrap();
        // mtime fixo para checar o copystat
        let c = std::ffi::CString::new(raiz.join("a.txt").display().to_string()).unwrap();
        let ts = libc::timespec { tv_sec: 1600000000, tv_nsec: 0 };
        let dois = [ts, ts];
        unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), dois.as_ptr(), 0) };
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn validacoes_do_enqueue_igual_ao_python() {
        let base = dir_teste("valida");
        let tm = TransferManager::new(&base);
        assert_eq!(
            tm.enqueue("apagar", vec!["/x".into()], "/tmp", "dev"),
            Err("Operação inválida: use 'copy' ou 'move'.".into())
        );
        assert_eq!(tm.enqueue("copy", vec![], "/tmp", "dev"), Err("Nenhum item de origem informado.".into()));
        assert_eq!(
            tm.enqueue("copy", vec!["/x".into()], "/tmp/cobalt-inexistente-xyz", "dev"),
            Err("O destino precisa ser uma pasta existente.".into())
        );
        // origem e destino iguais (move)
        let src = base.join("origem");
        fs::create_dir_all(&src).unwrap();
        assert_eq!(
            tm.enqueue("move", vec![src.display().to_string()], &base.display().to_string(), "dev"),
            Err("A origem e o destino são os mesmos.".into())
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copia_recursiva_com_copystat_e_contagens() {
        let base = dir_teste("copia");
        let src = base.join("origem");
        let dst = base.join("destino");
        semeia(&src);
        fs::create_dir_all(&dst).unwrap();
        let tm = TransferManager::new(&base);
        let job = tm.enqueue("copy", vec![src.display().to_string()], &dst.display().to_string(), "dev").unwrap();
        let id = job["id"].as_str().unwrap().to_string();
        assert_eq!(job["status"], json!("queued"));
        assert_eq!(job["label"], json!("origem"));
        let fim = espera_status(&tm, &id, &["done"], Duration::from_secs(10)).await.expect("job não terminou");
        assert_eq!(fim["status"], json!("done"));
        assert_eq!(fim["bytes_total"], json!(3006u64)); // 6 + 3000
        assert_eq!(fim["bytes_done"], json!(3006u64));
        assert_eq!(fim["files_total"], json!(4u64)); // raiz + sub + a.txt + b.bin
        assert_eq!(fim["files_done"], json!(4u64));
        assert_eq!(fim["current_file"], json!(""));
        assert_eq!(fim["speed_bps"], json!(0u64));
        assert_eq!(fim["error"], Value::Null);
        // conteúdo e copystat — a pasta é copiada PARA DENTRO do destino
        let alvo = dst.join("origem");
        assert_eq!(fs::read(alvo.join("a.txt")).unwrap(), b"alpha\n");
        assert_eq!(fs::read(alvo.join("sub").join("b.bin")).unwrap(), vec![7u8; 3000]);
        let meta = fs::metadata(alvo.join("a.txt")).unwrap();
        assert_eq!(meta.mtime(), 1600000000, "copystat deve preservar mtime");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(meta.permissions().mode() & 0o777, fs::metadata(src.join("a.txt")).unwrap().permissions().mode() & 0o777);
        // origem intacta (copy)
        assert!(src.join("a.txt").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn move_instantaneo_e_erros_do_worker() {
        let base = dir_teste("move");
        let tm = TransferManager::new(&base);

        // 1. move instantâneo: rename no mesmo fs, current_file retido
        let src = base.join("origem-mov");
        let dst = base.join("destino-mov");
        semeia(&src);
        fs::create_dir_all(&dst).unwrap();
        let job = tm.enqueue("move", vec![src.display().to_string()], &dst.display().to_string(), "dev").unwrap();
        let id = job["id"].as_str().unwrap().to_string();
        let fim = espera_status(&tm, &id, &["done"], Duration::from_secs(10)).await.expect("job não terminou");
        assert_eq!(fim["status"], json!("done"));
        assert_eq!(fim["bytes_total"], json!(0u64), "move instantâneo não planeja bytes");
        assert_eq!(fim["files_total"], json!(1u64));
        assert_eq!(fim["files_done"], json!(1u64));
        assert_eq!(fim["current_file"], json!("origem-mov"), "Python retém o último nome no instantâneo");
        assert!(!src.exists(), "origem removida");
        assert!(dst.join("origem-mov").join("a.txt").exists());

        // 2. destino ocupado → "Já existe 'x' no destino."
        let src2 = base.join("mover-isto");
        fs::create_dir_all(&src2).unwrap();
        let colide = base.join("colide").join("mover-isto");
        fs::create_dir_all(&colide).unwrap();
        let job = tm.enqueue("move", vec![src2.display().to_string()], &base.join("colide").display().to_string(), "dev").unwrap();
        let id = job["id"].as_str().unwrap().to_string();
        let fim = espera_status(&tm, &id, &["error"], Duration::from_secs(10)).await.expect("job não terminou");
        assert_eq!(fim["error"], json!("Já existe 'mover-isto' no destino."));

        // 3. pasta para dentro dela mesma
        let aninhado = base.join("aninhado").join("sub");
        fs::create_dir_all(&aninhado).unwrap();
        let job = tm.enqueue("move", vec![base.join("aninhado").display().to_string()], &aninhado.display().to_string(), "dev").unwrap();
        let id = job["id"].as_str().unwrap().to_string();
        let fim = espera_status(&tm, &id, &["error"], Duration::from_secs(10)).await.expect("job não terminou");
        assert_eq!(fim["error"], json!("Não é possível mover uma pasta para dentro dela mesma."));

        // 4. origem inexistente → job com erro
        let job = tm.enqueue("copy", vec![base.join("fantasma").display().to_string()], &base.display().to_string(), "dev").unwrap();
        let id = job["id"].as_str().unwrap().to_string();
        let fim = espera_status(&tm, &id, &["error"], Duration::from_secs(10)).await.expect("job não terminou");
        assert_eq!(fim["error"], json!(format!("Origem não encontrada: {}", base.join("fantasma").display())));
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelamento_e_limpeza() {
        let base = dir_teste("cancela");
        let tm = Arc::new(TransferManager::new(&base));
        // arquivo grande (esparso): a cópia dura o bastante para o cancel cair
        let src = base.join("grande");
        fs::create_dir_all(&src).unwrap();
        let f = fs::File::create(src.join("dados.bin")).unwrap();
        f.set_len(256 * 1024 * 1024).unwrap();
        let dst = base.join("saida");
        fs::create_dir_all(&dst).unwrap();
        let job = tm.enqueue("copy", vec![src.display().to_string()], &dst.display().to_string(), "dev").unwrap();
        let id = job["id"].as_str().unwrap().to_string();
        let snap = tm.cancel(&id).expect("job existe");
        assert_eq!(snap["op"], json!("copy"));
        let fim = espera_status(&tm, &id, &["cancelled"], Duration::from_secs(30)).await.expect("job não cancelou");
        assert_eq!(fim["status"], json!("cancelled"));
        // cancelar de novo devolve o job sem mudar de status
        assert_eq!(tm.cancel(&id).unwrap()["status"], json!("cancelled"));
        // cancel inexistente → None (rota 404)
        assert!(tm.cancel("nao-existe").is_none());
        // limpeza remove terminadas
        assert_eq!(tm.clear_finished(), json!({ "ok": true }));
        assert!(tm.list_jobs().iter().all(|j| j["status"] == json!("queued") || j["status"] == json!("running")));
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reinicio_marca_como_interrompida() {
        let base = dir_teste("reload");
        let job = json!({
            "id": "abc123def456", "op": "copy", "label": "x", "sources": ["/a"],
            "dst_dir": "/b", "user": "dev", "status": "running", "bytes_done": 5,
            "bytes_total": 10, "files_done": 1, "files_total": 2,
            "current_file": "x", "speed_bps": 99, "created_at": 1.0,
            "started_at": 1.0, "finished_at": null, "error": null
        });
        fs::write(base.join("transfers.json"), serde_json::to_string_pretty(&vec![job.clone()]).unwrap()).unwrap();
        let tm = TransferManager::new(&base);
        let jobs = tm.list_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["status"], json!("error"));
        assert_eq!(jobs[0]["error"], json!("Interrompida pelo reinício do servidor."));
        assert!(jobs[0]["finished_at"].is_number());
        // job já terminado é mantido como está
        let base2 = dir_teste("reload2");
        let mut job = job.clone();
        job["status"] = json!("done");
        job["finished_at"] = json!(2.0);
        fs::write(base2.join("transfers.json"), serde_json::to_string_pretty(&vec![job]).unwrap()).unwrap();
        let tm2 = TransferManager::new(&base2);
        assert_eq!(tm2.list_jobs()[0]["status"], json!("done"));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&base2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn erro_de_os_no_formato_do_python() {
        // Mensagens de erro de sistema operacional no formato str(OSError)
        let base = dir_teste("errno");
        let exc = fs::File::open(base.join("fantasma.bin")).err().unwrap();
        let msg = files::py_os_error(&exc, Some(&base.join("fantasma.bin")));
        assert!(msg.starts_with("[Errno 2] No such file or directory: '"), "msg: {msg}");
        assert!(msg.ends_with(&format!("{}'", base.join("fantasma.bin").display())));
        // sem permissão na pasta pai → rmtree falha com Errno 13 (pula como root)
        if unsafe { libc::geteuid() } == 0 {
            let _ = fs::remove_dir_all(&base);
            return;
        }
        let protegida = base.join("protegida");
        fs::create_dir_all(protegida.join("sub")).unwrap();
        fs::write(protegida.join("sub").join("x"), "x").unwrap();
        let mut perm = fs::metadata(&protegida).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perm.set_mode(0o500);
        fs::set_permissions(&protegida, perm).unwrap();
        let out = files::delete_entry(&protegida.join("sub").display().to_string());
        assert!(
            out["error"].as_str().unwrap_or("").starts_with("[Errno 13] Permission denied: '"),
            "out: {out}"
        );
        let mut perm = fs::metadata(&protegida).unwrap().permissions();
        perm.set_mode(0o700);
        fs::set_permissions(&protegida, perm).unwrap();
        let _ = fs::remove_dir_all(&base);
    }
}
