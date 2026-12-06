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

fn main() {
    let sha = git(&["rev-parse", "HEAD"]).unwrap_or_else(|| "desconhecido".into());
    let branch = git(&["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_else(|| "desconhecido".into());
    println!("cargo:rustc-env=PANEL_GIT_SHA={sha}");
    println!("cargo:rustc-env=PANEL_GIT_BRANCH={branch}");
    println!("cargo:rerun-if-changed=../.git/HEAD");
    println!("cargo:rerun-if-changed=../.git/refs");
    println!("cargo:rerun-if-changed=build.rs");
}
