//! Client side of the pipishrimp CLI: protocol client, headless runner, TUI.

pub mod client;
pub mod cmds;
pub mod headless;
pub mod launcher;
pub mod onboarding;
pub mod session;
#[cfg(test)]
pub mod mock;
pub mod tui;
