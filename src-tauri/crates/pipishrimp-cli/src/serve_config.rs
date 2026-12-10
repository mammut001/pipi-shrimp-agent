//! The settings store of `pipishrimp serve` (the desktop's core).
//!
//! The orchestrator settings are the CLI's own `[orchestrator]` table in `config.toml`: every
//! `config.get "orchestrator"` reads the file (so a change made with the CLI while the desktop is
//! open is seen, and the desktop's read-merge-write never reverts it) and every `config.set` writes
//! it back, so the desktop's Agents panel and the CLI share one source of truth and a choice
//! survives a restart. A file that cannot be read or written does not break the desktop: the
//! setting then applies to this session only, with a note on stderr. Everything else (the provider,
//! API key included, which the desktop hands over on every start) stays in memory.

use crate::onboarding::config::{load_from, save_to, OrchestratorSettings};
use pipishrimp_core::{ConfigStore, InMemoryConfigStore};
use pipishrimp_protocol::{OrchestratorConfig, CONFIG_KEY_ORCHESTRATOR};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub struct SavedConfigStore {
    mem: InMemoryConfigStore,
    /// `config.toml`; `None` when there is no config directory (nothing is persisted then).
    path: Option<PathBuf>,
    /// One read-modify-write of the file at a time.
    write: Mutex<()>,
    /// The last save failed: this session's settings (in memory) win over the file.
    unsaved: AtomicBool,
}

impl SavedConfigStore {
    /// The store for the user's `config.toml` (`PIPISHRIMP_CONFIG_DIR` respected).
    pub fn load() -> Self {
        Self::at(crate::onboarding::config::config_path())
    }

    /// The store for the config file at `path`, its saved orchestrator settings loaded.
    pub fn at(path: Option<PathBuf>) -> Self {
        if let Some(p) = path.as_deref() {
            if let Err(e) = load_from(p) {
                eprintln!(
                    "pipishrimp serve: cannot read {}: {e:#}; orchestrator settings changed in the app apply to this session only",
                    p.display()
                );
            }
        }
        Self {
            mem: InMemoryConfigStore::new(),
            path,
            write: Mutex::new(()),
            unsaved: AtomicBool::new(false),
        }
    }

    /// The `[orchestrator]` table on disk now (`None`: no file, no table, or unreadable).
    fn saved(path: &Path) -> Option<OrchestratorSettings> {
        load_from(path).ok().flatten().and_then(|c| c.orchestrator)
    }

    /// The wire config: the file's settings, with the fields the file does not keep (limits a
    /// client set for this session) from memory.
    fn current(&self) -> anyhow::Result<Option<Value>> {
        let session = self.mem.get(CONFIG_KEY_ORCHESTRATOR)?;
        if self.unsaved.load(Ordering::Relaxed) {
            return Ok(session);
        }
        let Some(saved) = self.path.as_deref().and_then(Self::saved) else {
            return Ok(session);
        };
        let mut c: OrchestratorConfig = session
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let p = saved.to_protocol();
        c.enabled = p.enabled;
        c.orchestrator_model = p.orchestrator_model;
        c.default_worker_model = p.default_worker_model;
        c.worker_models = p.worker_models;
        c.worker_profiles = p.worker_profiles;
        c.max_concurrent = p.max_concurrent;
        Ok(Some(serde_json::to_value(c)?))
    }

    fn persist(&self, oc: &OrchestratorConfig) -> anyhow::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let _guard = self.write.lock().unwrap_or_else(|e| e.into_inner());
        // Re-read: the CLI may have changed other settings since the core started.
        let mut cfg = load_from(path)?.unwrap_or_default();
        let prev = cfg.orchestrator.take().unwrap_or_default();
        cfg.orchestrator = Some(prev.with_protocol(oc));
        save_to(path, &cfg)
    }
}

impl ConfigStore for SavedConfigStore {
    fn get(&self, key: &str) -> anyhow::Result<Option<Value>> {
        if key == CONFIG_KEY_ORCHESTRATOR {
            return self.current();
        }
        self.mem.get(key)
    }

    fn set(&self, key: &str, value: Value) -> anyhow::Result<()> {
        if key == CONFIG_KEY_ORCHESTRATOR {
            let oc: OrchestratorConfig = serde_json::from_value(value.clone())?;
            match self.persist(&oc) {
                Ok(()) => self.unsaved.store(false, Ordering::Relaxed),
                Err(e) => {
                    self.unsaved.store(true, Ordering::Relaxed);
                    let file = self.path.as_deref().map(|p| p.display().to_string());
                    eprintln!(
                        "pipishrimp serve: cannot save the orchestrator settings to {}: {e:#}; they apply to this session only",
                        file.unwrap_or_default()
                    );
                }
            }
        }
        self.mem.set(key, value)
    }
}

impl OrchestratorSettings {
    /// These settings with the wire config's values; the CLI-only flags (`worker_model_chosen`,
    /// `worker_hint_shown`) are kept, and a newly set default worker model counts as chosen.
    pub fn with_protocol(mut self, c: &OrchestratorConfig) -> Self {
        if c.default_worker_model.is_some() && c.default_worker_model != self.default_worker_model {
            self.worker_model_chosen = true;
        }
        self.enabled = c.enabled;
        self.orchestrator_model = c.orchestrator_model.clone();
        self.default_worker_model = c.default_worker_model.clone();
        self.worker_models = c.worker_models.clone();
        self.worker_profiles = c.worker_profiles.clone();
        // Only a non-default limit is written (an unset one follows future defaults).
        let default_max = OrchestratorConfig::default().max_concurrent;
        if self.max_concurrent != Some(c.max_concurrent) {
            self.max_concurrent = (c.max_concurrent != default_max).then_some(c.max_concurrent);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store_in(dir: &tempfile::TempDir) -> (SavedConfigStore, PathBuf) {
        let path = dir.path().join("config.toml");
        (SavedConfigStore::at(Some(path.clone())), path)
    }

    #[test]
    fn a_change_from_the_desktop_is_written_to_config_toml_and_read_back_at_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "provider = \"anthropic\"\nmodel = \"claude-sonnet-5-5\"\nmouse = true\n\n\
             [orchestrator]\nenabled = true\ndefaultWorkerModel = \"claude-haiku-5-5\"\nworkerHintShown = true\n",
        )
        .unwrap();
        let store = SavedConfigStore::at(Some(path.clone()));
        // Loaded at start.
        let v = store.get(CONFIG_KEY_ORCHESTRATOR).unwrap().unwrap();
        assert_eq!(v["enabled"], json!(true));
        assert_eq!(v["defaultWorkerModel"], json!("claude-haiku-5-5"));
        // The Agents panel sets the code worker's model.
        let mut next = v.clone();
        next["workerModels"] = json!({"code": "claude-haiku-5-5"});
        store.set(CONFIG_KEY_ORCHESTRATOR, next).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[orchestrator.workerModels]"), "{text}");
        assert!(text.contains("code = \"claude-haiku-5-5\""), "{text}");
        // The rest of the file and the CLI-only flags are kept.
        assert!(
            text.contains("model = \"claude-sonnet-5-5\"") && text.contains("mouse = true"),
            "{text}"
        );
        assert!(text.contains("workerHintShown = true"), "{text}");
        // A restarted core sees it.
        let again = SavedConfigStore::at(Some(path));
        let v = again.get(CONFIG_KEY_ORCHESTRATOR).unwrap().unwrap();
        assert_eq!(v["workerModels"]["code"], json!("claude-haiku-5-5"));
    }

    #[test]
    fn a_cli_change_made_while_the_app_is_open_is_seen_and_not_reverted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "provider = \"anthropic\"\n\n[orchestrator]\nenabled = true\n",
        )
        .unwrap();
        let store = SavedConfigStore::at(Some(path.clone()));
        // The CLI adds a worker profile and a default worker model after the core started.
        std::fs::write(
            &path,
            "provider = \"anthropic\"\n\n[orchestrator]\nenabled = true\ndefaultWorkerModel = \"claude-haiku-5-5\"\n\n\
             [orchestrator.workerProfiles.tester]\nrole = \"review\"\n",
        )
        .unwrap();
        // The desktop's read-merge-write (Agents panel: code worker model).
        let mut v = store.get(CONFIG_KEY_ORCHESTRATOR).unwrap().unwrap();
        assert_eq!(v["defaultWorkerModel"], json!("claude-haiku-5-5"));
        assert_eq!(v["workerProfiles"]["tester"]["role"], json!("review"));
        v["workerModels"] = json!({"code": "claude-sonnet-5-5"});
        store.set(CONFIG_KEY_ORCHESTRATOR, v).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("[orchestrator.workerProfiles.tester]"),
            "{text}"
        );
        assert!(
            text.contains("defaultWorkerModel = \"claude-haiku-5-5\""),
            "{text}"
        );
        assert!(text.contains("code = \"claude-sonnet-5-5\""), "{text}");
    }

    #[test]
    fn a_broken_config_file_keeps_the_settings_for_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "mouse = \"yes\"\n").unwrap(); // a type error: not a bool
        let store = SavedConfigStore::at(Some(path.clone()));
        assert!(store.get(CONFIG_KEY_ORCHESTRATOR).unwrap().is_none());
        // The toggle and a model pick still work; the file is left as it was.
        store
            .set(
                CONFIG_KEY_ORCHESTRATOR,
                json!({"enabled": true, "workerModels": {"code": "m"}}),
            )
            .unwrap();
        let v = store.get(CONFIG_KEY_ORCHESTRATOR).unwrap().unwrap();
        assert_eq!(v["enabled"], json!(true));
        assert_eq!(v["workerModels"]["code"], json!("m"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mouse = \"yes\"\n");
    }

    #[test]
    fn the_provider_and_its_key_never_reach_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_in(&dir);
        store
            .set(
                "provider",
                json!({"id": "anthropic", "style": "anthropic", "apiKey": "sk-secret"}),
            )
            .unwrap();
        assert_eq!(
            store.get("provider").unwrap().unwrap()["apiKey"],
            json!("sk-secret")
        );
        assert!(!path.exists());
    }

    #[test]
    fn without_a_config_file_one_is_created_and_nothing_saved_means_nothing_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = store_in(&dir);
        assert!(store.get(CONFIG_KEY_ORCHESTRATOR).unwrap().is_none());
        store
            .set(CONFIG_KEY_ORCHESTRATOR, json!({"enabled": true}))
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("[orchestrator]") && text.contains("enabled = true"),
            "{text}"
        );
        // A default concurrency limit is not written.
        assert!(!text.contains("maxConcurrent"), "{text}");
    }

    #[test]
    fn a_newly_chosen_default_worker_model_counts_as_the_users_choice() {
        let s = OrchestratorSettings {
            enabled: true,
            default_worker_model: Some("claude-haiku-5-5".into()),
            ..Default::default()
        };
        let same = s.clone().with_protocol(&s.to_protocol());
        assert!(!same.worker_model_chosen);
        let mut c = s.to_protocol();
        c.default_worker_model = Some("claude-sonnet-5-5".into());
        assert!(s.with_protocol(&c).worker_model_chosen);
    }
}
