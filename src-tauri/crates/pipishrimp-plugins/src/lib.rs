//! Plugin system: package format, install/state, loader of installed plugins, skills and
//! slash-command prompt templates (phase 1); registry index client, download, safe extraction,
//! updates, packing and suggestions (phase 2). See `docs/design/plugins.md`.
//!
//! Nothing here executes plugin code: skills and commands are prompt text only.

pub mod client;
pub mod extract;
pub mod fetch;
pub mod frontmatter;
pub mod index;
pub mod install;
pub mod manifest;
pub mod pack;
pub mod package;
pub mod registry;
pub mod registry_install;
pub mod state;
pub mod suggest;
pub mod template;

pub use install::{
    install, remove, set_enabled, Consent, InstallExtra, InstallOptions, InstallReport,
};
pub use manifest::{Manifest, PROTOCOL_VERSION};
pub use registry::{
    inspect_all, ExpandedCommand, LoadOptions, PluginCommand, PluginRegistry, PluginSkill,
    PluginStatus, Problem, ProblemKind, SkillBody,
};
pub use state::Paths;

/// Env var that disables all plugins for a run (`1`, `true`, `yes`, `on`).
pub const DISABLE_ENV: &str = "PIPISHRIMP_NO_PLUGINS";

/// Hard limits (also documented in docs/cli-plugins.md).
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
pub const MAX_PROMPT_FILE_BYTES: u64 = 256 * 1024;
pub const MAX_PACKAGE_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_PACKAGE_FILES: usize = 200;

/// True for `1`, `true`, `yes`, `on` (case-insensitive).
pub fn truthy(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}
