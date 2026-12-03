//! Contador de energia: port do `app/energy.py`.
//!
//! Integra a potência do amostrador a cada 5 s, guarda baldes por hora em
//! `DATA_DIR/energy_history.jsonl` (horas fechadas) e `energy_current.json`
//! (hora em curso), com o preço do kWh vigente gravado em cada balde.
//! Agregações (dia/semana/mês/ano e perfil por hora do dia) são funções puras.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{Datelike, Local, TimeZone, Timelike};
use serde_json::{json, Value};

pub const RETENTION_DAYS: u64 = 730;
pub const INTEGRATE_INTERVAL_SECS: u64 = 5;
const MAX_CREDIT_SECS: f64 = 25.0;

#[derive(Clone)]
pub struct Bucket {
    pub h: i64,
    pub wh: f64,
    pub wmax: f64,
    pub n: u64,
    pub src: String,
    pub price: f64,
}

impl Bucket {
    fn to_json(&self) -> Value {
        json!({
            "h": self.h, "wh": round4(self.wh), "wmax": round1(self.wmax),
            "n": self.n, "src": self.src, "price": self.price,
        })
    }
}

fn bucket_from(v: &Value) -> Option<Bucket> {
    Some(Bucket {
        // O Python grava "h" como float (1795402800.0) — aceitar int e float.
        h: v.get("h")?.as_f64()? as i64,
        wh: v.get("wh")?.as_f64().unwrap_or(0.0),
        wmax: v.get("wmax")?.as_f64().unwrap_or(0.0),
        n: v.get("n")?.as_u64().unwrap_or(0),
        src: v.get("src").and_then(|s| s.as_str()).unwrap_or("").to_string(),
        price: v.get("price").and_then(|p| p.as_f64()).unwrap_or(0.0),
    })
}

pub fn hour_start(ts: i64) -> i64 {
    ts - ts.rem_euclid(3600)
}

/// Arredondamento compatível com o `round()` do Python (half-to-even sobre o
/// valor binário exato — via formatação decimal correta do Rust).
fn round_digits(v: f64, digits: usize) -> f64 {
    format!("{:.*}", digits, v).parse::<f64>().unwrap_or(v)
}
fn round4(v: f64) -> f64 { round_digits(v, 4) }
fn round5(v: f64) -> f64 { round_digits(v, 5) }
fn round1(v: f64) -> f64 { round_digits(v, 1) }

fn bucket_kwh(b: &Bucket) -> f64 {
    (b.wh.max(0.0)) / 1000.0
}

/// Custo do balde: preço vigente na gravação; se era 0, usa o atual.
fn bucket_cost(b: &Bucket, current_price: f64) -> f64 {
    let price = if b.price > 0.0 { b.price } else { current_price.max(0.0) };
    bucket_kwh(b) * price
}

fn local_midnight(ts: i64) -> Option<i64> {
    let dt = Local.timestamp_opt(ts, 0).single()?;
    Some(Local.with_ymd_and_hms(dt.year(), dt.month(), dt.day(), 0, 0, 0).single()?.timestamp())
}

// --------------------------------------------------------------------------
// Agregações (funções puras — espelham as do Python)
// --------------------------------------------------------------------------
/// Agrupa baldes por `hour|day|week|month|year`. Pontos com t/key/kwh/cost/wmax/hours.
pub fn aggregate(buckets: &[Bucket], grouping: &str, current_price: f64) -> Result<Vec<Value>, String> {
    #[derive(Default)]
    struct Acc {
        t: i64,
        key: String,
        wh: f64,
        cost: f64,
        wmax: f64,
        hours: u64,
    }
    let mut groups: BTreeMap<i64, Acc> = BTreeMap::new();
    for b in buckets {
        let (t, key) = match grouping {
            "hour" => {
                let dt = Local.timestamp_opt(b.h, 0).single().unwrap_or_default();
                (b.h, dt.format("%Y-%m-%dT%H:00").to_string())
            }
            "day" => {
                let dt = Local.timestamp_opt(b.h, 0).single().unwrap_or_default();
                let t = local_midnight(b.h).unwrap_or(b.h);
                (t, dt.format("%Y-%m-%d").to_string())
            }
            "week" => {
                let dt = Local.timestamp_opt(b.h, 0).single().unwrap_or_default();
                let iso = dt.iso_week();
                let monday = chrono::NaiveDate::from_isoywd_opt(dt.year(), iso.week(), chrono::Weekday::Mon)
                    .and_then(|d| d.and_hms_opt(0, 0, 0))
                    .unwrap_or_default();
                let t = Local
                    .from_local_datetime(&monday)
                    .single()
                    .map(|d| d.timestamp())
                    .unwrap_or(b.h);
                (t, format!("{}-W{:02}", dt.year(), iso.week()))
            }
            "month" => {
                let dt = Local.timestamp_opt(b.h, 0).single().unwrap_or_default();
                let t = Local
                    .with_ymd_and_hms(dt.year(), dt.month(), 1, 0, 0, 0)
                    .single()
                    .map(|d| d.timestamp())
                    .unwrap_or(b.h);
                (t, format!("{:04}-{:02}", dt.year(), dt.month()))
            }
            "year" => {
                let dt = Local.timestamp_opt(b.h, 0).single().unwrap_or_default();
                let t = Local
                    .with_ymd_and_hms(dt.year(), 1, 1, 0, 0, 0)
                    .single()
                    .map(|d| d.timestamp())
                    .unwrap_or(b.h);
                (t, format!("{:04}", dt.year()))
            }
            other => return Err(format!("Agrupamento inválido: {other:?} (use hour, day, week, month ou year)")),
        };
        let acc = groups.entry(t).or_insert_with(|| Acc { t, key: key.clone(), ..Default::default() });
        acc.wh += b.wh;
        acc.cost += bucket_cost(b, current_price);
        acc.wmax = acc.wmax.max(b.wmax);
        acc.hours += 1;
    }
    Ok(groups
        .into_values()
        .map(|a| json!({
            "t": a.t, "key": a.key, "kwh": round4(a.wh / 1000.0),
            "cost": round4(a.cost), "wmax": round1(a.wmax), "hours": a.hours,
        }))
        .collect())
}

/// Perfil por hora do dia (média por dia com dados) + pico de gasto.
pub fn profile_by_hour(buckets: &[Bucket], current_price: f64) -> Value {
    let mut totals = [0f64; 24];
    let mut days_per_hour: [std::collections::BTreeSet<String>; 24] = Default::default();
    for b in buckets {
        let dt = Local.timestamp_opt(b.h, 0).single().unwrap_or_default();
        let hour = dt.hour() as usize;
        totals[hour] += b.wh;
        days_per_hour[hour].insert(dt.format("%Y-%m-%d").to_string());
    }
    let all_days: std::collections::BTreeSet<&String> = days_per_hour.iter().flatten().collect();
    let n_days = all_days.len() as f64;

    let mut rows = Vec::with_capacity(24);
    let mut peak: Option<Value> = None;
    for hour in 0..24usize {
        let kwh_total = totals[hour] / 1000.0;
        let kwh_avg = if n_days > 0.0 { kwh_total / n_days } else { 0.0 };
        let cost_avg = kwh_avg * current_price.max(0.0);
        let row = json!({
            "hour": hour,
            "kwh_total": round4(kwh_total),
            "kwh_avg": round5(kwh_avg),
            "cost_total": round4(kwh_total * current_price.max(0.0)),
            "cost_avg": round5(cost_avg),
        });
        if n_days > 0.0 && peak.as_ref().map_or(true, |p| {
            row["cost_avg"].as_f64() > p["cost_avg"].as_f64()
        }) {
            peak = Some(row.clone());
        }
        rows.push(row);
    }
    json!({ "days": all_days.len(), "rows": rows, "peak": peak })
}

fn sum_since(buckets: &[Bucket], lo: i64, current_price: f64) -> Value {
    let mut kwh = 0.0;
    let mut cost = 0.0;
    for b in buckets {
        if b.h >= lo {
            kwh += bucket_kwh(b);
            cost += bucket_cost(b, current_price);
        }
    }
    json!({ "kwh": round4(kwh), "cost": round4(cost) })
}

// --------------------------------------------------------------------------
// Gravação
// --------------------------------------------------------------------------
pub struct EnergyRecorder {
    dir: PathBuf,
    hist_path: PathBuf,
    cur_path: PathBuf,
    inner: Mutex<EnergyInner>,
    dirty_history: AtomicBool,
    latest: std::sync::Arc<std::sync::RwLock<Option<crate::metrics::Sample>>>,
}

struct EnergyInner {
    buckets: BTreeMap<i64, Bucket>,
    /// Hora aberta (chave em `buckets`) — sem clone, sem divergência de estado.
    current_h: Option<i64>,
    prev: Option<(f64, f64, String)>,
    last_flush: Instant,
}

impl EnergyRecorder {
    pub fn new(
        data_dir: &Path,
        latest: std::sync::Arc<std::sync::RwLock<Option<crate::metrics::Sample>>>,
    ) -> Self {
        let hist_path = data_dir.join("energy_history.jsonl");
        let cur_path = data_dir.join("energy_current.json");
        let recorder = Self {
            dir: data_dir.to_path_buf(),
            hist_path,
            cur_path,
            inner: Mutex::new(EnergyInner {
                buckets: BTreeMap::new(),
                current_h: None,
                prev: None,
                last_flush: Instant::now(),
            }),
            dirty_history: AtomicBool::new(false),
            latest,
        };
        recorder.load();
        recorder
    }

    fn load(&self) {
        let mut inner = self.inner.lock().unwrap();
        if let Ok(text) = fs::read_to_string(&self.hist_path) {
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(line) {
                    if let Some(b) = bucket_from(&v) {
                        inner.buckets.insert(b.h, b);
                    }
                }
            }
        }
        if let Ok(text) = fs::read_to_string(&self.cur_path) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Some(b) = bucket_from(&v) {
                    if inner.buckets.contains_key(&b.h) {
                        // Balde já fechado no histórico: a hora corrente recomeça.
                        inner.current_h = None;
                    } else {
                        inner.current_h = Some(b.h);
                        inner.buckets.insert(b.h, b);
                    }
                }
            }
        }
        eprintln!("energia: {} baldes horários carregados", inner.buckets.len());
    }

    fn append_history(&self, bucket: &Bucket) {
        use std::io::Write;
        let Ok(mut fh) = fs::OpenOptions::new().create(true).append(true).open(&self.hist_path) else {
            eprintln!("aviso: não foi possível abrir o histórico de energia");
            return;
        };
        let _ = writeln!(fh, "{}", bucket.to_json());
    }

    fn rewrite_history(&self, buckets: &BTreeMap<i64, Bucket>) {
        let tmp = self.hist_path.with_extension("tmp");
        let body: String = buckets
            .values()
            .map(|b| serde_json::to_string(&b.to_json()).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n");
        if fs::write(&tmp, format!("{body}\n")).and_then(|_| fs::rename(&tmp, &self.hist_path)).is_err() {
            eprintln!("aviso: não foi possível reescrever o histórico de energia");
        }
    }

    fn write_current(&self, inner: &EnergyInner) {
        let Some(h) = inner.current_h else { return };
        let Some(b) = inner.buckets.get(&h) else { return };
        let tmp = self.cur_path.with_extension("tmp");
        if fs::write(&tmp, serde_json::to_string(&b.to_json()).unwrap_or_default())
            .and_then(|_| fs::rename(&tmp, &self.cur_path))
            .is_err()
        {
            eprintln!("aviso: não foi possível gravar o balde de energia atual");
        }
    }

    fn close_current(&self, inner: &mut EnergyInner) {
        if let Some(h) = inner.current_h {
            if let Some(b) = inner.buckets.get(&h) {
                if b.n > 0 {
                    self.append_history(b);
                }
            }
        }
        inner.current_h = None;
        let cutoff = hour_start(unix_now()) - (RETENTION_DAYS as i64) * 86_400;
        let before = inner.buckets.len();
        inner.buckets.retain(|h, _| *h >= cutoff);
        if inner.buckets.len() != before || self.dirty_history.load(Ordering::Relaxed) {
            self.rewrite_history(&inner.buckets);
            self.dirty_history.store(false, Ordering::Relaxed);
        }
    }

    /// Um passo de integração a partir da última amostra do amostrador.
    pub fn integrate(
        &self,
        sample: Option<(f64, Option<(f64, String)>)>, // (ts, Some((w, label)))
        settings: &crate::settings::Settings,
    ) {
        let Some((ts, power)) = sample else {
            self.inner.lock().unwrap().prev = None;
            return;
        };
        let Some((w, label)) = power else {
            self.inner.lock().unwrap().prev = None;
            return;
        };
        let price = settings.get()["energy_price_per_kwh"].as_f64().unwrap_or(0.0);
        let mut inner = self.inner.lock().unwrap();
        let mut credited = false;
        if let Some((prev_ts, prev_w, _)) = inner.prev {
            let dt = ts - prev_ts;
            if dt > 0.0 && dt <= MAX_CREDIT_SECS {
                let h = hour_start(ts as i64);
                let wh = (prev_w + w) / 2.0 * dt / 3600.0;
                let needs_new = inner.current_h != Some(h);
                if needs_new {
                    self.close_current(&mut inner);
                    inner.buckets.insert(
                        h,
                        Bucket { h, wh: 0.0, wmax: 0.0, n: 0, src: label.clone(), price },
                    );
                    inner.current_h = Some(h);
                }
                // A hora aberta vive só no mapa: uma única fonte de verdade.
                if let Some(b) = inner.buckets.get_mut(&h) {
                    b.wh += wh;
                    b.wmax = b.wmax.max(w);
                    b.n += 1;
                    b.src = label.clone();
                }
                credited = true;
            }
        }
        inner.prev = Some((ts, w, label));
        if !credited {
            if let Some(ch) = inner.current_h {
                if hour_start(ts as i64) > ch {
                    // Lacuna atravessou a virada de hora: fecha sem dados novos.
                    self.close_current(&mut inner);
                }
            }
        }
    }

    pub fn flush(&self, force: bool) {
        let mut inner = self.inner.lock().unwrap();
        if force || inner.last_flush.elapsed() >= Duration::from_secs(30) {
            self.write_current(&inner);
            inner.last_flush = Instant::now();
        }
    }

    /// Ciclo do contador: roda para sempre em tarefa tokio.
    pub async fn run(self: std::sync::Arc<Self>, settings: std::sync::Arc<crate::settings::Settings>) {
        let mut next_tick = tokio::time::Instant::now();
        loop {
            next_tick += Duration::from_secs(INTEGRATE_INTERVAL_SECS);
            let sample = self.latest.read().unwrap().clone();
            let payload = sample.map(|s| {
                let power = s.power.clone();
                (s.ts, Some((power.w, power.label.to_string())))
            });
            self.integrate(payload, &settings);
            // Hora virou sem amostra? Fecha o balde anterior.
            {
                let mut inner = self.inner.lock().unwrap();
                if let Some(ch) = inner.current_h {
                    if hour_start(unix_now()) > ch {
                        self.close_current(&mut inner);
                    }
                }
            }
            self.flush(false);
            let now = tokio::time::Instant::now();
            if next_tick < now {
                next_tick = now;
            }
            tokio::time::sleep_until(next_tick).await;
        }
    }

    pub fn summary(&self, settings: &crate::settings::Settings) -> Value {
        let s = settings.get();
        let price = s["energy_price_per_kwh"].as_f64().unwrap_or(0.0).max(0.0);
        let currency = s["energy_currency"].as_str().unwrap_or("R$").to_string();
        let buckets: Vec<Bucket> = self.inner.lock().unwrap().buckets.values().cloned().collect();
        let since = buckets.iter().map(|b| b.h).min();
        let now = unix_now();
        let local = Local.timestamp_opt(now as i64, 0).single().unwrap_or_default();
        let today_start = local_midnight(now as i64).unwrap_or(0);
        let month_start = Local
            .with_ymd_and_hms(local.year(), local.month(), 1, 0, 0, 0)
            .single()
            .map(|d| d.timestamp())
            .unwrap_or(0);
        let year_start = Local
            .with_ymd_and_hms(local.year(), 1, 1, 0, 0, 0)
            .single()
            .map(|d| d.timestamp())
            .unwrap_or(0);
        let (power_json, cost_hour, cost_day) = self.latest_power();
        json!({
            "recording": true,
            "since": since,
            "price": price,
            "currency": currency,
            "power": power_json,
            "cost_per_hour": cost_hour.map(|v| round4(v * price)),
            "cost_per_day_projected": cost_day.map(|v| (v * price * 24.0 * 100.0).round() / 100.0),
            "today": sum_since(&buckets, today_start, price),
            "month": sum_since(&buckets, month_start, price),
            "year": sum_since(&buckets, year_start, price),
            "total": sum_since(&buckets, 0, price),
        })
    }

    pub fn history(&self, grouping: &str, days: i64, settings: &crate::settings::Settings) -> Result<Value, String> {
        let s = settings.get();
        let price = s["energy_price_per_kwh"].as_f64().unwrap_or(0.0).max(0.0);
        let currency = s["energy_currency"].as_str().unwrap_or("R$").to_string();
        let lo = hour_start(unix_now() - (days as i64) * 86_400);
        let buckets: Vec<Bucket> = self
            .inner
            .lock()
            .unwrap()
            .buckets
            .values()
            .filter(|b| b.h >= lo)
            .cloned()
            .collect();
        let since = buckets.iter().map(|b| b.h).min();
        let points = aggregate(&buckets, grouping, price)?;
        Ok(json!({
            "grouping": grouping,
            "price": price,
            "currency": currency,
            "since": since,
            "points": points,
        }))
    }

    pub fn profile(&self, days: i64, settings: &crate::settings::Settings) -> Value {
        let s = settings.get();
        let price = s["energy_price_per_kwh"].as_f64().unwrap_or(0.0).max(0.0);
        let currency = s["energy_currency"].as_str().unwrap_or("R$").to_string();
        let lo = hour_start(unix_now() - (days as i64) * 86_400);
        let buckets: Vec<Bucket> = self
            .inner
            .lock()
            .unwrap()
            .buckets
            .values()
            .filter(|b| b.h >= lo)
            .cloned()
            .collect();
        let mut out = profile_by_hour(&buckets, price);
        out["currency"] = json!(currency);
        out["days_window"] = json!(days);
        out
    }
}

fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl EnergyRecorder {
    /// Última amostra do amostrador, para o resumo de energia.
    fn latest_power(&self) -> (Option<Value>, Option<f64>, Option<f64>) {
        match self.latest.read().unwrap().clone() {
            Some(sample) => {
                let p = &sample.power;
                (
                    Some(json!({ "w": round1(p.w), "label": p.label, "estimated": p.estimated })),
                    Some(p.w / 1000.0),
                    Some(p.w / 1000.0),
                )
            }
            None => (None, None, None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(h: i64, wh: f64, price: f64) -> Bucket {
        Bucket { h, wh, wmax: 100.0, n: 1, src: "IPMI".into(), price }
    }

    fn ts(y: i32, mo: u32, d: u32, h: u32) -> i64 {
        Local.with_ymd_and_hms(y, mo, d, h, 0, 0).single().unwrap().timestamp()
    }

    #[test]
    fn aggregate_by_day_sums_wh_and_cost() {
        let buckets = vec![
            mk(ts(2026, 12, 1, 10), 100.0, 1.0),
            mk(ts(2026, 12, 1, 11), 50.0, 1.0),
            mk(ts(2026, 12, 2, 9), 200.0, 2.0),
        ];
        let points = aggregate(&buckets, "day", 9.99).unwrap();
        assert_eq!(points.len(), 2);
        assert_eq!(points[0]["kwh"], json!(round4(0.15)));
        assert_eq!(points[0]["cost"], json!(round4(0.15)));
        assert_eq!(points[0]["wmax"], json!(100.0));
        assert_eq!(points[0]["hours"], json!(2));
        // Preço gravado 0 → cai para o preço atual.
        let zeros: Vec<Bucket> = buckets.iter().map(|b| Bucket { price: 0.0, ..b.clone() }).collect();
        let points_now = aggregate(&zeros, "day", 2.0).unwrap();
        assert_eq!(points_now[0]["cost"], json!(round4(0.3)));
        assert_eq!(points_now[1]["cost"], json!(round4(0.4)));
    }

    #[test]
    fn aggregate_by_month_and_year() {
        let buckets = vec![
            mk(ts(2026, 11, 20, 5), 100.0, 1.0),
            mk(ts(2026, 11, 20, 18), 100.0, 1.0),
            mk(ts(2027, 1, 2, 5), 300.0, 1.0),
            mk(ts(2027, 1, 2, 18), 300.0, 1.0),
        ];
        let months = aggregate(&buckets, "month", 1.0).unwrap();
        assert_eq!(months[0]["key"], json!("2026-11"));
        assert_eq!(months[0]["kwh"], json!(round4(0.2)));
        assert_eq!(months[1]["key"], json!("2027-01"));
        let years = aggregate(&buckets, "year", 1.0).unwrap();
        assert_eq!(years.len(), 2);
        assert_eq!(years[0]["key"], json!("2026"));
        assert_eq!(years[1]["key"], json!("2027"));
    }

    #[test]
    fn aggregate_by_week_and_invalid() {
        let buckets = vec![mk(ts(2026, 12, 1, 10), 1000.0, 0.0)];
        let weeks = aggregate(&buckets, "week", 1.0).unwrap();
        assert_eq!(weeks.len(), 1);
        assert!(weeks[0]["key"].as_str().unwrap().starts_with("2026-W"));
        assert!(aggregate(&buckets, "decade", 1.0).is_err());
    }

    #[test]
    fn profile_uses_average_per_active_day_and_peak() {
        let buckets = vec![mk(ts(2026, 12, 1, 14), 100.0, 1.0), mk(ts(2026, 12, 2, 14), 300.0, 1.0)];
        let prof = profile_by_hour(&buckets, 1.0);
        assert_eq!(prof["days"], json!(2));
        let row14 = &prof["rows"][14];
        assert_eq!(row14["kwh_total"], json!(round4(0.4)));
        assert_eq!(row14["kwh_avg"], json!(round4(0.2)));
        assert_eq!(row14["cost_avg"], json!(round4(0.2)));
        assert_eq!(prof["peak"]["hour"], json!(14));
        let empty = profile_by_hour(&[], 1.0);
        assert_eq!(empty["days"], json!(0));
        assert!(empty["peak"].is_null());
    }

    #[test]
    fn hour_start_matches_python() {
        assert_eq!(hour_start(1795428123), 1795428000);
        assert_eq!(hour_start(0), 0);
    }

    #[test]
    fn recorder_integrates_and_persists_across_restart() {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-energy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = std::sync::Arc::new(crate::settings::Settings::load(&dir));
        settings.update(&serde_json::json!({ "energy_price_per_kwh": 0.85 })).unwrap();
        let latest = std::sync::Arc::new(std::sync::RwLock::new(None));

        let rec = EnergyRecorder::new(&dir, latest.clone());
        let base = hour_start(unix_now()) + 100;
        // Amostra base + crédito de 5 s a 150 W médios = 0,2083 Wh.
        rec.integrate(Some((base as f64, Some((100.0, "IPMI".into())))), &settings);
        rec.integrate(Some((base as f64 + 5.0, Some((200.0, "IPMI".into())))), &settings);
        rec.flush(true);
        let total = rec.summary(&settings)["total"]["kwh"].as_f64().unwrap();
        assert_eq!(total, round4((100.0 + 200.0) / 2.0 * 5.0 / 3600.0 / 1000.0));

        // Persistência: nova instância carrega o balde em curso do disco.
        let rec2 = EnergyRecorder::new(&dir, latest.clone());
        assert_eq!(rec2.summary(&settings)["total"]["kwh"].as_f64().unwrap(), total);
        // Preço do balde registrado para o custo.
        let cost = rec2.summary(&settings)["total"]["cost"].as_f64().unwrap();
        assert_eq!(cost, round4(total * 0.85));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recorder_ignores_gaps_and_closes_hour() {
        let dir = std::env::temp_dir().join(format!("cobalt-energy-gap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = std::sync::Arc::new(crate::settings::Settings::load(&dir));
        let rec = EnergyRecorder::new(&dir, std::sync::Arc::new(std::sync::RwLock::new(None)));
        let past = hour_start(unix_now()) - 7200 + 60;
        rec.integrate(Some((past as f64, Some((1000.0, "IPMI".into())))), &settings);
        rec.integrate(Some((past as f64 + 20.0, Some((1000.0, "IPMI".into())))), &settings);
        // Amostra na hora corrente, depois de lacuna: fecha o balde antigo sem creditar.
        let now_h = hour_start(unix_now());
        rec.integrate(Some(((now_h + 10) as f64, Some((500.0, "IPMI".into())))), &settings);
        let lines = std::fs::read_to_string(dir.join("energy_history.jsonl")).unwrap();
        let closed: Bucket = bucket_from(&serde_json::from_str::<Value>(&lines).unwrap()).unwrap();
        assert_eq!(closed.h, past - 60); // início da hora passada
        assert!(closed.wh > 0.0);
        // Lacuna não creditada: nada de balde novo até um par dentro da janela.
        assert!(rec.summary(&settings)["total"]["kwh"].as_f64().unwrap() >= round4(closed.wh / 1000.0));
        rec.integrate(Some(((now_h + 20) as f64, Some((500.0, "IPMI".into())))), &settings);
        rec.integrate(Some(((now_h + 25) as f64, Some((500.0, "IPMI".into())))), &settings);
        assert!(rec.summary(&settings)["today"]["kwh"].as_f64().unwrap() > 0.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recorder_prunes_retention() {
        let dir = std::env::temp_dir().join(format!("cobalt-energy-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = std::sync::Arc::new(crate::settings::Settings::load(&dir));
        let rec = EnergyRecorder::new(&dir, std::sync::Arc::new(std::sync::RwLock::new(None)));
        let old = hour_start(unix_now()) - (RETENTION_DAYS as i64 + 1) * 86_400;
        let recent = hour_start(unix_now()) - 3600;
        {
            let mut inner = rec.inner.lock().unwrap();
            inner.buckets.insert(old, Bucket { h: old, wh: 1.0, wmax: 1.0, n: 1, src: String::new(), price: 1.0 });
            inner.buckets.insert(recent, Bucket { h: recent, wh: 2.0, wmax: 2.0, n: 1, src: String::new(), price: 1.0 });
            rec.close_current(&mut inner); // fechamento dispara a poda
        }
        assert!(!rec.summary(&settings)["total"].is_null());
        let text = std::fs::read_to_string(dir.join("energy_history.jsonl")).unwrap();
        assert!(!text.contains(&old.to_string()));
        assert!(text.contains(&recent.to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summary_costs_use_bucket_price_first() {
        // Balde antigo com preço 1,00 e atual com preço atual 2,00.
        let b1 = mk(ts(2026, 11, 20, 5), 100.0, 1.0);
        let b2 = mk(ts(2026, 11, 20, 6), 100.0, 0.0);
        let pts = aggregate(&[b1, b2], "day", 2.0).unwrap();
        // custo = 0,1 kWh × 1,00 + 0,1 kWh × 2,00 = 0,3
        assert_eq!(pts[0]["cost"], json!(round4(0.3)));
    }
}
