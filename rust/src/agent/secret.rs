//! Segredo do Agent cifrado em repouso.
//!
//! O token permanente não fica em texto puro no JSON. A chave de 32 bytes fica
//! em arquivo separado (0600), fora do arquivo de configuração, e o token usa
//! ChaCha20-Poly1305 com nonce aleatório por gravação.

use std::fs;
use std::io::Write;
use std::path::Path;

use base64::Engine as _;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use rand::RngCore;
use serde_json::Value;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub fn load_or_create_key(path: &Path) -> Result<[u8; 32], String> {
    if path.exists() {
        return read_key(path);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|exc| format!("não foi possível criar {}: {exc}", parent.display()))?;
    }
    let mut key = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut key);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    match options.open(path) {
        Ok(mut file) => {
            file.write_all(&key)
                .and_then(|_| file.sync_all())
                .map_err(|exc| {
                    format!("não foi possível gravar a chave {}: {exc}", path.display())
                })?;
            Ok(key)
        }
        // Outra instância pode ter criado a chave entre a checagem e o create.
        Err(exc) if exc.kind() == std::io::ErrorKind::AlreadyExists => read_key(path),
        Err(exc) => Err(format!(
            "não foi possível criar a chave {}: {exc}",
            path.display()
        )),
    }
}

fn read_key(path: &Path) -> Result<[u8; 32], String> {
    let bytes = fs::read(path)
        .map_err(|exc| format!("não foi possível ler a chave {}: {exc}", path.display()))?;
    let len = bytes.len();
    let key: [u8; 32] = bytes.try_into().map_err(|_| {
        format!(
            "chave {} inválida: esperados 32 bytes, encontrados {len}",
            path.display()
        )
    })?;
    Ok(key)
}

pub fn encrypt_token(key: &[u8; 32], token: &str) -> Result<String, String> {
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let encrypted = cipher
        .encrypt(Nonce::from_slice(&nonce), token.as_bytes())
        .map_err(|_| "não foi possível cifrar o token do Agent".to_string())?;
    let mut blob = nonce.to_vec();
    blob.extend(encrypted);
    Ok(base64::engine::general_purpose::STANDARD.encode(blob))
}

pub fn decrypt_token(key: &[u8; 32], encoded: &str) -> Result<String, String> {
    let blob = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| "token cifrado do Agent inválido".to_string())?;
    if blob.len() < 13 {
        return Err("token cifrado do Agent inválido".into());
    }
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let plain = cipher
        .decrypt(Nonce::from_slice(&blob[..12]), &blob[12..])
        .map_err(|_| "não foi possível decifrar o token; refaça o enrollment".to_string())?;
    String::from_utf8(plain).map_err(|_| "token decifrado inválido".into())
}

/// JSON de configuração em 0600, com rename atômico como os demais arquivos do
/// projeto. Mesmo cifrado, o token não precisa ser legível por outros usuários.
pub fn write_json_0600(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|exc| format!("não foi possível criar {}: {exc}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(&tmp)
        .map_err(|exc| format!("não foi possível gravar {}: {exc}", tmp.display()))?;
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|exc| format!("não foi possível proteger {}: {exc}", tmp.display()))?;
    let bytes = serde_json::to_vec_pretty(value).map_err(|exc| exc.to_string())?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|exc| format!("não foi possível gravar {}: {exc}", tmp.display()))?;
    fs::rename(&tmp, path)
        .map_err(|exc| format!("não foi possível salvar {}: {exc}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_cifrado_roundtrip_e_chave_errada_falha() {
        let key = [7u8; 32];
        let encrypted = encrypt_token(&key, "cda_segredo_de_teste").unwrap();
        assert!(!encrypted.contains("cda_segredo_de_teste"));
        assert_eq!(
            decrypt_token(&key, &encrypted).unwrap(),
            "cda_segredo_de_teste"
        );
        assert!(decrypt_token(&[8u8; 32], &encrypted).is_err());
    }

    #[test]
    fn chave_e_configuracao_usam_arquivos_separados_e_protegidos() {
        let dir =
            std::env::temp_dir().join(format!("cobaltdeck-agent-secret-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let key_path = dir.join("etc/agent.key");
        let key = load_or_create_key(&key_path).unwrap();
        assert_eq!(load_or_create_key(&key_path).unwrap(), key);
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let config = dir.join("data/agent.json");
        let encrypted = encrypt_token(&key, "cda_nao_aparece_no_json").unwrap();
        write_json_0600(
            &config,
            &serde_json::json!({ "agent_token_ciphertext": encrypted }),
        )
        .unwrap();
        let raw = fs::read_to_string(&config).unwrap();
        assert!(!raw.contains("cda_nao_aparece_no_json"));
        let _ = fs::remove_dir_all(dir);
    }
}
