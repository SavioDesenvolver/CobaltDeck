//! Código compartilhado pelo binário opcional `cobaltdeck-agent`.
//!
//! O servidor principal continua declarando seus módulos em `main.rs`; esta
//! biblioteca expõe apenas código novo do Data Center Mode, sem reestruturar o
//! crate nem alterar os contratos existentes.

pub mod agent;
#[path = "infra/protocol.rs"]
pub mod agent_protocol;
#[path = "infra/docker.rs"]
pub mod docker;
