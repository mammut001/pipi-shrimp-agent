//! Non-secret settings: `<config dir>/pipishrimp/config.toml`.
//!
//! ```toml
//! provider = "openai"            # catalog id
//! base_url = "https://..."       # optional override (required for *-compatible)
//! model = "gpt-4.1"
//! effort = "medium"             # optional: thinking effort (see EFFORTS)
//! ```
//! The API key is NEVER stored here (see `secrets`).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Config {
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    /// Thinking effort sent with every turn (`run --effort`, `/effort`); unset = the model's
    /// default. One of [`EFFORTS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// TUI mouse support (`/mouse on`): clicks and wheel. Off by default because capturing the
    /// mouse stops the terminal's own text selection. Kept before the tables (TOML order).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mouse: bool,
    /// Orchestrator-mode settings (`[orchestrator]` table). Absent in older files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator: Option<OrchestratorSettings>,
    /// Plugin settings (`[plugins]` table). Absent in older files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugins: Option<PluginSettings>,
}

/// Thinking effort levels (adaptive-thinking Claude models; others ignore the setting).
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// A valid `PIPISHRIMP_EFFORT`: the environment wins over the saved `effort`.
pub fn env_effort() -> Option<String> {
    std::env::var("PIPISHRIMP_EFFORT")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| EFFORTS.contains(&v.as_str()))
}

/// The saved `effort` to send, unless the environment sets one (the engine reads that itself).
pub fn saved_effort(cfg: Option<&Config>) -> Option<String> {
    if env_effort().is_some() {
        return None;
    }
    cfg.and_then(|c| c.effort.clone())
        .filter(|e| EFFORTS.contains(&e.as_str()))
}

/// Non-secret plugin settings persisted under `[plugins]`:
///
/// ```toml
/// [plugins]
/// registry = "https://example.org/index.json"   # or a file path / file:// URL
/// signatures = "if_present"                      # off | if_present (default) | required
/// trusted_keys = [{ id = "my-team", public_key = "RWQ...", comment = "optional" }]
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct PluginSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
    /// Signature policy for registry installs; absent = the default (`if_present`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signatures: Option<String>,
    /// Minisign public keys the user trusts (in addition to the embedded ones).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_keys: Vec<TrustedKeyEntry>,
}

/// One `[plugins] trusted_keys` entry. Only public keys are ever stored.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TrustedKeyEntry {
    pub id: String,
    /// Base64 key: the second line of a minisign `.pub` file.
    pub public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

/// The `[plugins] registry` value from config.toml, if any (unreadable config counts as unset).
pub fn load_plugin_registry() -> Option<String> {
    load()
        .ok()
        .flatten()
        .and_then(|c| c.plugins)
        .and_then(|p| p.registry)
        .filter(|r| !r.trim().is_empty())
}

/// Non-secret orchestrator settings persisted under `[orchestrator]`:
///
/// ```toml
/// [orchestrator]
/// enabled = true
/// orchestratorModel = "..."      # optional
/// defaultWorkerModel = "..."     # optional
/// maxConcurrent = 4              # optional
/// [orchestrator.workerModels]    # optional, per role: explore/code/review/general
/// explore = "..."
/// [orchestrator.workerProfiles.tester]   # optional named workers
/// role = "review"                # explore | code | review | general
/// model = "..."                  # optional
/// prompt = "..."                 # optional extra instructions
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct OrchestratorSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_worker_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u32>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub worker_models: std::collections::BTreeMap<String, String>,
    /// Named workers (`/orchestrate profile add`): name -> role, optional model and prompt.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub worker_profiles: std::collections::BTreeMap<String, pipishrimp_protocol::WorkerProfile>,
    /// The user picked a worker model themselves (so `default_worker_model` is theirs, not the
    /// suggested default stored by `/orchestrate on`). Not sent to the core.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub worker_model_chosen: bool,
    /// The one-time "you can pick your worker model" hint was shown. Not sent to the core.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub worker_hint_shown: bool,
}

impl OrchestratorSettings {
    /// The user chose a worker model (default or per role), as opposed to the suggested default.
    pub fn worker_chosen(&self) -> bool {
        self.worker_model_chosen || !self.worker_models.is_empty()
    }

    /// Wire config: protocol defaults for everything not set here.
    pub fn to_protocol(&self) -> pipishrimp_protocol::OrchestratorConfig {
        let mut c = pipishrimp_protocol::OrchestratorConfig {
            enabled: self.enabled,
            orchestrator_model: self.orchestrator_model.clone(),
            default_worker_model: self.default_worker_model.clone(),
            worker_models: self.worker_models.clone(),
            worker_profiles: self.worker_profiles.clone(),
            ..Default::default()
        };
        if let Some(n) = self.max_concurrent {
            c.max_concurrent = n;
        }
        c
    }
}

/// The saved `mouse` setting (false when unset or unreadable).
pub fn load_mouse() -> bool {
    load().ok().flatten().is_some_and(|c| c.mouse)
}

/// Save the `mouse` setting, keeping the rest of an existing config. False when the write failed.
pub fn save_mouse(on: bool) -> bool {
    let mut c = match load() {
        Ok(c) => c.unwrap_or_default(),
        Err(_) => return false,
    };
    c.mouse = on;
    save(&c).is_ok()
}

/// Persisted orchestrator settings as a wire config (disabled defaults when none are saved).
pub fn load_orchestrator() -> pipishrimp_protocol::OrchestratorConfig {
    load()
        .ok()
        .flatten()
        .and_then(|c| c.orchestrator)
        .map(|o| o.to_protocol())
        .unwrap_or_default()
}

/// Save the orchestrator settings, keeping the rest of an existing config.
/// Returns false when there is nothing to attach them to or the write failed.
pub fn save_orchestrator(o: OrchestratorSettings) -> bool {
    match load() {
        Ok(Some(mut c)) => {
            c.orchestrator = Some(o);
            save(&c).is_ok()
        }
        _ => false,
    }
}

#[cfg(test)]
thread_local! {
    /// Per-thread config dir for tests: unlike the environment variable it cannot leak into
    /// tests running in parallel on other threads.
    pub(crate) static TEST_CONFIG_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    /// Per-thread override simulating a missing config dir (no HOME / XDG_CONFIG_HOME).
    pub(crate) static TEST_NO_CONFIG_DIR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `PIPISHRIMP_CONFIG_DIR` overrides the platform config dir.
pub fn config_dir() -> Option<PathBuf> {
    #[cfg(test)]
    if TEST_NO_CONFIG_DIR.with(|c| c.get()) {
        return None;
    }
    #[cfg(test)]
    if let Some(d) = TEST_CONFIG_DIR.with(|c| c.borrow().clone()) {
        return Some(d);
    }
    if let Ok(d) = std::env::var("PIPISHRIMP_CONFIG_DIR") {
        if !d.is_empty() {
            return Some(PathBuf::from(d));
        }
    }
    dirs::config_dir().map(|d| d.join("pipishrimp"))
}

pub fn config_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("config.toml"))
}

pub fn load_from(path: &Path) -> anyhow::Result<Option<Config>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(toml::from_str(&s)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Replace `path` with `body` in one step: write a sibling temp file, then rename it over the
/// target, so a crash or a full disk leaves the old file whole instead of a truncated one.
/// `private` makes the new file readable by its owner only (0600 on Unix), whatever the old file's
/// mode was.
pub fn write_atomic(path: &Path, body: &[u8], private: bool) -> anyhow::Result<()> {
    use std::io::Write;
    // A symlinked config (kept in a dotfiles repo) stays a symlink: the file it points to is
    // the one replaced.
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let path = real.as_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let old_mode = std::fs::metadata(path).ok().map(|m| m.permissions());
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // Unique per call, not only per process: two threads saving at once must not share a temp file
    // (one rename would take it from under the other).
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{name}.tmp-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let result = (|| -> anyhow::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            if private {
                opts.mode(0o600);
            }
        }
        #[cfg(not(unix))]
        let _ = private;
        let mut f = opts.open(&tmp)?;
        f.write_all(body)?;
        f.sync_all()?;
        drop(f);
        // A public file keeps the mode the old one had (a chmod 600 or a group-writable setup
        // survives a save); a private one is always owner-only.
        if !private {
            if let Some(perm) = old_mode {
                let _ = std::fs::set_permissions(&tmp, perm);
            }
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Write `cfg` into the file at `path`, keeping its comments and the keys this build does not
/// know. A file that cannot be read or parsed is left as it is.
pub fn save_to(path: &Path, cfg: &Config) -> anyhow::Result<()> {
    let plain = toml::to_string_pretty(cfg)?;
    let body = match std::fs::read_to_string(path) {
        Ok(old) => super::merge::merge(&old, &plain, cfg)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => plain,
        Err(e) => return Err(e.into()),
    };
    write_atomic(path, body.as_bytes(), false)
}

pub fn load() -> anyhow::Result<Option<Config>> {
    match config_path() {
        Some(p) => load_from(&p),
        None => Ok(None),
    }
}

pub fn save(cfg: &Config) -> anyhow::Result<()> {
    let p = config_path().ok_or_else(|| anyhow::anyhow!("no config directory available"))?;
    save_to(&p, cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_replaces_the_file_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.toml");
        std::fs::write(&p, "old").unwrap();
        write_atomic(&p, b"new", false).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec!["c.toml".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_config_stays_a_link_and_a_saved_file_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles/config.toml");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "old").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_atomic(&link, b"new", false).unwrap();
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new");
        assert_eq!(
            std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_private_file_is_0600_even_when_it_replaces_a_looser_one() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("secrets.toml");
        std::fs::write(&p, "old").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_atomic(&p, b"k = \"v\"", true).unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn roundtrip_in_tempdir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        assert_eq!(load_from(&path).unwrap(), None);
        let cfg = Config {
            provider: Some("openai".into()),
            base_url: None,
            model: Some("gpt-4.1".into()),
            effort: None,
            mouse: false,
            orchestrator: None,
            plugins: None,
        };
        save_to(&path, &cfg).unwrap();
        assert_eq!(load_from(&path).unwrap(), Some(cfg));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("provider = \"openai\""));
        assert!(!text.to_lowercase().contains("key"));
        assert!(!text.contains("orchestrator"));
    }

    #[test]
    fn mouse_setting_roundtrips_and_defaults_off() {
        let dir = tempfile::tempdir().unwrap();
        TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        assert!(!load_mouse(), "no config: off");
        std::fs::write(
            dir.path().join("config.toml"),
            "provider = \"anthropic\"\n[orchestrator]\nenabled = true\n",
        )
        .unwrap();
        assert!(!load_mouse(), "old file: off");
        assert!(save_mouse(true));
        assert!(load_mouse());
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(text.contains("mouse = true"), "{text}");
        // the rest of the file survives
        let c = load().unwrap().unwrap();
        assert_eq!(c.provider.as_deref(), Some("anthropic"));
        assert!(c.orchestrator.unwrap().enabled);
        assert!(save_mouse(false));
        assert!(!load_mouse());
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(!text.contains("mouse"), "{text}");
        TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = None);
    }

    #[test]
    fn orchestrator_table_roundtrips_and_old_files_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "provider = \"anthropic\"\nmodel = \"m\"\n").unwrap();
        let old = load_from(&path).unwrap().unwrap();
        assert_eq!(old.orchestrator, None);

        let mut cfg = old;
        cfg.orchestrator = Some(OrchestratorSettings {
            enabled: true,
            default_worker_model: Some("w".into()),
            max_concurrent: Some(3),
            worker_models: [("explore".to_string(), "e".to_string())].into(),
            ..Default::default()
        });
        save_to(&path, &cfg).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("[orchestrator]") && text.contains("defaultWorkerModel = \"w\""),
            "{text}"
        );
        assert!(text.contains("[orchestrator.workerModels]"), "{text}");
        let back = load_from(&path).unwrap().unwrap();
        assert_eq!(back, cfg);
        let wire = back.orchestrator.unwrap().to_protocol();
        assert!(wire.enabled && wire.max_concurrent == 3);
        assert_eq!(wire.default_worker_model.as_deref(), Some("w"));
        assert_eq!(
            wire.worker_models.get("explore").map(String::as_str),
            Some("e")
        );
        assert_eq!(wire.worker_max_tool_rounds, 25);
    }

    #[test]
    fn plugins_table_is_additive_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "provider = \"anthropic\"\nmodel = \"m\"\n").unwrap();
        let old = load_from(&path).unwrap().unwrap();
        assert_eq!(old.plugins, None);
        let mut cfg = old;
        cfg.plugins = Some(PluginSettings {
            registry: Some("file:///tmp/r/index.json".into()),
            ..Default::default()
        });
        save_to(&path, &cfg).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("[plugins]") && text.contains("registry = \"file:///tmp/r/index.json\""),
            "{text}"
        );
        assert_eq!(load_from(&path).unwrap().unwrap(), cfg);
        // unknown future keys inside [plugins] do not break older readers of this table
        std::fs::write(
            &path,
            "[plugins]\nregistry = \"/x/index.json\"\nfuture = 1\n",
        )
        .unwrap();
        assert_eq!(
            load_from(&path)
                .unwrap()
                .unwrap()
                .plugins
                .unwrap()
                .registry
                .as_deref(),
            Some("/x/index.json")
        );
    }

    #[test]
    fn worker_profiles_roundtrip_through_toml_and_reach_the_wire_config() {
        use pipishrimp_protocol::{AgentRole, WorkerProfile};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // an old file (no profiles) still loads and writes no profile table back
        std::fs::write(&path, "[orchestrator]\nenabled = true\n").unwrap();
        let mut cfg = load_from(&path).unwrap().unwrap();
        assert!(cfg
            .orchestrator
            .as_ref()
            .unwrap()
            .worker_profiles
            .is_empty());
        save_to(&path, &cfg).unwrap();
        assert!(!std::fs::read_to_string(&path)
            .unwrap()
            .contains("workerProfiles"));

        cfg.orchestrator.as_mut().unwrap().worker_profiles = [
            (
                "tester".to_string(),
                WorkerProfile {
                    role: AgentRole::Review,
                    model: Some("m-1".into()),
                    prompt: Some("run \"the\" tests\nthen report".into()),
                    agent: None,
                },
            ),
            (
                "runner".to_string(),
                WorkerProfile {
                    role: AgentRole::Code,
                    model: None,
                    prompt: None,
                    agent: None,
                },
            ),
        ]
        .into();
        save_to(&path, &cfg).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("[orchestrator.workerProfiles.tester]")
                && text.contains("role = \"review\""),
            "{text}"
        );
        let back = load_from(&path).unwrap().unwrap();
        assert_eq!(back, cfg);
        let wire = back.orchestrator.unwrap().to_protocol();
        wire.validate().unwrap();
        assert_eq!(wire.worker_profiles.len(), 2);
        assert_eq!(wire.worker_profiles["tester"].role, AgentRole::Review);
        let json = serde_json::to_value(&wire).unwrap();
        assert_eq!(json["workerProfiles"]["tester"]["model"], "m-1");
        assert!(json["workerProfiles"]["runner"].get("model").is_none());
    }
}
