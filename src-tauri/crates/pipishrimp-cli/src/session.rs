//! Shared connect sequence for TUI and headless clients.

use pipishrimp_protocol::{ClientKind, SessionCreateParams};
use pipishrimp_runtime::context_files::{
    build_system_prompt, disabled_by_env, discover, notice_lines, DiscoverOptions, Discovery,
    DISABLE_ENV,
};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

static CONTEXT_DISABLED: AtomicBool = AtomicBool::new(false);

/// `--no-context-files` (set once by `main`).
pub fn set_context_files_disabled(v: bool) {
    CONTEXT_DISABLED.store(v, Ordering::Relaxed);
}

/// Project context (AGENTS.md / CLAUDE.md) for one client: discovered at
/// start, re-discovered before every turn so edits take effect.
#[derive(Default)]
pub struct ContextLoader {
    opts: Option<DiscoverOptions>,
    found: Discovery,
    /// Enabled plugins (skills, commands). Loaded once at start; independent of
    /// `--no-context-files`, controlled by `--no-plugins` / `PIPISHRIMP_NO_PLUGINS`.
    plugins: pipishrimp_plugins::PluginRegistry,
}

impl ContextLoader {
    /// Process environment; disabled by the flag or `PIPISHRIMP_NO_CONTEXT_FILES`.
    pub fn from_process() -> Self {
        let off = CONTEXT_DISABLED.load(Ordering::Relaxed)
            || disabled_by_env(std::env::var(DISABLE_ENV).ok().as_deref());
        let cwd = std::env::current_dir().ok();
        let mut me = match (off, cwd) {
            (false, Some(cwd)) => Self::with_options(DiscoverOptions::from_env(cwd)),
            _ => Self::default(),
        };
        me.plugins = crate::plugin_cmds::load_registry();
        me
    }

    /// Plugin skills and slash commands for this client (see `PluginRegistry::expand_command`).
    pub fn plugins(&self) -> &pipishrimp_plugins::PluginRegistry {
        &self.plugins
    }

    /// Re-read the installed plugins from disk (after an install made from inside the TUI), so new
    /// commands and skills work without a restart. The next `system_prompt()` includes the new
    /// skills block.
    pub fn reload_plugins(&mut self) {
        self.plugins = crate::plugin_cmds::load_registry();
    }

    /// Replace the plugin registry (tests, or after a reload).
    pub fn set_plugins(&mut self, plugins: pipishrimp_plugins::PluginRegistry) {
        self.plugins = plugins;
    }

    pub fn with_options(opts: DiscoverOptions) -> Self {
        let found = discover(&opts);
        Self {
            opts: Some(opts),
            found,
            plugins: Default::default(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.opts.is_some()
    }

    pub fn discovery(&self) -> &Discovery {
        &self.found
    }

    /// Re-discover. Returns true when anything changed.
    pub fn refresh(&mut self) -> bool {
        let Some(o) = &self.opts else { return false };
        let now = discover(o);
        let changed = !now.same_as(&self.found);
        self.found = now;
        changed
    }

    /// One `context: ./AGENTS.md (1.2 KiB)` line per loaded file.
    pub fn notices(&self) -> Vec<String> {
        match &self.opts {
            Some(o) => notice_lines(&self.found, &o.cwd, o.home.as_deref()),
            None => vec![],
        }
    }

    /// Per-turn `systemPrompt` override; `None` when no files are loaded.
    pub fn system_prompt(&self) -> Option<String> {
        let base = self
            .opts
            .as_ref()
            .and_then(|o| build_system_prompt(None, &self.found, &o.cwd, o.home.as_deref()));
        pipishrimp_runtime::plugin_skills::with_skills(base, &self.plugins)
    }

    /// Multi-line text for `/context`.
    pub fn describe(&self) -> String {
        if !self.enabled() {
            return "context files are disabled (--no-context-files / PIPISHRIMP_NO_CONTEXT_FILES)"
                .into();
        }
        let n = self.notices();
        if n.is_empty() {
            "no context files found (AGENTS.md / CLAUDE.md)".into()
        } else {
            n.join("\n")
        }
    }

    pub fn cwd(&self) -> Option<&PathBuf> {
        self.opts.as_ref().map(|o| &o.cwd)
    }
}

use crate::client::{Client, ClientError};
use crate::onboarding::resolve::Resolved;

/// Hand the provider settings (including the key, over the private core
/// connection only) to the core. The key is never logged or echoed.
pub async fn apply_provider(client: &Client, r: &Resolved) -> Result<(), ClientError> {
    let v = json!({
        "id": r.provider.id,
        "style": r.provider.style.as_str(),
        "baseUrl": r.base_url,
        "model": r.model,
        "apiKey": r.api_key,
    });
    match client.config_set("provider", v).await {
        // Older/mock cores without config.set: tolerate.
        Err(ClientError::Rpc(e)) if e.code == pipishrimp_protocol::error_code::METHOD_NOT_FOUND => {
            Ok(())
        }
        other => other,
    }
}

/// initialize + (optional) provider config + session.create. Returns session id.
pub async fn start(
    client: &Client,
    kind: ClientKind,
    capabilities: Vec<String>,
    resolved: Option<&Resolved>,
) -> Result<String, ClientError> {
    client.initialize(kind, capabilities).await?;
    if let Some(r) = resolved {
        apply_provider(client, r).await?;
    }
    let s = client
        .session_create(SessionCreateParams {
            model: resolved.map(|r| r.model.clone()),
            // Tools and acceptance commands run in the directory the CLI was started in.
            project_folder: std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned()),
            ..Default::default()
        })
        .await?;
    Ok(s.session_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pipishrimp_plugins::{
        install, Consent, InstallOptions, LoadOptions, Paths, PluginRegistry,
    };

    #[test]
    fn system_prompt_includes_plugin_skills_even_without_context_files() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths {
            config_dir: t.path().join("cfg"),
            data_dir: t.path().join("data"),
        };
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../pipishrimp-plugins/tests/fixtures/docs-skills");
        let o = InstallOptions {
            link: false,
            force: false,
            cli_version: "0.0.6".into(),
            reserved_commands: vec![],
            consent: Consent::Yes,
            extra: Default::default(),
        };
        install(&paths, &fixture, o, &mut Vec::new())
            .unwrap()
            .unwrap();
        let mut lo = LoadOptions::new("0.0.6", vec![]);
        lo.paths = Some(paths);

        let mut l = ContextLoader::default();
        assert!(l.system_prompt().is_none());
        l.set_plugins(PluginRegistry::load(lo));
        let p = l.system_prompt().unwrap();
        assert!(
            p.contains("<available-skills>") && p.contains("- docs-guide: "),
            "{p}"
        );
        assert!(!p.contains("project-context"));
        assert!(l.plugins().expand_command("/review x").is_some());
    }
}
