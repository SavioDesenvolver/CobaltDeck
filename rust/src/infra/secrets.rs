//! Segredos de conexões do Data Center, cifrados em repouso.
//!
//! A chave do Master fica em `DATA_DIR/infrastructure.key` (0600), fora do
//! `infrastructure.json`. Credenciais de Docker/Proxmox/IPMI/Redfish são
//! guardadas apenas cifradas com ChaCha20-Poly1305 e nunca são devolvidas pela
//! API pública.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use rand::RngCore;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub const KEY_FILE: &str = "infrastructure.key";

pub fn key_path(data_dir: &Path) -> PathBuf {
    data_dir.join(KEY_FILE)
}

pub fn load_or_create_key(data_dir: &Path) -> Result<[u8; 32], String> {
    let path = key_path(data_dir);
    if path.exists() {
        let key = read_key(&path)?;
        // Reforça 0600 se o arquivo tiver sido criado/copiado com outro modo.
        let _ = harden(&path);
        return Ok(key);
    }
    fs::create_dir_all(data_dir)
        .map_err(|exc| format!("não foi possível criar {}: {exc}", data_dir.display()))?;
    let mut key = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut key);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    match options.open(&path) {
        Ok(mut file) => {
            file.write_all(&key)
                .and_then(|_| file.sync_all())
                .map_err(|exc| format!("não foi possível gravar {}: {exc}", path.display()))?;
            Ok(key)
        }
        Err(exc) if exc.kind() == std::io::ErrorKind::AlreadyExists => read_key(&path),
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
    bytes
        .try_into()
        .map_err(|_| format!("chave {} inválida: esperados 32 bytes, encontrados {len}", path.display()))
}

pub fn encrypt(key: &[u8; 32], plaintext: &str) -> Result<String, String> {
    if plaintext.is_empty() {
        return Ok(String::new());
    }
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let encrypted = cipher
        .encrypt(Nonce::from_slice(&nonce), plaintext.as_bytes())
        .map_err(|_| "não foi possível cifrar o segredo".to_string())?;
    let mut blob = nonce.to_vec();
    blob.extend(encrypted);
    Ok(base64::engine::general_purpose::STANDARD.encode(blob))
}

pub fn decrypt(key: &[u8; 32], encoded: &str) -> Result<String, String> {
    if encoded.is_empty() {
        return Ok(String::new());
    }
    let blob = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| "segredo cifrado inválido".to_string())?;
    if blob.len() < 13 {
        return Err("segredo cifrado inválido".into());
    }
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let plain = cipher
        .decrypt(Nonce::from_slice(&blob[..12]), &blob[12..])
        .map_err(|_| "não foi possível decifrar o segredo; reconfigure a credencial".to_string())?;
    String::from_utf8(plain).map_err(|_| "segredo decifrado inválido".into())
}

#[cfg(unix)]
pub fn harden(path: &Path) -> Result<(), String> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|exc| format!("não foi possível proteger {}: {exc}", path.display()))
}

#[cfg(not(unix))]
pub fn harden(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cifra_roundtrip_e_nao_vaza_texto() {
        let key = [9u8; 32];
        let encrypted = encrypt(&key, "senha-super-secreta").unwrap();
        assert!(!encrypted.contains("senha-super-secreta"));
        assert_eq!(decrypt(&key, &encrypted).unwrap(), "senha-super-secreta");
        assert!(decrypt(&[8u8; 32], &encrypted).is_err());
        assert_eq!(encrypt(&key, "").unwrap(), "");
        assert_eq!(decrypt(&key, "").unwrap(), "");
    }

    #[test]
    fn chave_fica_em_arquivo_separado_com_0600() {
        let dir = std::env::temp_dir().join(format!(
            "cobaltdeck-infra-secret-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let key = load_or_create_key(&dir).unwrap();
        assert_eq!(load_or_create_key(&dir).unwrap(), key);
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(key_path(&dir)).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = fs::remove_dir_all(dir);
    }
}
