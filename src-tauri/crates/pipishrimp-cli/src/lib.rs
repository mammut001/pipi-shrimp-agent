//! Client side of the pipishrimp CLI: protocol client, headless runner, TUI.

pub mod client;
pub mod cmds;
pub mod demo;
pub mod headless;
pub mod launcher;
pub mod model_hint;
pub mod onboarding;
pub mod plugin_cmds;
pub mod orchestrator;
pub mod session;
#[cfg(test)]
pub mod mock;
pub mod tui;

pub use model_hint::model_error_hint;
