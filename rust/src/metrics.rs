//! Métricas em tempo real: port do `app/collectors/system.py`.
//!
//! Um tick por segundo com sysinfo; potência segue a mesma cascata do Python
//! (IPMI → RAPL → hwmon → bateria → estimativa pela carga da CPU). Os formatos
//! JSON são idênticos aos do backend Python — o frontend não muda.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sysinfo::{Components, Networks, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

pub const HISTORY_LEN: usize = 300;

#[derive(Clone)]
pub struct Power {
    pub w: f64,
    pub label: &'static str,
    pub estimated: bool,
}

#[derive(Clone)]
pub struct Sample {
    pub ts: f64,
    pub cpu: f64,
    pub cores: Vec<f64>,
    pub temp: Option<f64>,
    pub load: [f64; 3],
    pub ram_used: u64,
    pub ram_total: u64,
    pub ram_pct: f64,
    pub swap_used: u64,
    pub swap_total: u64,
    pub swap_pct: f64,
    pub up: f64,
    pub down: f64,
    pub nics: Vec<String>,
    pub power: Power,
    pub dio: HashMap<String, [u64; 2]>,
}

impl Sample {
    /// JSON da amostra — mesmas chaves do Python (`Sampler._sample`).
    pub fn to_json(&self) -> Value {
        json!({
            "ts": self.ts,
            "cpu": round1(self.cpu),
            "cores": self.cores.iter().map(|c| round1(*c)).collect::<Vec<_>>(),
            "temp": self.temp,
            "load": self.load.iter().map(|l| round2(*l)).collect::<Vec<_>>(),
            "ram": { "used": self.ram_used, "total": self.ram_total, "pct": round1(self.ram_pct) },
            "swap": { "used": self.swap_used, "total": self.swap_total, "pct": round1(self.swap_pct) },
            "net": { "up": self.up.round(), "down": self.down.round(), "nics": self.nics },
            "power": { "w": round1(self.power.w), "label": self.power.label, "estimated": self.power.estimated },
            "dio": self.dio.iter().map(|(k, v)| (k.clone(), json!([v[0], v[1]]))).collect::<serde_json::Map<String, Value>>(),
        })
    }

    /// Histórico compacto (`run()` do Python).
    pub fn compact(&self) -> Value {
        json!({
            "t": self.ts, "cpu": round1(self.cpu), "ram": round1(self.ram_pct),
            "up": self.up.round(), "down": self.down.round(), "w": round1(self.power.w),
        })
    }
}

fn round1(v: f64) -> f64 { (v * 10.0).round() / 10.0 }
fn round2(v: f64) -> f64 { (v * 100.0).round() / 100.0 }

// --------------------------------------------------------------------------
// Informações estáticas do sistema (`system_info()` do Python)
// --------------------------------------------------------------------------
pub fn system_info(sys: &System) -> Value {
    let osr = os_release();
    let debian_version = std::fs::read_to_string("/etc/debian_version").ok().map(|s| s.trim().to_string());
    let ram_total = sys.total_memory();
    json!({
        "hostname": System::host_name().unwrap_or_default(),
        "os_name": osr.get("NAME").cloned().unwrap_or_else(|| "Linux".into()),
        "os_pretty": osr.get("PRETTY_NAME").cloned().unwrap_or_default(),
        "os_version": osr.get("VERSION_ID").cloned().unwrap_or_default(),
        "os_codename": osr.get("VERSION_CODENAME").cloned().unwrap_or_default(),
        "debian_version": debian_version,
        "kernel": System::kernel_version().unwrap_or_default(),
        "arch": std::env::consts::ARCH,
        "cpu_model": cpu_model(),
        "cpu_cores": System::physical_core_count().unwrap_or(sys.cpus().len().max(1)),
        "cpu_threads": sys.cpus().len().max(1),
        "ram_total": ram_total,
        "boot_time": System::boot_time(),
    })
}

fn os_release() -> HashMap<String, String> {
    for candidate in ["/etc/os-release", "/usr/lib/os-release"] {
        if let Ok(text) = std::fs::read_to_string(candidate) {
            let mut out = HashMap::new();
            for line in text.lines() {
                if line.starts_with('#') { continue; }
                if let Some((k, v)) = line.split_once('=') {
                    out.insert(k.to_string(), v.trim().trim_matches('"').to_string());
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }
    HashMap::new()
}

fn cpu_model() -> String {
    if let Ok(text) = std::fs::read_to_string("/proc/cpuinfo") {
        for line in text.lines() {
            let lower = line.to_lowercase();
            if lower.starts_with("model name") || lower.starts_with("hardware") || lower.starts_with("cpu model") {
                if let Some((_, v)) = line.split_once(':') {
                    return v.trim().to_string();
                }
            }
        }
    }
    std::env::consts::ARCH.to_string()
}

// --------------------------------------------------------------------------
// Leitor de potência (`PowerReader` do Python)
// --------------------------------------------------------------------------
struct PowerReader {
    rapl: OnceLock<Option<Rapl>>,
    rapl_last: Mutex<Option<(Vec<(PathBuf, u64)>, Instant)>>,
    ipmi_value: Arc<RwLock<Option<f64>>>,
    ipmi_started: OnceLock<()>,
}

struct Rapl {
    label: &'static str,
    zones: Vec<(PathBuf, u64)>, // (energy_uj, max_energy_range_uj)
}

impl PowerReader {
    fn new() -> Self {
        Self {
            rapl: OnceLock::new(),
            rapl_last: Mutex::new(None),
            ipmi_value: Arc::new(RwLock::new(None)),
            ipmi_started: OnceLock::new(),
        }
    }

    fn scan_rapl(&self) -> Option<Rapl> {
        let base = Path::new("/sys/class/powercap");
        let mut named: Vec<(String, PathBuf)> = Vec::new();
        for entry in std::fs::read_dir(base).ok()?.filter_map(|e| e.ok()) {
            let p = entry.path();
            let name = p.file_name()?.to_string_lossy().to_string();
            // Só zonas de nível 1 (intel-rapl:X), como no Python.
            if name.starts_with("intel-rapl:") && name.matches(':').count() == 1 {
                let label = std::fs::read_to_string(p.join("name")).ok()?;
                named.push((label.trim().to_string(), p));
            }
        }
        named.sort();
        let (zones, label): (Vec<(PathBuf, u64)>, &'static str) = {
            let psys: Vec<_> = named.iter().filter(|(n, _)| n == "psys").collect();
            if !psys.is_empty() {
                (psys.iter().map(|(_, p)| (p.clone(), 0)).collect(), "RAPL (plataforma)")
            } else {
                let pkgs: Vec<_> = named.iter().filter(|(n, _)| n.starts_with("package")).collect();
                if pkgs.is_empty() {
                    return None;
                }
                (pkgs.iter().map(|(_, p)| (p.clone(), 0)).collect(), "RAPL (CPU e RAM)")
            }
        };
        let zones = zones
            .into_iter()
            .map(|(p, _)| {
                let max = std::fs::read_to_string(p.join("max_energy_range_uj"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .unwrap_or(u32::MAX as u64);
                (p, max)
            })
            .collect();
        Some(Rapl { label, zones })
    }

    fn read_rapl(&self) -> Option<(f64, &'static str)> {
        let rapl = self.rapl.get_or_init(|| self.scan_rapl()).as_ref()?;
        let now = Instant::now();
        let mut energy = Vec::with_capacity(rapl.zones.len());
        for (p, _) in &rapl.zones {
            let v: u64 = std::fs::read_to_string(p.join("energy_uj")).ok()?.trim().parse().ok()?;
            energy.push((p.clone(), v));
        }
        let mut last = self.rapl_last.lock().unwrap();
        let prev = last.take();
        *last = Some((energy.clone(), now));
        let (last_energy, last_time) = prev?;
        let elapsed = now.duration_since(last_time).as_secs_f64();
        if elapsed < 0.2 {
            return None;
        }
        let mut delta: u64 = 0;
        for ((p, max), (_, cur)) in rapl.zones.iter().zip(energy.iter()) {
            let old = last_energy
                .iter()
                .find(|(lp, _)| lp == p)
                .map(|(_, v)| *v)
                .unwrap_or(*cur);
            let mut diff = cur.wrapping_sub(old);
            if *cur < old {
                diff = cur + max - old;
            }
            delta = delta.wrapping_add(diff);
        }
        Some((delta as f64 / 1_000_000.0 / elapsed, rapl.label))
    }

    /// Sobe a tarefa que lê o IPMI a cada 5 s (só se houver /dev/ipmi* + ipmitool).
    fn start_ipmi(&self) -> Arc<RwLock<Option<f64>>> {
        let started = self.ipmi_started.set(());
        let value = self.ipmi_value.clone();
        if started.is_ok() {
            let has_tool = Path::new("/usr/bin/ipmitool").exists() || which_ipmitool();
            let has_dev = Path::new("/dev").read_dir().map(|mut d| d.any(|e| {
                e.ok().map(|e| e.file_name().to_string_lossy().starts_with("ipmi")).unwrap_or(false)
            })).unwrap_or(false);
            if has_tool && has_dev {
                let sink = value.clone();
                tokio::spawn(async move {
                    loop {
                        let parsed = read_ipmi_power().await;
                        *sink.write().unwrap() = parsed;
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                });
            }
        }
        value
    }
}

fn which_ipmitool() -> bool {
    std::env::var("PATH").unwrap_or_default().split(':').any(|d| Path::new(d).join("ipmitool").exists())
}

async fn read_ipmi_power() -> Option<f64> {
    let out = tokio::process::Command::new("ipmitool")
        .args(["dcmi", "power", "reading"])
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    // "Instantaneous power reading:   148 Watts"
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("Instantaneous power reading:") {
            let num: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
            return num.parse().ok();
        }
    }
    None
}

fn read_hwmon() -> Option<(f64, &'static str)> {
    let mut total = 0.0;
    let mut found = false;
    for entry in Path::new("/sys/class/hwmon").read_dir().ok()?.filter_map(|e| e.ok()) {
        for name in ["power1_average", "power1_input"] {
            if let Ok(v) = std::fs::read_to_string(entry.path().join(name)) {
                if let Ok(uw) = v.trim().parse::<f64>() {
                    total += uw / 1_000_000.0;
                    found = true;
                }
                break;
            }
        }
    }
    found.then_some((total, "Sensor hwmon"))
}

fn read_battery() -> Option<(f64, &'static str)> {
    for entry in Path::new("/sys/class/power_supply").read_dir().ok()?.filter_map(|e| e.ok()) {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("BAT") {
            continue;
        }
        let status = std::fs::read_to_string(entry.path().join("status")).unwrap_or_default();
        if status.trim() != "Discharging" {
            continue;
        }
        if let Ok(uw) = std::fs::read_to_string(entry.path().join("power_now")) {
            if let Ok(v) = uw.trim().parse::<f64>() {
                return Some((v / 1_000_000.0, "Bateria"));
            }
        }
    }
    None
}

// --------------------------------------------------------------------------
// Amostrador (`Sampler` do Python)
// --------------------------------------------------------------------------
pub struct Sampler {
    pub latest: Arc<RwLock<Option<Sample>>>,
    pub history: Arc<Mutex<VecDeque<Value>>>,
    pub procs: Arc<Mutex<System>>,
    power: PowerReader,
    nics: Mutex<(Vec<String>, Instant)>,
    last_net: Mutex<Option<(u64, u64, Instant)>>,
    last_dio: Mutex<Option<(HashMap<String, [u64; 2]>, Instant)>>,
}

pub fn sampler_settings(settings: &crate::settings::Settings) -> (f64, f64) {
    let s = settings.get();
    (
        s["power_idle_w"].as_f64().unwrap_or(15.0),
        s["power_max_w"].as_f64().unwrap_or(65.0),
    )
}

impl Sampler {
    pub fn new(latest: Arc<RwLock<Option<Sample>>>) -> Self {
        Self {
            latest,
            history: Arc::new(Mutex::new(VecDeque::with_capacity(HISTORY_LEN))),
            procs: Arc::new(Mutex::new(System::new())),
            power: PowerReader::new(),
            nics: Mutex::new((Vec::new(), Instant::now() - Duration::from_secs(60))),
            last_net: Mutex::new(None),
            last_dio: Mutex::new(None),
        }
    }

    pub fn history_list(&self) -> Vec<Value> {
        self.history.lock().unwrap().iter().cloned().collect()
    }

    /// Um tick de coleta (1 s); `&self` com mutabilidade interna para viver em `Arc`.
    fn sample(&self, sys: &mut System, settings: &crate::settings::Settings) -> Sample {
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        let cpus = sys.cpus();
        let cpu = cpus.first().map(|c| c.cpu_usage() as f64).unwrap_or(0.0);
        let cores: Vec<f64> = cpus.iter().skip(1).map(|c| c.cpu_usage() as f64).collect();
        let ram = sys.used_memory();
        let ram_total = sys.total_memory();
        let swap = sys.used_swap();
        let swap_total = sys.total_swap();
        let load = System::load_average();

        // Rede: taxas por segundo sobre as interfaces físicas.
        let nets = Networks::new_with_refreshed_list();
        let names = self.nic_names(&nets);
        let mut sent = 0u64;
        let mut recv = 0u64;
        for (name, data) in &nets {
            if names.contains(&name.to_string()) {
                sent += data.total_transmitted();
                recv += data.total_received();
            }
        }
        let (up, down) = {
            let mut last = self.last_net.lock().unwrap();
            match last.take() {
                Some((ls, lr, lt)) => {
                    let span = lt.elapsed().as_secs_f64().max(0.001);
                    *last = Some((sent, recv, Instant::now()));
                    (
                        (sent.saturating_sub(ls) as f64 / span).max(0.0),
                        (recv.saturating_sub(lr) as f64 / span).max(0.0),
                    )
                }
                None => {
                    *last = Some((sent, recv, Instant::now()));
                    (0.0, 0.0)
                }
            }
        };

        // I/O de disco por dispositivo (/proc/diskstats, como psutil).
        let dio = self.disk_rates();

        let power = self.read_power(cpu, settings);

        Sample {
            ts: unix_now(),
            cpu,
            cores,
            temp: cpu_temperature(),
            load: [load.one, load.five, load.fifteen],
            ram_used: ram,
            ram_total,
            ram_pct: if ram_total > 0 { ram as f64 / ram_total as f64 * 100.0 } else { 0.0 },
            swap_used: swap,
            swap_total,
            swap_pct: if swap_total > 0 { swap as f64 / swap_total as f64 * 100.0 } else { 0.0 },
            up,
            down,
            nics: names,
            power,
            dio,
        }
    }

    fn nic_names(&self, nets: &Networks) -> Vec<String> {
        let mut cache = self.nics.lock().unwrap();
        let (names, at) = &*cache;
        if at.elapsed() < Duration::from_secs(30) && !names.is_empty() {
            return names.clone();
        }
        let mut physical: Vec<String> = Vec::new();
        for name in nets.keys() {
            if name == "lo" {
                continue;
            }
            if Path::new("/sys/class/net").join(name).join("device").exists() {
                physical.push(name.clone());
            }
        }
        if physical.is_empty() {
            physical = nets.keys().filter(|n| n != &"lo").cloned().collect();
        }
        *cache = (physical.clone(), Instant::now());
        physical
    }

    fn disk_rates(&self) -> HashMap<String, [u64; 2]> {
        let current = read_diskstats();
        let mut last = self.last_dio.lock().unwrap();
        let mut out = HashMap::new();
        if let Some((old, old_at)) = last.as_ref() {
            let span = old_at.elapsed().as_secs_f64().max(0.001);
            for (name, cur) in &current {
                if let Some(old_v) = old.get(name) {
                    let r = (cur[0].saturating_sub(old_v[0]) as f64 / span).max(0.0).round() as u64;
                    let w = (cur[1].saturating_sub(old_v[1]) as f64 / span).max(0.0).round() as u64;
                    out.insert(name.clone(), [r, w]);
                }
            }
        }
        *last = Some((current, Instant::now()));
        out
    }

    fn read_power(&self, cpu: f64, settings: &crate::settings::Settings) -> Power {
        // Cascata idêntica ao Python: IPMI → RAPL → hwmon → bateria → estimativa.
        let ipmi = self.power.start_ipmi();
        if let Some(w) = *ipmi.read().unwrap() {
            return Power { w, label: "IPMI (máquina inteira)", estimated: false };
        }
        if let Some((w, label)) = self.power.read_rapl() {
            return Power { w, label, estimated: false };
        }
        if let Some((w, label)) = read_hwmon() {
            return Power { w, label, estimated: false };
        }
        if let Some((w, label)) = read_battery() {
            return Power { w, label, estimated: false };
        }
        let (idle, peak) = sampler_settings(settings);
        let w = idle + (peak - idle) * cpu.clamp(0.0, 100.0) / 100.0;
        Power { w, label: "Estimado pela carga da CPU", estimated: true }
    }
}

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// Lê `/proc/diskstats` para os mesmos dispositivos do psutil (bytes lidos/escritos).
fn read_diskstats() -> HashMap<String, [u64; 2]> {
    let mut out = HashMap::new();
    if let Ok(text) = std::fs::read_to_string("/proc/diskstats") {
        for line in text.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 14 {
                continue;
            }
            let name = cols[2];
            if !is_tracked_disk(name) {
                continue;
            }
            let sectors_read: u64 = cols[5].parse().unwrap_or(0);
            let sectors_written: u64 = cols[9].parse().unwrap_or(0);
            out.insert(name.to_string(), [sectors_read * 512, sectors_written * 512]);
        }
    }
    out
}

fn is_tracked_disk(name: &str) -> bool {
    // sd[a-z]+, vd[a-z]+, xvd[a-z]+, hd[a-z]+, nvme\d+n\d+, md\d+
    let alpha = |c: char| c.is_ascii_lowercase();
    if let Some(rest) = name.strip_prefix("nvme") {
        let mut parts = rest.split('n');
        return parts.next().map(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())).unwrap_or(false)
            && parts.next().map(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())).unwrap_or(false)
            && parts.next().is_none();
    }
    if let Some(rest) = name.strip_prefix("md") {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit());
    }
    for prefix in ["sd", "vd", "xvd", "hd"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return !rest.is_empty() && rest.chars().all(alpha);
        }
    }
    false
}

/// Temperatura da CPU: máximo entre os sensores conhecidos (como no Python).
fn cpu_temperature() -> Option<f64> {
    // Componentes são caros: atualiza no máximo a cada 5 s.
    static CACHE: OnceLock<Mutex<(Option<f64>, Instant)>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new((None, Instant::now() - Duration::from_secs(60))));
    let mut cache = cache.lock().unwrap();
    if cache.1.elapsed() < Duration::from_secs(5) {
        return cache.0;
    }
    let mut comps = Components::new_with_refreshed_list();
    comps.refresh(false);
    let mut best: Option<f64> = None;
    for comp in &comps {
        let label = comp.label().to_lowercase();
        if ["coretemp", "k10temp", "zenpower", "cpu_thermal", "acpitz"].iter().any(|k| label.contains(k)) {
            if let Some(t) = comp.temperature() {
                let t = t as f64;
                if t > 0.0 {
                    best = Some(best.map_or(t, |b: f64| b.max(t)));
                }
            }
        }
    }
    cache.0 = best.map(|t| (t * 10.0).round() / 10.0);
    cache.1 = Instant::now();
    cache.0
}

/// Laço do amostrador: roda para sempre em tarefa tokio (1 s por tick).
pub async fn run_sampler(
    mut sys: System,
    sampler: Arc<Sampler>,
    settings: Arc<crate::settings::Settings>,
) {
    // Primeira leitura serve de base (como psutil.cpu_percent no Python).
    sys.refresh_cpu_usage();
    let mut next_tick = tokio::time::Instant::now();
    loop {
        next_tick += Duration::from_secs(1);
        let sample = sampler.sample(&mut sys, &settings);
        // Processos: cpu_usage entre refreshes (janela de 1 s, como psutil).
        // cmd/usuário são necessários para /api/processes; as tasks (threads)
        // ficam habilitadas para contar threads, mas `procs::rows` as filtra.
        sampler.procs.lock().unwrap().refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_cpu()
                .with_memory()
                .with_cmd(UpdateKind::Always)
                .with_user(UpdateKind::Always),
        );
        *sampler.latest.write().unwrap() = Some(sample.clone());
        {
            let mut hist = sampler.history.lock().unwrap();
            if hist.len() >= HISTORY_LEN {
                hist.pop_front();
            }
            hist.push_back(sample.compact());
        }
        let now = tokio::time::Instant::now();
        if next_tick < now {
            next_tick = now;
        }
        tokio::time::sleep_until(next_tick).await;
    }
}
