//! Tauri-independent infrastructure extracted from the desktop app so the
//! `pipishrimp` CLI can use it without linking Tauri.
//! See docs/design/cli-core-split.md (section 12).
#![allow(
    clippy::too_many_arguments,
    clippy::field_reassign_with_default,
    dead_code
)]

/// True when informational engine logging is suppressed: `PIPISHRIMP_QUIET=1`
/// (set by the CLI at process start) unless `PIPISHRIMP_VERBOSE=1` overrides.
/// The desktop app sets neither, so its behaviour is unchanged.
pub fn log_quiet() -> bool {
    let on = |k: &str| {
        std::env::var(k)
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    };
    on("PIPISHRIMP_QUIET") && !on("PIPISHRIMP_VERBOSE")
}

/// `eprintln!` for informational startup/diagnostic lines; silent in quiet mode.
#[macro_export]
macro_rules! engine_log {
    ($($arg:tt)*) => {
        if !$crate::log_quiet() {
            eprintln!($($arg)*);
        }
    };
}

#[cfg(feature = "browser")]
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
pub mod pricing;
pub mod providers;
pub mod services;
pub mod tools;
pub mod utils;
