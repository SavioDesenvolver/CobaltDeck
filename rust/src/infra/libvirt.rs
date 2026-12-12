//! Conector libvirt/QEMU-KVM via `virsh`, sem shell e com argumentos fixos.
//!
//! O URI é restrito a uma lista curta; nomes de domínio são validados e
//! passados como argumentos separados. Nenhum texto do usuário vira comando.

use std::time::Duration;

use serde_json::{json, Value};
use tokio::process::Command;

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const ALLOWED_URIS: [&str; 4] = ["qemu:///system", "qemu:///session", "lxc:///", "xen:///"];

pub fn validate_uri(uri: &str) -> Result<&str, String> {
    let uri = uri.trim();
    if ALLOWED_URIS.contains(&uri) {
        Ok(uri)
    } else {
        Err("URI libvirt não permitida.".into())
    }
}

pub fn validate_domain(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty()
        || name.len() > 128
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        || name == "."
        || name == ".."
    {
        return Err("nome de domínio libvirt inválido.".into());
    }
    Ok(name)
}

async fn run(uri: &str, args: &[&str]) -> Result<String, String> {
    let uri = validate_uri(uri)?;
    let mut command = Command::new("virsh");
    command.arg("-c").arg(uri).args(args);
    let output = tokio::time::timeout(TIMEOUT, command.output())
        .await
        .map_err(|_| "timeout ao executar virsh.".to_string())?
        .map_err(|exc| {
            if exc.kind() == std::io::ErrorKind::NotFound {
                "libvirt indisponível: o binário virsh não foi encontrado.".to_string()
            } else {
                format!("não foi possível executar virsh: {exc}")
            }
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    if stdout.len() + stderr.len() > MAX_OUTPUT_BYTES {
        return Err("saída do virsh excede 1 MiB.".into());
    }
    if !output.status.success() {
        return Err(format!(
            "virsh falhou: {}",
            stderr.trim().chars().take(300).collect::<String>()
        ));
    }
    Ok(stdout)
}

pub fn parse_domain_list(output: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut in_table = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("---") {
            in_table = true;
            continue;
        }
        if !in_table || trimmed.is_empty() {
            continue;
        }
        let columns: Vec<&str> = trimmed.split_whitespace().collect();
        if columns.len() < 2 {
            continue;
        }
        // Formato: [Id] Name State... (Id = "-" quando desligado).
        let (id, name, state) = if columns[0] == "-" {
            (None, columns[1], columns[2..].join(" "))
        } else {
            (Some(columns[0]), columns[1], columns[2..].join(" "))
        };
        if name.is_empty() || name.len() > 128 {
            continue;
        }
        out.push(json!({
            "id": format!("vm:libvirt:{name}"),
            "external_id": name,
            "name": name,
            "kind": "vm",
            "node": "libvirt",
            "status": state,
            "libvirt_id": id,
            "cpu_pct": null,
            "mem_used": null,
            "mem_total": null,
            "disk_used": null,
            "disk_total": null,
            "uptime_secs": null,
            "console": super::proxmox::console_unavailable(),
        }));
    }
    out.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    out
}

pub async fn list_domains(uri: &str) -> Result<Vec<Value>, String> {
    let output = run(uri, &["list", "--all"]).await?;
    Ok(parse_domain_list(&output))
}

pub async fn storage(uri: &str) -> Result<Value, String> {
    let pools = run(uri, &["pool-list", "--all", "--details"])
        .await
        .unwrap_or_default();
    let volumes = run(uri, &["vol-list", "--pool", "default"])
        .await
        .unwrap_or_default();
    Ok(json!({
        "pools": pools.lines().filter(|line| !line.trim().is_empty() && !line.trim().starts_with("---") && !line.trim().starts_with("Name")).take(128).map(str::to_string).collect::<Vec<_>>(),
        "volumes": volumes.lines().filter(|line| !line.trim().is_empty() && !line.trim().starts_with("---") && !line.trim().starts_with("Name")).take(128).map(str::to_string).collect::<Vec<_>>(),
    }))
}

pub async fn lifecycle(uri: &str, name: &str, action: &str) -> Result<(), String> {
    let name = validate_domain(name)?;
    if !matches!(action, "start" | "shutdown" | "reboot" | "destroy") {
        return Err("operação libvirt não permitida.".into());
    }
    run(uri, &[action, name]).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valida_uri_e_nome() {
        assert!(validate_uri("qemu:///system").is_ok());
        assert!(validate_uri("qemu+ssh://host/system").is_err());
        assert!(validate_domain("debian-12").is_ok());
        assert!(validate_domain("a b").is_err());
        assert!(validate_domain("../x").is_err());
    }

    #[test]
    fn parseia_lista_de_dominios() {
        let output = " Id   Name      State\n-------------------------------\n 1    web       running\n -    db        shut off\n";
        let items = parse_domain_list(output);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["name"], json!("db"));
        assert_eq!(items[1]["name"], json!("web"));
        assert_eq!(items[1]["libvirt_id"], json!("1"));
        assert_eq!(items[1]["status"], json!("running"));
    }

    #[tokio::test]
    async fn recusa_acao_de_ciclo_de_vida_fora_da_lista() {
        let error = lifecycle("qemu:///system", "web", "suspend")
            .await
            .unwrap_err();
        assert!(error.contains("não permitida"));
        let error = lifecycle("qemu:///system", "../web", "start")
            .await
            .unwrap_err();
        assert!(error.contains("inválido"));
    }
}
