//! Coletor e controlador IPMI — port de `app/collectors/ipmi.py`.
//!
//! Mesmos parsers, mesma cascata de status, mesmos perfis de ventoinha
//! (Dell iDRAC, Supermicro, Intel BMC, ASRock Rack, PWM hwmon) e suporte a
//! `PANEL_MOCK_IPMI` para desenvolvimento/testes sem BMC.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

pub const HISTORY_LEN: usize = 300;
pub const FAN_PROFILES: [&str; 6] = ["auto", "dell", "supermicro", "intel", "asrock", "hwmon"];

fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

/// Drena um pipe do processo filho em uma thread (evita deadlock de buffer).
pub(crate) fn drena_pipe<R: std::io::Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut p) = pipe {
            let _ = std::io::Read::read_to_string(&mut p, &mut s);
        }
        s
    })
}

fn run(cmd: &[&str], timeout: Duration) -> (i32, String, String) {
    use std::process::{Command, Stdio};
    // Equivale a subprocess.run(timeout=N) do Python: drena os pipes durante a
    // espera (um filho que encha o buffer não trava sozinho), aborta no
    // timeout (ex.: ipmitool pendurado na BMC) e devolve falha (rc != 0).
    let mut child = match Command::new(cmd[0])
        .args(&cmd[1..])
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(exc) => return (1, String::new(), exc.to_string()),
    };
    let t_out = drena_pipe(child.stdout.take());
    let t_err = drena_pipe(child.stderr.take());
    let ini = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if ini.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return (-1, String::new(), format!("Tempo esgotado ({} s): {}", timeout.as_secs(), cmd.join(" ")));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(exc) => return (1, String::new(), exc.to_string()),
        }
    };
    let out_s = t_out.join().unwrap_or_default();
    let err_s = t_err.join().unwrap_or_default();
    (status.code().unwrap_or(-1), out_s, err_s)
}

fn to_float(val: &str) -> Option<f64> {
    let s = val.trim().replace(',', ".");
    if s.is_empty() || matches!(s.to_lowercase().as_str(), "na" | "n/a" | "none" | "---") {
        return None;
    }
    s.parse().ok()
}

// --------------------------------------------------------------------------
// Parsers puros (paridade com os do Python)
// --------------------------------------------------------------------------
pub fn parse_mc_info(text: &str) -> Value {
    let mut info = json!({
        "manufacturer": null, "product": null, "firmware": null,
        "ipmi_version": null, "device_id": null,
    });
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        let (key, val) = (k.trim().to_lowercase(), v.trim());
        let slot = match key.as_str() {
            "manufacturer name" => "manufacturer",
            "product name" => "product",
            "firmware revision" => "firmware",
            "ipmi version" => "ipmi_version",
            "device id" => "device_id",
            _ => continue,
        };
        info[slot] = json!(val);
    }
    info
}

pub fn parse_dcmi_power(text: &str) -> Option<Value> {
    if text.trim().is_empty() {
        return None;
    }
    let mut out = json!({
        "instant_w": null, "min_w": null, "max_w": null, "avg_w": null, "state": null,
    });
    let patterns: [(&str, &str, bool); 4] = [
        ("instant_w", "Instantaneous power reading:", false),
        ("min_w", "Minimum during sampling period:", false),
        ("max_w", "Maximum during sampling period:", false),
        ("avg_w", "Average power reading over sample period:", false),
    ];
    for line in text.lines() {
        let line_t = line.trim();
        for (field, prefix, _) in patterns {
            if let Some(rest) = line_t.strip_prefix(prefix) {
                // O regex do Python aceita \s* antes do número.
                let num: String = rest.trim().chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
                if let Ok(v) = num.parse::<f64>() {
                    out[field] = json!(v);
                }
            }
        }
        if let Some(rest) = line_t.strip_prefix("Power measurement:") {
            out["state"] = json!(rest.trim().split_whitespace().next().unwrap_or(""));
        }
    }
    let algum = ["instant_w", "min_w", "max_w", "avg_w"].iter().any(|f| !out[f].is_null());
    algum.then_some(out)
}

pub fn categorize_sensor(name: &str, unit: &str) -> &'static str {
    let u = unit.to_lowercase();
    let n = name.to_lowercase();
    if u.contains("watt") || u == "w" || n.contains("power") || n.contains("pwr") {
        "power"
    } else if u.contains("amp") || u == "a" || n.contains("curr") {
        "current"
    } else if u.contains("volt") || u == "v" {
        "voltage"
    } else if u.contains("rpm") || n.contains("fan") {
        "fan"
    } else if u.contains("degree") || matches!(u.as_str(), "c" | "°c" | "f") || n.contains("temp") {
        "temp"
    } else {
        "other"
    }
}

pub fn normalize_status(raw: &str) -> &'static str {
    let s = raw.trim().to_lowercase();
    if s.is_empty() || s == "na" {
        return "na";
    }
    if s == "ok" {
        return "ok";
    }
    if ["nr", "cr", "lcr", "ucr", "fail", "assert"].iter().any(|k| s.contains(k)) {
        return "critical";
    }
    if ["nc", "lnc", "unc", "warn"].iter().any(|k| s.contains(k)) {
        return "warn";
    }
    "info"
}

pub fn parse_ipmi_sensors(text: &str) -> Vec<Value> {
    let mut sensors = Vec::new();
    for line in text.lines() {
        if !line.contains('|') {
            continue;
        }
        let cols: Vec<&str> = line.split('|').map(|c| c.trim()).collect();
        if cols.len() < 4 || cols[0].is_empty() {
            continue;
        }
        let category = categorize_sensor(cols[0], cols[2]);
        // Colunas extras: LNR(4), LCR(5), LNC(6), UNC(7), UCR(8), UNR(9)
        let lcr = cols.get(5).and_then(|c| to_float(c));
        let lnc = cols.get(6).and_then(|c| to_float(c));
        let unc = cols.get(7).and_then(|c| to_float(c));
        let ucr = cols.get(8).and_then(|c| to_float(c));
        sensors.push(json!({
            "name": cols[0],
            "category": category,
            "value": to_float(cols[1]),
            "raw_value": cols[1],
            "unit": if ["na", "discrete", "unspecified"].contains(&cols[2].to_lowercase().as_str()) { "" } else { cols[2] },
            "status": normalize_status(cols[3]),
            "raw_status": cols[3],
            "lcr": lcr, "lnc": lnc, "unc": unc, "ucr": ucr,
        }));
    }
    sensors
}

const PSU_NAME_PARTS: [&str; 4] = ["PS", "PSU", "PWR", "POWER"];

/// Agrupa sensores de tensão/corrente/potência por fonte (PS1, PS2, PSU1…).
pub fn group_psu_sensors(sensors: &[Value]) -> Vec<Value> {
    let mut groups: Vec<(String, Vec<&Value>)> = Vec::new();
    for s in sensors {
        let cat = s["category"].as_str().unwrap_or("");
        if !matches!(cat, "voltage" | "current" | "power") {
            continue;
        }
        let name = s["name"].as_str().unwrap_or("").to_uppercase().replace(' ', "");
        let key = PSU_NAME_PARTS
            .iter()
            .find_map(|p| {
                if let Some(rest) = name.strip_prefix(p) {
                    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if !digits.is_empty() {
                        return Some(format!("{p}{digits}"));
                    }
                }
                None
            });
        let Some(key) = key else { continue };
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, list)) => list.push(s),
            None => groups.push((key, vec![s])),
        }
    }
    groups.sort_by(|a, b| (a.0.len(), a.0.clone()).cmp(&(b.0.len(), b.0.clone())));
    groups
        .into_iter()
        .map(|(key, mut members)| {
            // Mesma ordenação do Python: sensores por nome dentro do grupo.
            members.sort_by_key(|s| s["name"].as_str().unwrap_or("").to_string());
            let pick = |cat: &str| -> Value {
                let vals: Vec<Value> = members
                    .iter()
                    .filter(|s| s["category"] == cat && !s["value"].is_null())
                    .map(|s| s["value"].clone())
                    .collect();
                match vals.len() {
                    0 => Value::Null,
                    1 => vals[0].clone(),
                    _ => json!(vals),
                }
            };
            let mut status = "ok";
            for s in &members {
                match s["status"].as_str() {
                    Some("critical") => { status = "critical"; break; }
                    Some("warn") => status = "warn",
                    _ => {}
                }
            }
            json!({
                "id": key, "status": status,
                "voltage_v": pick("voltage"), "current_a": pick("current"), "power_w": pick("power"),
                "sensors": members.iter().map(|s| (*s).clone()).collect::<Vec<_>>(),
            })
        })
        .collect()
}

pub fn detect_vendor_profile(manufacturer: Option<&str>, board: &str) -> &'static str {
    let hay = format!("{} {}", manufacturer.unwrap_or(""), board).to_lowercase();
    if hay.contains("dell") {
        "dell"
    } else if hay.contains("supermicro") {
        "supermicro"
    } else if hay.contains("asrock") {
        "asrock"
    } else if hay.contains("intel") {
        "intel"
    } else if !hwmon_pwm_paths().is_empty() {
        "hwmon"
    } else {
        "unknown"
    }
}

pub fn read_dmi_board() -> String {
    let mut parts = Vec::new();
    for f in ["sys_vendor", "product_name", "board_vendor", "board_name"] {
        if let Ok(v) = std::fs::read_to_string(Path::new("/sys/class/dmi/id").join(f)) {
            parts.push(v.trim().to_string());
        }
    }
    parts.join(" ")
}

pub fn hwmon_pwm_paths() -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/hwmon") {
        for hw in entries.filter_map(|e| e.ok()) {
            if let Ok(pwms) = std::fs::read_dir(hw.path()) {
                for pwm in pwms.filter_map(|e| e.ok()) {
                    let name = pwm.file_name().to_string_lossy().to_string();
                    if is_pwm_name(&name) {
                        found.push(pwm.path());
                    }
                }
            }
        }
    }
    found.sort();
    found
}

fn is_pwm_name(name: &str) -> bool {
    match name.strip_prefix("pwm") {
        Some(rest) => !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()),
        None => false,
    }
}

pub fn has_ipmi_device() -> bool {
    Path::new("/dev").read_dir().map(|mut d| d.any(|e| {
        e.ok().map(|e| e.file_name().to_string_lossy().starts_with("ipmi")).unwrap_or(false)
    })).unwrap_or(false)
}

// --------------------------------------------------------------------------
// Controle de ventoinhas
// --------------------------------------------------------------------------
fn run_raw_sequence(commands: &[Vec<String>]) -> Result<(), String> {
    for args in commands {
        let mut full: Vec<&str> = vec!["ipmitool", "raw"];
        full.extend(args.iter().map(|s| s.as_str()));
        let (rc, _, err) = run(&full, Duration::from_secs(6));
        if rc != 0 {
            let msg = if err.trim().is_empty() { "Falha ao enviar comando IPMI raw." } else { err.trim() };
            let low = msg.to_lowercase();
            if ["invalid command", "0xc1", "not supported", "illegal"].iter().any(|x| low.contains(x)) {
                return Err(format!(
                    "A BMC recusou o comando manual ({msg}). Algumas placas (ex.: Intel S1200) \
bloqueiam o controle manual de ventoinhas via IPMI e aceitam ajustes apenas no perfil de cooling da BIOS."
                ));
            }
            return Err(msg.to_string());
        }
    }
    Ok(())
}

fn apply_hwmon_pwm(manual: bool, pct: u32) -> Result<(), String> {
    let pwms = hwmon_pwm_paths();
    if pwms.is_empty() {
        return Err("Nenhuma interface PWM encontrada em /sys/class/hwmon.".into());
    }
    let val = (pct.clamp(0, 100) as u32 * 255) / 100;
    let mut wrote = 0;
    for pwm in &pwms {
        let en = pwm.with_file_name(format!("{}_enable", pwm.file_name().unwrap_or_default().to_string_lossy()));
        let _ = std::fs::write(&en, if manual { "1" } else { "2" });
        if manual && std::fs::write(pwm, val.to_string()).is_ok() {
            wrote += 1;
        } else if !manual {
            wrote += 1;
        }
    }
    if wrote == 0 {
        return Err("Sem permissão ou suporte para gravar nos controles PWM do kernel.".into());
    }
    Ok(())
}

pub fn apply_fan_command(profile: &str, manual: bool, pct: u32) -> Result<(), String> {
    let pct = pct.clamp(10, 100);
    let hx = format!("0x{pct:02x}");
    let s = |x: &str| x.to_string();

    if profile == "hwmon" {
        return apply_hwmon_pwm(manual, pct);
    }
    if !which_ipmitool() || !has_ipmi_device() {
        return Err("ipmitool ou /dev/ipmi0 não disponível neste servidor.".into());
    }

    let cmds: Vec<Vec<String>> = match profile {
        "dell" if manual => vec![
            vec![s("0x30"), s("0x30"), s("0x01"), s("0x00")],
            vec![s("0x30"), s("0x30"), s("0x02"), s("0xff"), hx],
        ],
        "dell" => vec![vec![s("0x30"), s("0x30"), s("0x01"), s("0x01")]],
        "supermicro" if manual => vec![
            vec![s("0x30"), s("0x45"), s("0x01"), s("0x01")],
            vec![s("0x30"), s("0x70"), s("0x66"), s("0x01"), s("0x00"), hx.clone()],
            vec![s("0x30"), s("0x70"), s("0x66"), s("0x01"), s("0x01"), hx],
        ],
        "supermicro" => vec![vec![s("0x30"), s("0x45"), s("0x01"), s("0x02")]],
        "intel" if manual => vec![vec![s("0x30"), s("0x8c"), hx]],
        "intel" => vec![vec![
            s("0x30"), s("0x89"), s("0xff"), s("0x44"), s("0x10"),
            s("0x01"), s("0x01"), s("0x01"), s("0x03"),
        ]],
        "asrock" if manual => {
            let mut c1 = vec![s("0x3a"), s("0xd8")];
            c1.extend(std::iter::repeat(s("0x01")).take(16));
            let mut c2 = vec![s("0x3a"), s("0xd6")];
            c2.extend(std::iter::repeat(hx).take(16));
            vec![c1, c2]
        }
        "asrock" => {
            let mut c = vec![s("0x3a"), s("0xd8")];
            c.extend(std::iter::repeat(s("0x00")).take(16));
            vec![c]
        }
        _ => return Err(format!("Perfil de ventoinha inválido: {profile}")),
    };
    run_raw_sequence(&cmds)
}

pub fn which_ipmitool() -> bool {
    std::env::var("PATH").unwrap_or_default().split(':').any(|d| Path::new(d).join("ipmitool").exists())
}

// --------------------------------------------------------------------------
// Serviço (cache TTL + histórico + estado da ventoinha)
// --------------------------------------------------------------------------
pub struct IpmiService {
    state_path: PathBuf,
    ttl: Duration,
    cache: Mutex<Option<(Value, String, Instant)>>,
    history: Mutex<VecDeque<Value>>,
    bmc_cache: Mutex<Option<Value>>,
    loop_started: OnceLock<()>,
    fan_state: Mutex<Value>,
}

impl IpmiService {
    pub fn new(data_dir: &Path) -> Arc<Self> {
        let state_path = data_dir.join("ipmi_fan.json");
        let fan_state = std::fs::read_to_string(&state_path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .filter(|v| v.is_object())
            .unwrap_or_else(|| {
                json!({
                    "mode": "auto", "target_pct": 50, "profile": "auto",
                    "detected_profile": "unknown", "last_error": null,
                })
            });
        Arc::new(Self {
            state_path,
            ttl: Duration::from_secs(2),
            cache: Mutex::new(None),
            history: Mutex::new(VecDeque::with_capacity(HISTORY_LEN)),
            bmc_cache: Mutex::new(None),
            loop_started: OnceLock::new(),
            fan_state: Mutex::new(fan_state),
        })
    }

    pub fn start_loop(self: &Arc<Self>) {
        if self.loop_started.set(()).is_err() {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(2500)).await;
                this.snapshot(true);
            }
        });
    }

    fn unavailable(&self, reason: String, has_tool: bool, has_device: bool) -> Value {
        json!({
            "available": false, "mock": false, "reason": reason,
            "has_tool": has_tool, "has_device": has_device,
            "bmc": {}, "dcmi": null, "power_w": null, "fan_avg_rpm": null,
            "temp_max_c": null, "fans": [], "voltages": [], "temps": [],
            "powers": [], "others": [], "psu": [], "sensors": [],
            "fan_control": self.fan_state.lock().unwrap().clone(),
            "history": [], "ts": now_secs(),
        })
    }

    fn collect_once(&self) -> Value {
        if let Ok(fixture) = std::env::var("PANEL_MOCK_IPMI") {
            if let Ok(data) = std::fs::read_to_string(&fixture).map_err(|_| ()).and_then(|t| serde_json::from_str::<Value>(&t).map_err(|_| ())) {
                let sensors: Vec<Value> = data["sensors"].as_array().cloned().unwrap_or_default();
                return self.finish_collect(
                    data["bmc"].clone(),
                    Some(data["dcmi"].clone()).filter(|d| !d.is_null()),
                    sensors,
                    true,
                    data["available"].as_bool().unwrap_or(true),
                    data["reason"].as_str().map(|s| s.to_string()),
                );
            }
            return self.unavailable("Fixture PANEL_MOCK_IPMI inválida.".into(), true, true);
        }

        let has_tool = which_ipmitool();
        let has_dev = has_ipmi_device();
        if !has_tool || !has_dev {
            let reason = if !has_tool {
                "Comando 'ipmitool' não encontrado no servidor.".to_string()
            } else {
                "Dispositivo /dev/ipmi0 não encontrado (carregue ipmi_devintf e ipmi_si ou verifique se o servidor possui BMC).".to_string()
            };
            return self.unavailable(reason, has_tool, has_dev);
        }

        let mut reason: Option<String> = None;
        let mut bmc = self.bmc_cache.lock().unwrap().clone();
        if bmc.is_none() {
            let (rc, out, _) = run(&["ipmitool", "mc", "info"], Duration::from_secs(5));
            bmc = Some(if rc == 0 { parse_mc_info(&out) } else { json!({}) });
            *self.bmc_cache.lock().unwrap() = bmc.clone();
        }
        let (rc_s, s_out, s_err) = run(&["ipmitool", "sensor"], Duration::from_secs(8));
        let sensors = if rc_s == 0 { parse_ipmi_sensors(&s_out) } else { Vec::new() };
        if rc_s != 0 && sensors.is_empty() {
            reason = Some(if s_err.trim().is_empty() { "Falha ao ler sensores IPMI.".into() } else { s_err.trim().to_string() });
        }
        let (rc_d, d_out, _) = run(&["ipmitool", "dcmi", "power", "reading"], Duration::from_secs(5));
        let dcmi = if rc_d == 0 { parse_dcmi_power(&d_out) } else { None };

        self.finish_collect(
            bmc.unwrap_or(json!({})),
            dcmi,
            sensors,
            false,
            true,
            reason,
        )
    }

    fn finish_collect(
        &self,
        bmc: Value,
        dcmi: Option<Value>,
        sensors: Vec<Value>,
        mock: bool,
        available: bool,
        reason: Option<String>,
    ) -> Value {
        let by = |cat: &str| -> Vec<Value> {
            sensors.iter().filter(|s| s["category"] == cat).cloned().collect()
        };
        let powers = sensors
            .iter()
            .filter(|s| matches!(s["category"].as_str(), Some("power") | Some("current")))
            .cloned()
            .collect::<Vec<_>>();

        let mut power_w = dcmi
            .as_ref()
            .and_then(|d| d["instant_w"].as_f64());
        if power_w.is_none() {
            let watts: Vec<f64> = sensors
                .iter()
                .filter(|s| s["category"] == "power" && !s["value"].is_null())
                .filter(|s| {
                    let u = s["unit"].as_str().unwrap_or("").to_lowercase();
                    u.contains("watt") || u == "w"
                })
                .filter_map(|s| s["value"].as_f64())
                .collect();
            if !watts.is_empty() {
                power_w = Some((watts.iter().sum::<f64>() * 10.0).round() / 10.0);
            }
        }

        let fans = by("fan");
        let rpms: Vec<f64> = fans.iter().filter_map(|f| f["value"].as_f64()).collect();
        let fan_avg = if rpms.is_empty() { None } else { Some((rpms.iter().sum::<f64>() / rpms.len() as f64).round()) };

        let temps = by("temp");
        let real: Vec<f64> = temps
            .iter()
            .filter(|t| !t["value"].is_null())
            .filter(|t| {
                let name = t["name"].as_str().unwrap_or("").to_lowercase();
                !(name.contains("margin") || name.contains("mrgn"))
            })
            .filter_map(|t| t["value"].as_f64())
            .collect();
        let vals = if real.is_empty() {
            temps.iter().filter_map(|t| t["value"].as_f64()).collect::<Vec<_>>()
        } else {
            real
        };
        let temp_max = vals.iter().fold(None::<f64>, |m, v| Some(m.map_or(*v, |m| m.max(*v)))).map(|v| (v * 10.0).round() / 10.0);
        let temp_avg = if vals.is_empty() {
            None
        } else {
            Some(((vals.iter().sum::<f64>() / vals.len() as f64) * 10.0).round() / 10.0)
        };

        let detected = detect_vendor_profile(bmc["manufacturer"].as_str(), &read_dmi_board());
        {
            let mut fs = self.fan_state.lock().unwrap();
            fs["detected_profile"] = json!(detected);
        }

        let now = now_secs();
        let point = json!({
            "t": now, "w": power_w, "fan_avg": fan_avg,
            "fans": fans.iter().take(6).map(|f| f["value"].clone()).collect::<Vec<_>>(),
            "temp_max": temp_max, "temp_avg": temp_avg,
        });
        let history: Vec<Value> = {
            let mut hist = self.history.lock().unwrap();
            if hist.len() >= HISTORY_LEN {
                hist.pop_front();
            }
            hist.push_back(point);
            hist.iter().cloned().collect()
        };

        json!({
            "available": available, "mock": mock, "reason": reason,
            "has_tool": true, "has_device": true,
            "bmc": bmc, "dcmi": dcmi, "power_w": power_w,
            "fan_avg_rpm": fan_avg, "temp_max_c": temp_max,
            "fans": fans,
            "voltages": by("voltage"), "temps": temps, "powers": powers, "others": by("other"),
            "psu": group_psu_sensors(&sensors),
            "sensors": sensors,
            "fan_control": self.fan_state.lock().unwrap().clone(),
            "history": history, "ts": now,
        })
    }

    pub fn snapshot(&self, force: bool) -> Value {
        let fixture = std::env::var("PANEL_MOCK_IPMI").unwrap_or_default();
        {
            let cache = self.cache.lock().unwrap();
            if let Some((data, stamp_fixture, stamp)) = cache.as_ref() {
                if !force && *stamp_fixture == fixture && stamp.elapsed() < self.ttl {
                    return data.clone();
                }
            }
        }
        let snap = self.collect_once();
        *self.cache.lock().unwrap() = Some((snap.clone(), fixture, Instant::now()));
        snap
    }

    pub fn set_fan(&self, mode: &str, target_pct: Option<u32>, profile: Option<&str>) -> Result<Value, String> {
        if mode != "auto" && mode != "manual" {
            return Err("Modo inválido: use 'auto' ou 'manual'.".into());
        }
        let (cur_profile, pct, resolved) = {
            let fs = self.fan_state.lock().unwrap();
            let cur_profile = profile.map(|s| s.to_string()).unwrap_or_else(|| fs["profile"].as_str().unwrap_or("auto").to_string());
            if !FAN_PROFILES.contains(&cur_profile.as_str()) {
                return Err("Perfil de ventoinha inválido.".into());
            }
            let pct = target_pct.unwrap_or(fs["target_pct"].as_u64().unwrap_or(50) as u32);
            let resolved = if cur_profile == "auto" {
                fs["detected_profile"].as_str().unwrap_or("unknown").to_string()
            } else {
                cur_profile.clone()
            };
            (cur_profile, pct, resolved)
        };
        let pct = pct.clamp(10, 100);
        if resolved == "unknown" {
            return Err(
                "Fabricante da BMC não reconhecido. Selecione explicitamente o perfil correto \
antes de controlar as ventoinhas; comandos raw variam por placa."
                    .into(),
            );
        }
        let is_mock = std::env::var("PANEL_MOCK_IPMI").is_ok();
        if !is_mock {
            apply_fan_command(&resolved, mode == "manual", pct)?;
        }
        {
            let mut fs = self.fan_state.lock().unwrap();
            fs["mode"] = json!(mode);
            fs["target_pct"] = json!(pct);
            fs["profile"] = json!(cur_profile);
            fs["last_error"] = Value::Null;
        }
        self.save_fan_state();
        {
            let mut cache = self.cache.lock().unwrap();
            if let Some((data, _, stamp)) = cache.as_mut() {
                data["fan_control"] = self.fan_state.lock().unwrap().clone();
                // Invalida o TTL como o Python (stamp = 0).
                *stamp = Instant::now() - self.ttl - Duration::from_secs(10);
            }
        }
        Ok(self.fan_state.lock().unwrap().clone())
    }

    fn save_fan_state(&self) {
        let fs = self.fan_state.lock().unwrap().clone();
        let tmp = self.state_path.with_extension("tmp");
        if std::fs::write(&tmp, serde_json::to_string_pretty(&fs).unwrap_or_default())
            .and_then(|_| std::fs::rename(&tmp, &self.state_path))
            .is_err()
        {
            eprintln!("aviso: não foi possível salvar estado das ventoinhas IPMI");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Testes que mexem em PANEL_MOCK_IPMI rodam em paralelo no mesmo processo:
    /// serializa para evitar corrida de env (pytest não tem esse problema).
    fn env_lock() -> &'static Mutex<()> {
        static L: OnceLock<Mutex<()>> = OnceLock::new();
        L.get_or_init(|| Mutex::new(()))
    }

    const TABELA: &str = "PS1 Voltage 1     | 231.500   | Volts     | ok\n\
PS1 Input Current  | 0.720     | Amps      | ok\n\
PS1 Power          | 148       | Watts     | ok\n\
CPU Fan1           | 4320.000  | RPM       | ok\n\
CPU1 Temp          | 46.000    | degrees C | ok\n\
System Volt        | 12.100    | Volts     | nc\n";

    #[test]
    fn parses_sensor_table_like_python() {
        let sensors = parse_ipmi_sensors(TABELA);
        assert_eq!(sensors.len(), 6);
        assert_eq!(sensors[0]["category"], json!("voltage"));
        assert_eq!(sensors[0]["value"], json!(231.5));
        assert_eq!(sensors[0]["unit"], json!("Volts"));
        assert_eq!(sensors[3]["category"], json!("fan"));
        assert_eq!(sensors[4]["status"], json!("ok"));
        assert_eq!(sensors[5]["status"], json!("warn")); // "nc"
        assert_eq!(sensors[5]["lcr"], Value::Null);
    }

    #[test]
    fn parses_dcmi_and_mc_info() {
        let dcmi = parse_dcmi_power(
            "Instantaneous power reading:   148 Watts\n\
             Minimum during sampling period:   120 Watts\n\
             Maximum during sampling period:   210 Watts\n\
             Average power reading over sample period:   150 Watts\n\
             Power measurement:  Active",
        )
        .unwrap();
        assert_eq!(dcmi["instant_w"], json!(148.0));
        assert_eq!(dcmi["max_w"], json!(210.0));
        assert_eq!(dcmi["state"], json!("Active"));
        assert!(parse_dcmi_power("").is_none());

        let mc = parse_mc_info("Manufacturer Name : Dell Inc.\nProduct Name  : PowerEdge R750\nFirmware Revision : 2.86");
        assert_eq!(mc["manufacturer"], json!("Dell Inc."));
        assert_eq!(mc["firmware"], json!("2.86"));
    }

    #[test]
    fn groups_psu_sensors_and_detects_vendor() {
        let sensors = parse_ipmi_sensors(TABELA);
        let psu = group_psu_sensors(&sensors);
        assert_eq!(psu.len(), 1);
        assert_eq!(psu[0]["id"], json!("PS1"));
        assert_eq!(psu[0]["voltage_v"], json!(231.5));
        assert_eq!(psu[0]["current_a"], json!(0.72));
        assert_eq!(psu[0]["power_w"], json!(148.0));

        // Status crítico de qualquer sensor escala o grupo.
        let ruim = parse_ipmi_sensors("PS1 Status       | 0x        | discrete  | cr\nPS1 Voltage 1    | 231.5     | Volts     | ok");
        let psu_ruim = group_psu_sensors(&ruim);
        // "PS1 Status" é discrete/other → fora; só a tensão entra.
        assert_eq!(psu_ruim[0]["status"], json!("ok"));

        assert_eq!(detect_vendor_profile(Some("Dell Inc."), ""), "dell");
        assert_eq!(detect_vendor_profile(Some("Fabricante X"), "Supermicro X11"), "supermicro");
    }

    #[test]
    fn service_with_mock_fixture() {
        let _guard = env_lock().lock().unwrap();
        let dir = std::env::temp_dir().join(format!("cobalt-ipmi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fixture = dir.join("mock.json");
        std::fs::write(&fixture, r#"{
            "bmc": {"manufacturer": "Dell Inc.", "product": "PowerEdge"},
            "dcmi": {"instant_w": 148.0},
            "sensors": [
                {"name": "PS1 Voltage 1", "category": "voltage", "value": 231.5, "unit": "Volts", "status": "ok"},
                {"name": "PS1 Input Current", "category": "current", "value": 0.72, "unit": "Amps", "status": "ok"}
            ]
        }"#).unwrap();
        std::env::set_var("PANEL_MOCK_IPMI", &fixture);
        let svc = IpmiService::new(&dir);
        let snap = svc.snapshot(true);
        assert_eq!(snap["available"], json!(true));
        assert_eq!(snap["mock"], json!(true));
        assert_eq!(snap["power_w"], json!(148.0));
        assert_eq!(snap["psu"][0]["id"], json!("PS1"));
        assert_eq!(snap["psu"][0]["current_a"], json!(0.72));
        // set_fan em mock não envia comandos
        let fan = svc.set_fan("manual", Some(75), Some("dell")).unwrap();
        assert_eq!(fan["target_pct"], json!(75));
        assert_eq!(fan["mode"], json!("manual"));
        assert_eq!(fan["profile"], json!("dell"));
        // perfil inválido → erro
        assert!(svc.set_fan("manual", Some(50), Some("quantum")).is_err());
        std::env::remove_var("PANEL_MOCK_IPMI");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unavailable_without_tool_or_device() {
        let _guard = env_lock().lock().unwrap();
        // Em máquinas de dev sem /dev/ipmi0 o snapshot é unavailable com razão clara.
        let dir = std::env::temp_dir().join(format!("cobalt-ipmi2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::remove_var("PANEL_MOCK_IPMI");
        let svc = IpmiService::new(&dir);
        let snap = svc.snapshot(true);
        if !has_ipmi_device() {
            assert_eq!(snap["available"], json!(false));
            assert!(snap["reason"].as_str().unwrap().contains("ipmi"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
