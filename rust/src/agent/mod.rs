//! Agent opcional de monitoramento por push HTTPS.

mod client;
mod collector;
mod exec;
mod secret;

pub use client::{help_text, run, Options};
