//! First-run provider onboarding: catalog, config, secrets, screens.

pub mod config;
mod merge;
pub mod models;
pub mod providers;
pub mod render;
pub mod resolve;
pub mod secrets;
pub mod state;
pub mod validate;

use secrets::{account_for, SecretStore};
use state::Outcome;

/// Persist the outcome: key to the secret store, the rest to config.toml.
pub fn persist(out: &Outcome, store: &dyn SecretStore) -> anyhow::Result<()> {
    config::config_path().ok_or_else(|| {
        anyhow::anyhow!("no config directory available (set PIPISHRIMP_CONFIG_DIR)")
    })?;
    // Read the saved config first, once. One that cannot be read (a typo in config.toml) is not
    // "no config": saving over it would throw away everything else in it, so stop here, before
    // the key is stored either.
    let saved = config::load().map_err(|e| {
        anyhow::anyhow!(
            "config.toml cannot be read: {e:#}\nlogin does not overwrite a config it cannot read: fix or move that file, then run it again"
        )
    })?;
    if !out.api_key.is_empty() && !out.key_unchanged {
        store.set(&account_for(out.provider.id), &out.api_key)?;
    }
    // Onboarding does not own the orchestrator table: carry it over (without a worker model that
    // was only suggested for another provider).
    let mut cfg = out.config.clone();
    if cfg.orchestrator.is_none() {
        let same_provider =
            saved.as_ref().and_then(|c| c.provider.as_deref()) == cfg.provider.as_deref();
        let o = saved.as_ref().and_then(|c| c.orchestrator.clone());
        cfg.orchestrator = if same_provider {
            o
        } else {
            crate::orchestrator::for_new_provider(o)
        };
    }
    // Neither does it own the plugin settings (registry location).
    if cfg.plugins.is_none() {
        cfg.plugins = saved.as_ref().and_then(|c| c.plugins.clone());
    }
    // Nor the TUI mouse setting or the thinking effort.
    cfg.mouse = saved.as_ref().is_some_and(|c| c.mouse);
    if cfg.effort.is_none() {
        cfg.effort = saved.and_then(|c| c.effort);
    }
    config::save(&cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persist_fails_before_storing_key_when_no_config_dir() {
        use secrets::MemorySecretStore;
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                config::TEST_NO_CONFIG_DIR.with(|c| c.set(false));
            }
        }
        config::TEST_NO_CONFIG_DIR.with(|c| c.set(true));
        let _reset = Reset;
        let out = Outcome {
            config: config::Config {
                provider: Some("groq".into()),
                ..Default::default()
            },
            api_key: "sk-secret".into(),
            provider: providers::find("groq").unwrap(),
            key_unchanged: false,
        };
        let store = MemorySecretStore::default();
        let err = persist(&out, &store).unwrap_err().to_string();
        assert!(err.contains("PIPISHRIMP_CONFIG_DIR"), "{err}");
        assert!(
            store.get(&account_for("groq")).unwrap().is_none(),
            "no key may be stored without a config directory"
        );
    }

    #[test]
    fn persist_refuses_to_overwrite_a_config_it_cannot_read() {
        use secrets::MemorySecretStore;
        let dir = tempfile::tempdir().unwrap();
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        let p = config::config_path().unwrap();
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let broken = "provider = \"openai\"\n[orchestrator\nenabled = true\n"; // a typo
        std::fs::write(&p, broken).unwrap();
        let out = Outcome {
            config: config::Config {
                provider: Some("groq".into()),
                ..Default::default()
            },
            api_key: "sk-test".into(),
            provider: providers::find("groq").unwrap(),
            key_unchanged: false,
        };
        let store = MemorySecretStore::default();
        let err = persist(&out, &store).unwrap_err().to_string();
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = None);
        assert!(err.contains("cannot be read"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            broken,
            "the file is untouched"
        );
        assert!(
            store.get(&account_for("groq")).unwrap().is_none(),
            "no key stored either"
        );
    }

    #[test]
    fn persist_carries_over_orchestrator_and_plugin_tables() {
        use secrets::MemorySecretStore;
        let dir = tempfile::tempdir().unwrap();
        // Thread-local, so parallel tests never see this config dir.
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        let existing = config::Config {
            provider: Some("openai".into()),
            effort: Some("low".into()),
            mouse: true,
            orchestrator: Some(config::OrchestratorSettings {
                enabled: true,
                ..Default::default()
            }),
            plugins: Some(config::PluginSettings {
                registry: Some("/r/index.json".into()),
                signatures: Some("required".into()),
                trusted_keys: vec![config::TrustedKeyEntry {
                    id: "k".into(),
                    public_key: "RWQfake".into(),
                    comment: None,
                }],
            }),
            ..Default::default()
        };
        config::save(&existing).unwrap();
        let out = Outcome {
            config: config::Config {
                provider: Some("groq".into()),
                model: Some("m".into()),
                ..Default::default()
            },
            api_key: String::new(),
            provider: providers::find("groq").unwrap(),
            key_unchanged: true,
        };
        persist(&out, &MemorySecretStore::default()).unwrap();
        let after = config::load().unwrap().unwrap();
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = None);
        assert_eq!(after.provider.as_deref(), Some("groq"));
        assert!(after.mouse);
        assert_eq!(after.effort.as_deref(), Some("low"));
        assert!(after.orchestrator.unwrap().enabled);
        let plugins = after.plugins.unwrap();
        assert_eq!(plugins.registry.as_deref(), Some("/r/index.json"));
        assert_eq!(plugins.signatures.as_deref(), Some("required"));
        assert_eq!(plugins.trusted_keys.len(), 1);
    }
}
