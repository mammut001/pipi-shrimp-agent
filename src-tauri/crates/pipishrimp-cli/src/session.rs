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
    /// How `plugins` was loaded, to load it again for another folder.
    plugin_options: Option<pipishrimp_plugins::LoadOptions>,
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
        me.set_plugin_options(crate::plugin_cmds::load_options());
        me
    }

    /// Load the plugins with `options`, and keep them for [`move_to`](Self::move_to).
    pub fn set_plugin_options(&mut self, options: pipishrimp_plugins::LoadOptions) {
        self.plugins = pipishrimp_plugins::PluginRegistry::load(options.clone());
        self.plugin_options = Some(options);
    }

    /// Take context files and project commands from `folder` instead. What is switched off
    /// (`--no-context-files`, `--no-plugins`) stays off.
    pub fn move_to(&mut self, folder: &std::path::Path) {
        if let Some(o) = &mut self.opts {
            o.cwd = folder.to_path_buf();
            self.found = discover(o);
        }
        if let Some(mut o) = self.plugin_options.take() {
            o.workdir = Some(folder.to_path_buf());
            self.set_plugin_options(o);
        }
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
            plugin_options: None,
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
/// Which session a headless run works in.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum SessionPick {
    /// A new session (the default).
    #[default]
    New,
    /// `run -c`: this folder's most recently used session (a new one when there is none).
    Latest,
    /// `run --session <id>`.
    Id(String),
}

/// Whether a session belongs to the folder the CLI was started in.
pub fn in_this_folder(s: &crate::client::SessionSummary) -> bool {
    let (Some(folder), Ok(cwd)) = (s.project_folder.as_deref(), std::env::current_dir()) else {
        return false;
    };
    let norm = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    norm(std::path::Path::new(folder)) == norm(&cwd)
}

/// A session nobody ever wrote to: still the default title and never touched since creation
/// (storing a message always bumps `updated_at`).
pub fn never_used(s: &crate::client::SessionSummary) -> bool {
    s.title.as_deref() == Some("CLI session")
        && s.created_at.is_some()
        && s.created_at == s.updated_at
}

/// Like [`start`], continuing an existing session when `pick` says so. Returns the session id
/// and a note for the user (which session was continued, or why a new one was made).
pub async fn start_with(
    client: &Client,
    kind: ClientKind,
    capabilities: Vec<String>,
    resolved: Option<&Resolved>,
    pick: &SessionPick,
) -> Result<(String, Option<String>), ClientError> {
    let id = match pick {
        SessionPick::New => None,
        SessionPick::Id(id) => Some(id.clone()),
        SessionPick::Latest => {
            client.initialize(kind, capabilities.clone()).await?;
            client
                .session_list()
                .await?
                .into_iter()
                .filter(|s| in_this_folder(s) && !never_used(s))
                .max_by_key(|s| s.updated_at.unwrap_or(0))
                .map(|s| s.session_id)
        }
    };
    let Some(id) = id else {
        let note = (*pick == SessionPick::Latest)
            .then(|| "no earlier session in this folder: starting a new one".to_string());
        return Ok((start(client, kind, capabilities, resolved).await?, note));
    };
    client.initialize(kind, capabilities).await?;
    if let Some(r) = resolved {
        apply_provider(client, r).await?;
    }
    let info = client.session_resume(&id).await?;
    // `--session` may have been given the start of an id.
    let id = info.session_id;
    let elsewhere = info.session.as_ref().filter(|s| !in_this_folder(s));
    let note = continuing_note(
        &id,
        info.message_count,
        elsewhere.and_then(|s| s.project_folder.as_deref()),
    );
    Ok((id, Some(note)))
}

/// Why a continued session cannot run: its tools work in a folder that no longer exists.
pub async fn missing_folder(client: &Client, id: &str) -> Option<String> {
    let sessions = client.session_list().await.ok()?;
    let s = sessions.into_iter().find(|s| s.session_id == id)?;
    let folder = s.project_folder.filter(|f| !f.is_empty())?;
    (!std::path::Path::new(&folder).is_dir()).then(|| {
        format!("session {id} works in {folder}, which no longer exists; restore that folder or start a new session")
    })
}

/// `run --session <id>` from another folder: the tools run in the session's folder, so say which.
fn continuing_note(id: &str, messages: u64, other_folder: Option<&str>) -> String {
    let note = format!("continuing session {id} ({messages} earlier messages)");
    match other_folder {
        Some(f) => format!("{note}\nthis session works in {f}, not the current folder"),
        None => note,
    }
}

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

    #[test]
    fn continuing_note_names_a_folder_that_is_not_the_current_one() {
        assert_eq!(
            continuing_note("abc", 2, None),
            "continuing session abc (2 earlier messages)"
        );
        assert_eq!(
            continuing_note("abc", 2, Some("/tmp/a")),
            "continuing session abc (2 earlier messages)\nthis session works in /tmp/a, not the current folder"
        );
    }

    // ---- connect sequence, against a scripted in-memory core ----
    use crate::client::DuplexTransport;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// A core that records every request and answers by method name. `config.set` can be made to
    /// fail with the given RPC error code.
    fn scripted_core(config_set_error: Option<i32>) -> (Client, Arc<Mutex<Vec<Value>>>) {
        let (t, server_end) = DuplexTransport::pair();
        let (client, _events) = Client::connect(Box::new(t));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let _keep_events_open = _events;
            let (r, mut w) = tokio::io::split(server_end);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                log.lock().unwrap().push(req.clone());
                let reply = match req["method"].as_str().unwrap() {
                    "initialize" => json!({"protocolVersion": 1, "coreVersion": "t", "tools": []}),
                    "session.create" => json!({"sessionId": "s-new"}),
                    "config.set" => {
                        if let Some(code) = config_set_error {
                            let e = json!({"id": req["id"], "error": {"code": code, "message": "boom"}});
                            w.write_all(format!("{e}\n").as_bytes()).await.unwrap();
                            continue;
                        }
                        json!({})
                    }
                    other => panic!("unexpected {other}"),
                };
                let m = json!({"id": req["id"], "result": reply});
                w.write_all(format!("{m}\n").as_bytes()).await.unwrap();
            }
        });
        (client, seen)
    }

    fn resolved() -> Resolved {
        Resolved {
            provider: crate::onboarding::providers::find("anthropic").unwrap(),
            base_url: "https://api.example/v1".into(),
            model: "claude-x".into(),
            api_key: "sk-secret".into(),
        }
    }

    fn methods(seen: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
        seen.lock()
            .unwrap()
            .iter()
            .map(|r| r["method"].as_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn run_continue_skips_sessions_nobody_wrote_to() {
        let folder = std::env::current_dir().unwrap();
        let (t, server_end) = DuplexTransport::pair();
        let (client, _events) = Client::connect(Box::new(t));
        tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(server_end);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let reply = match req["method"].as_str().unwrap() {
                    "initialize" => json!({"protocolVersion": 1, "coreVersion": "t", "tools": []}),
                    "session.list" => json!({"sessions": [
                        {"sessionId": "empty", "title": "CLI session", "createdAt": 9,
                         "updatedAt": 9, "projectFolder": folder},
                        {"sessionId": "used", "title": "fix it", "createdAt": 1,
                         "updatedAt": 2, "projectFolder": folder},
                    ]}),
                    // Answers with whichever session was asked for.
                    _ => json!({"sessionId": req["params"]["sessionId"], "messageCount": 2}),
                };
                let m = json!({"id": req["id"], "result": reply});
                w.write_all(format!("{m}\n").as_bytes()).await.unwrap();
            }
        });
        let latest = SessionPick::Latest;
        let (id, _) = start_with(&client, ClientKind::Headless, vec![], None, &latest)
            .await
            .unwrap();
        assert_eq!(id, "used");
    }

    #[tokio::test]
    async fn start_initializes_configures_the_provider_then_creates_the_session_here() {
        let (client, seen) = scripted_core(None);
        let r = resolved();
        let id = start(&client, ClientKind::Tui, vec![], Some(&r))
            .await
            .unwrap();
        assert_eq!(id, "s-new");
        assert_eq!(
            methods(&seen),
            ["initialize", "config.set", "session.create"]
        );

        let log = seen.lock().unwrap();
        let cfg = &log[1]["params"];
        assert_eq!(cfg["key"], "provider");
        assert_eq!(cfg["value"]["id"], "anthropic");
        assert_eq!(cfg["value"]["model"], "claude-x");
        assert_eq!(cfg["value"]["baseUrl"], "https://api.example/v1");
        assert_eq!(
            cfg["value"]["apiKey"], "sk-secret",
            "the core needs the key"
        );
        let create = &log[2]["params"];
        assert_eq!(create["model"], "claude-x");
        assert_eq!(
            create["projectFolder"]
                .as_str()
                .map(std::path::PathBuf::from),
            std::env::current_dir().ok(),
            "tools run where the CLI was started"
        );
    }

    #[tokio::test]
    async fn start_without_a_provider_skips_config_set() {
        let (client, seen) = scripted_core(None);
        start(&client, ClientKind::Tui, vec![], None).await.unwrap();
        assert_eq!(methods(&seen), ["initialize", "session.create"]);
        assert!(seen.lock().unwrap()[1]["params"]["model"].is_null());
    }

    #[tokio::test]
    async fn a_core_without_config_set_is_tolerated_but_other_failures_are_not() {
        let (client, _) = scripted_core(Some(pipishrimp_protocol::error_code::METHOD_NOT_FOUND));
        assert!(apply_provider(&client, &resolved()).await.is_ok());

        let (client, _) = scripted_core(Some(-32000));
        match apply_provider(&client, &resolved()).await {
            Err(ClientError::Rpc(e)) => assert_eq!(e.code, -32000),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn context_files_can_be_switched_off_and_say_so() {
        let l = ContextLoader::default();
        assert!(!l.enabled());
        assert!(l.cwd().is_none() && l.notices().is_empty() && l.system_prompt().is_none());
        assert!(l.describe().contains("disabled"));
        let mut l = l;
        assert!(!l.refresh(), "nothing to re-discover when disabled");
    }
}
