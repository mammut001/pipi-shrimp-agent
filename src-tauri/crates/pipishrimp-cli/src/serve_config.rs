//! The settings store of `pipishrimp serve` (the desktop's core).
//!
//! The orchestrator settings are the CLI's own `[orchestrator]` table in `config.toml`: read when
//! the core starts and written back on every `config.set "orchestrator"`, so the desktop's Agents
//! panel and the CLI share one source of truth and a choice survives a restart. Everything else
//! (the provider, API key included, which the desktop hands over on every start) stays in memory.

use crate::onboarding::config::{load_from, save_to, OrchestratorSettings};
use pipishrimp_core::{ConfigStore, InMemoryConfigStore};
use pipishrimp_protocol::{OrchestratorConfig, CONFIG_KEY_ORCHESTRATOR};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Mutex;

pub struct SavedConfigStore {
    mem: InMemoryConfigStore,
    /// `config.toml`; `None` when there is no config directory (nothing is persisted then).
    path: Option<PathBuf>,
    /// One read-modify-write of the file at a time.
    write: Mutex<()>,
}

impl SavedConfigStore {
    /// The store for the user's `config.toml` (`PIPISHRIMP_CONFIG_DIR` respected).
    pub fn load() -> Self {
        Self::at(crate::onboarding::config::config_path())
    }

    /// The store for the config file at `path`, its saved orchestrator settings loaded.
    pub fn at(path: Option<PathBuf>) -> Self {
        let mem = InMemoryConfigStore::new();
        let saved = path
            .as_deref()
            .and_then(|p| load_from(p).ok().flatten())
            .and_then(|c| c.orchestrator);
        if let Some(o) = saved {
            if let Ok(v) = serde_json::to_value(o.to_protocol()) {
                let _ = mem.set(CONFIG_KEY_ORCHESTRATOR, v);
            }
        }
        Self {
            mem,
            path,
            write: Mutex::new(()),
        }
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
        self.mem.get(key)
    }

    fn set(&self, key: &str, value: Value) -> anyhow::Result<()> {
        if key == CONFIG_KEY_ORCHESTRATOR {
            let oc: OrchestratorConfig = serde_json::from_value(value.clone())?;
            self.persist(&oc)?;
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
