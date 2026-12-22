//! Data Center Mode opcional (multi-Node).
//!
//! A Fase 1 entrega configuração OFF por padrão, persistência separada, Node
//! local e CRUD de Nodes. As rotas são extras Rust-only e não participam da
//! paridade com o backend Python.

pub mod docker;
pub mod export;
pub mod libvirt;
pub mod model;
pub mod power;
pub mod protocol;
pub mod provision;
pub mod proxmox;
pub mod routes;
pub mod secrets;
mod store;

pub use store::Infrastructure;
