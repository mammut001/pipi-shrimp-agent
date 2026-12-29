//! Client side of the pipishrimp CLI: protocol client, headless runner, TUI.

pub mod agents;
pub mod client;
pub mod cmds;
pub mod cost;
pub mod demo;
pub mod goal;
pub mod headless;
pub mod launcher;
pub mod mcp_add;
#[cfg(test)]
pub mod mock;
pub mod model_hint;
pub mod onboarding;
pub mod orchestrator;
pub mod plugin_cmds;
pub mod plugin_mcp_cmds;
pub mod plugin_net;
pub mod plugin_trust;
pub mod relay;
pub mod relay_clean;
pub mod relay_defaults;
pub mod relay_detach;
pub mod relay_log;
pub mod relay_remote;
pub mod relay_status;
pub mod relay_wait;
pub mod research;
pub mod serve_config;
pub mod session;
pub mod skill_cmd;
pub mod stdin_ctx;
pub mod tui;
pub mod update_check;

pub use model_hint::{error_hint, model_error_hint};
