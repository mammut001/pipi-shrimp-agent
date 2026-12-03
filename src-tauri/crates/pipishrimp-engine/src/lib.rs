//! Tauri-independent infrastructure extracted from the desktop app so the
//! `pipishrimp` CLI can use it without linking Tauri.
//! See docs/design/cli-core-split.md (section 12).
#![allow(
    clippy::too_many_arguments,
    clippy::field_reassign_with_default,
    dead_code
)]

pub mod browser;
pub mod claude;
pub mod code_exec;
pub mod database;
pub mod errors;
pub mod events;
pub mod file_ops;
pub mod mcp;
pub mod models;
pub mod path_security;
#[cfg(test)]
mod path_security_test;
pub mod pricing;
pub mod providers;
pub mod services;
pub mod tools;
pub mod utils;
