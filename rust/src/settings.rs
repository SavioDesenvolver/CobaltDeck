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
        // Valida sobre uma cópia mesclada: patch que falha não altera o estado
        // (mesma semântica do Python, que só comita após todas as checagens).
        let mut merged = data.clone();
        for (k, v) in clean {
            merged.insert(k, v);
        }
        if merged["power_max_w"].as_f64() < merged["power_idle_w"].as_f64() {
            return Err("power_max_w: não pode ser menor que power_idle_w".into());
        }
        if let Err(exc) = atomic_write_json(&self.path, &Value::Object(merged.clone())) {
            eprintln!("aviso: não foi possível salvar as configurações: {exc}");
        }
        *data = merged;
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
        // Resulta já sob o lock (get() não pode ser chamado com o lock preso).
        let accent_now = data
            .get(user)
            .and_then(|e| e.get("accent"))
            .and_then(|a| a.as_str())
            .filter(|a| valid_hex_color(a));
        let result = json!({ "accent": accent_now });
        let out: serde_json::Map<String, Value> = data
            .iter()
            .map(|(k, v)| (k.clone(), Value::Object(v.clone())))
            .collect();
        drop(data);
        if let Err(exc) = atomic_write_json(&self.path, &Value::Object(out)) {
            eprintln!("aviso: não foi possível salvar as preferências: {exc}");
        }
        Ok(result)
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cobaltdeck-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn settings_defaults_and_persistence() {
        let dir = temp_dir("settings");
        let s = Settings::load(&dir);
        assert_eq!(s.get()["power_idle_w"], json!(15.0));
        assert_eq!(s.get()["energy_currency"], json!("R$"));
        // Atualiza e recarrega em nova instância.
        s.update(&json!({ "energy_price_per_kwh": 0.62 })).unwrap();
        let s2 = Settings::load(&dir);
        assert_eq!(s2.get()["energy_price_per_kwh"], json!(0.62));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_validation_matches_python_messages() {
        let dir = temp_dir("settings-val");
        let s = Settings::load(&dir);
        // Fora dos limites
        assert_eq!(
            s.update(&json!({ "energy_price_per_kwh": -1.0 })).unwrap_err(),
            "energy_price_per_kwh: use um valor entre 0 e 100000"
        );
        // Booleano com número
        assert_eq!(
            s.update(&json!({ "resolve_dns": 1 })).unwrap_err(),
            "resolve_dns: esperado verdadeiro ou falso"
        );
        // Moeda inválida
        assert_eq!(
            s.update(&json!({ "energy_currency": "<script>" })).unwrap_err(),
            "energy_currency: use um símbolo curto (até 6 caracteres), ex.: R$, $, €"
        );
        assert!(s.update(&json!({ "energy_currency": "US$" })).is_ok());
        // power_max < power_idle
        assert_eq!(
            s.update(&json!({ "power_idle_w": 90.0 })).unwrap_err(),
            "power_max_w: não pode ser menor que power_idle_w"
        );
        // Chave desconhecida é ignorada, sem erro
        assert!(s.update(&json!({ "chave_inexistente": 1 })).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_load_ignores_wrong_types() {
        let dir = temp_dir("settings-types");
        fs::write(
            dir.join("settings.json"),
            r#"{"power_idle_w": "quebra", "resolve_dns": true, "hack": 1}"#,
        )
        .unwrap();
        let s = Settings::load(&dir);
        assert_eq!(s.get()["power_idle_w"], json!(15.0)); // tipo errado → padrão
        assert_eq!(s.get()["resolve_dns"], json!(true));
        assert!(s.get().get("hack").is_none()); // desconhecida nunca entra
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_prefs_accent_roundtrip() {
        let dir = temp_dir("prefs");
        let p = UserPrefs::load(&dir);
        assert_eq!(p.get("savio"), json!({ "accent": null }));
        p.set_accent("savio", Some("#4AA8FF")).unwrap();
        // Salvo em minúsculas e persistido em nova instância.
        assert_eq!(p.get("savio"), json!({ "accent": "#4aa8ff" }));
        let p2 = UserPrefs::load(&dir);
        assert_eq!(p2.get("savio"), json!({ "accent": "#4aa8ff" }));
        // Inválida → erro com a mesma mensagem do Python
        assert_eq!(
            p2.set_accent("savio", Some("azul")).unwrap_err(),
            "accent: use uma cor no formato #rrggbb"
        );
        // null remove e limpa a entrada vazia
        p2.set_accent("savio", None).unwrap();
        assert_eq!(p2.get("savio"), json!({ "accent": null }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn valid_hex_color_rules() {
        assert!(valid_hex_color("#4aa8ff"));
        assert!(valid_hex_color("#FFFFFF"));
        assert!(!valid_hex_color("4aa8ff"));
        assert!(!valid_hex_color("#4a8"));
        assert!(!valid_hex_color("#4aa8ffg"));
    }
}
