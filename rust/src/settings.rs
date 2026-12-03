//! Configurações persistentes e preferências por usuário (`app/config.py`).
//!
//! Mesmos arquivos e mesmas regras do backend Python: `settings.json` com
//! limites por campo e `users.json` com a cor principal por usuário.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};

/// Mesmos padrões do `app/config.py`.
pub fn defaults() -> serde_json::Map<String, Value> {
    serde_json::from_str::<Value>(
        r#"{
        "power_idle_w": 15.0,
        "power_max_w": 65.0,
        "resolve_dns": true,
        "beta_media_drives": false,
        "energy_price_per_kwh": 0.0,
        "energy_currency": "R$"
    }"#,
    )
    .unwrap()
    .as_object()
    .expect("defaults é um objeto")
    .clone()
}

const LIMITS: [(&str, f64, f64); 3] = [
    ("power_idle_w", 0.0, 5000.0),
    ("power_max_w", 1.0, 10000.0),
    ("energy_price_per_kwh", 0.0, 100000.0),
];

fn valid_currency(s: &str) -> bool {
    let n = s.chars().count();
    (1..=6).contains(&n)
        && !s
            .chars()
            .any(|c| matches!(c, '<' | '>' | '{' | '}' | '"' | '\'' | '&' | '\\'))
}

pub struct Settings {
    path: PathBuf,
    data: Mutex<serde_json::Map<String, Value>>,
}

impl Settings {
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("settings.json");
        let defaults = defaults();
        let mut data = defaults.clone();
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
                for (k, default) in &defaults {
                    if let Some(v) = map.get(k) {
                        if same_kind(v, default) {
                            data.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
        }
        Self { path, data: Mutex::new(data) }
    }

    pub fn get(&self) -> serde_json::Map<String, Value> {
        self.data.lock().unwrap().clone()
    }

    /// Aplica um patch validado (mesmas regras do Python) e grava atomicamente.
    pub fn update(&self, patch: &Value) -> Result<serde_json::Map<String, Value>, String> {
        let mut clean: serde_json::Map<String, Value> = serde_json::Map::new();
        let patch_obj = patch.as_object().ok_or_else(|| "corpo inválido".to_string())?;
        let defaults = defaults();
        for (key, value) in patch_obj {
            let Some(default) = defaults.get(key) else { continue };
            if default.is_boolean() {
                if !value.is_boolean() {
                    return Err(format!("{key}: esperado verdadeiro ou falso"));
                }
                clean.insert(key.clone(), value.clone());
            } else if default.is_string() {
                let Some(s) = value.as_str() else {
                    return Err(format!("{key}: esperado um texto"));
                };
                let s = s.trim();
                if !valid_currency(s) {
                    return Err(format!("{key}: use um símbolo curto (até 6 caracteres), ex.: R$, $, €"));
                }
                clean.insert(key.clone(), Value::String(s.to_string()));
            } else {
                let Some(n) = value.as_f64() else {
                    return Err(format!("{key}: esperado um número"));
                };
                let (low, high) = LIMITS.iter().find(|(k, _, _)| k == key).map(|(_, l, h)| (*l, *h)).unwrap();
                if !(low..=high).contains(&n) {
                    return Err(format!("{key}: use um valor entre {low} e {high}"));
                }
                clean.insert(key.clone(), json!(n));
            }
        }
        let mut data = self.data.lock().unwrap();
        for (k, v) in clean {
            data.insert(k, v);
        }
        if data["power_max_w"].as_f64() < data["power_idle_w"].as_f64() {
            return Err("power_max_w: não pode ser menor que power_idle_w".into());
        }
        if let Err(exc) = atomic_write_json(&self.path, &Value::Object(data.clone())) {
            eprintln!("aviso: não foi possível salvar as configurações: {exc}");
        }
        Ok(data.clone())
    }
}

const HEX_COLOR_MAX: usize = 7;

pub struct UserPrefs {
    path: PathBuf,
    data: Mutex<HashMap<String, serde_json::Map<String, Value>>>,
}

impl UserPrefs {
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("users.json");
        let mut data = HashMap::new();
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
                for (k, v) in map {
                    if let Some(obj) = v.as_object() {
                        data.insert(k, obj.clone());
                    }
                }
            }
        }
        Self { path, data: Mutex::new(data) }
    }

    pub fn get(&self, user: &str) -> Value {
        let data = self.data.lock().unwrap();
        let accent = data
            .get(user)
            .and_then(|e| e.get("accent"))
            .and_then(|a| a.as_str())
            .filter(|a| valid_hex_color(a));
        json!({ "accent": accent })
    }

    pub fn set_accent(&self, user: &str, accent: Option<&str>) -> Result<Value, String> {
        if let Some(a) = accent {
            if !valid_hex_color(a) {
                return Err("accent: use uma cor no formato #rrggbb".into());
            }
        }
        let mut data = self.data.lock().unwrap();
        match accent {
            None => {
                if let Some(entry) = data.get_mut(user) {
                    entry.remove("accent");
                    if entry.is_empty() {
                        data.remove(user);
                    }
                }
            }
            Some(a) => {
                data.entry(user.to_string()).or_default().insert(
                    "accent".into(),
                    Value::String(a.to_lowercase()),
                );
            }
        }
        let out: serde_json::Map<String, Value> = data
            .iter()
            .map(|(k, v)| (k.clone(), Value::Object(v.clone())))
            .collect();
        if let Err(exc) = atomic_write_json(&self.path, &Value::Object(out)) {
            eprintln!("aviso: não foi possível salvar as preferências: {exc}");
        }
        Ok(self.get(user))
    }
}

fn valid_hex_color(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == HEX_COLOR_MAX
        && bytes[0] == b'#'
        && bytes[1..].iter().all(|b| b.is_ascii_hexdigit())
}

fn same_kind(v: &Value, default: &Value) -> bool {
    (v.is_boolean() && default.is_boolean())
        || (v.is_string() && default.is_string())
        || (v.is_number() && default.is_number())
}

pub fn atomic_write_json(path: &Path, value: &Value) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, serde_json::to_string_pretty(value).unwrap())?;
    fs::rename(&tmp, path)
}
