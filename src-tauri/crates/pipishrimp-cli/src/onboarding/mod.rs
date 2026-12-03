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
    config::save(&out.config)
}
