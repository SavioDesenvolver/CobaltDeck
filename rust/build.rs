//! Captura metadados do git em tempo de compilação (SHA e branch do HEAD).
//!
//! O atualizador embutido compara esses valores com o repositório do GitHub
//! para saber se há uma versão mais nova. Em builds de tarball (sem .git)
//! os valores viram "desconhecido" e a comparação cai para releases/tags.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Variável de ambiente não vazia (o updater do modo fonte define SHA/branch
/// ao compilar um tarball sem `.git`, para o ciclo seguinte continuar válido).
fn env_override(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn main() {
    let sha = env_override("PANEL_GIT_SHA")
        .or_else(|| git(&["rev-parse", "HEAD"]))
        .unwrap_or_else(|| "desconhecido".into());
    let branch = env_override("PANEL_GIT_BRANCH")
        .or_else(|| git(&["rev-parse", "--abbrev-ref", "HEAD"]))
        .unwrap_or_else(|| "desconhecido".into());
    // Releases definem PANEL_BUILD_VERSION com a tag publicada (ex.: v2.1.0):
    // assim o binário novo sabe que JÁ É aquela versão e não se auto-atualiza
    // em loop. Builds locais caem na versão do Cargo.toml.
    let version = std::env::var("PANEL_BUILD_VERSION")
        .ok()
        .map(|v| v.trim().trim_start_matches('v').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into()));
    println!("cargo:rustc-env=PANEL_GIT_SHA={sha}");
    println!("cargo:rustc-env=PANEL_GIT_BRANCH={branch}");
    println!("cargo:rustc-env=PANEL_BUILD_VERSION={version}");
    println!("cargo:rerun-if-env-changed=PANEL_BUILD_VERSION");
    println!("cargo:rerun-if-env-changed=PANEL_GIT_SHA");
    println!("cargo:rerun-if-env-changed=PANEL_GIT_BRANCH");
    println!("cargo:rerun-if-changed=../.git/HEAD");
    println!("cargo:rerun-if-changed=../.git/refs");
    println!("cargo:rerun-if-changed=build.rs");
}
