//! First-run provider onboarding: catalog, config, secrets, screens.

pub mod config;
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
    if !out.api_key.is_empty() && !out.key_unchanged {
        store.set(&account_for(out.provider.id), &out.api_key)?;
    }
    // Onboarding does not own the orchestrator table: carry it over.
    let mut cfg = out.config.clone();
    if cfg.orchestrator.is_none() {
        cfg.orchestrator = config::load().ok().flatten().and_then(|c| c.orchestrator);
    }
    // Neither does it own the plugin settings (registry location).
    if cfg.plugins.is_none() {
        cfg.plugins = config::load().ok().flatten().and_then(|c| c.plugins);
    }
    config::save(&cfg)
}
