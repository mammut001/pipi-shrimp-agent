//! `config.get` / `config.set` backing store and provider-change hook.
//!
//! The wire never carries stored secrets back: [`redact_value`] masks the
//! provider `apiKey` (and any key that looks like a secret) in `config.get`
//! results. Nothing here logs values.

use crate::scope::ConnectionRole;
use pipishrimp_protocol::{ProviderConfig, REDACTED};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Pluggable key/value settings store. Values are raw JSON and may contain
/// secrets (the host decides whether to persist them in a keyring); the
/// protocol server redacts on the way out.
pub trait ConfigStore: Send + Sync {
    fn get(&self, key: &str) -> anyhow::Result<Option<Value>>;
    fn set(&self, key: &str, value: Value) -> anyhow::Result<()>;
}

/// In-memory [`ConfigStore`]. `Debug` prints key names only.
#[derive(Default)]
pub struct InMemoryConfigStore {
    map: Mutex<HashMap<String, Value>>,
}

impl InMemoryConfigStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl std::fmt::Debug for InMemoryConfigStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let keys: Vec<String> = self.map.lock().unwrap().keys().cloned().collect();
        f.debug_struct("InMemoryConfigStore")
            .field("keys", &keys)
            .finish()
    }
}

impl ConfigStore for InMemoryConfigStore {
    fn get(&self, key: &str) -> anyhow::Result<Option<Value>> {
        Ok(self.map.lock().unwrap().get(key).cloned())
    }
    fn set(&self, key: &str, value: Value) -> anyhow::Result<()> {
        self.map.lock().unwrap().insert(key.to_string(), value);
        Ok(())
    }
}

/// Called after `config.set "provider"` succeeded, with the full (unredacted)
/// config so the host can rebuild its `LlmClient`. Must not log the config.
pub trait ProviderConfigListener: Send + Sync {
    fn provider_changed(&self, config: &ProviderConfig);
}

impl<F: Fn(&ProviderConfig) + Send + Sync> ProviderConfigListener for F {
    fn provider_changed(&self, config: &ProviderConfig) {
        self(config)
    }
}

/// Why [`ModelCatalog::list`] failed. Messages must never contain the api key.
#[derive(Debug, Clone, PartialEq)]
pub enum CatalogError {
    /// No provider (or no key) is configured, or the named provider is not the active one.
    NotConfigured(String),
    /// The provider endpoint failed or answered nonsense.
    Failed(String),
}

/// The models the active provider's key can use, fetched by the host (the key stays inside it).
#[async_trait::async_trait]
pub trait ModelCatalog: Send + Sync {
    /// `provider_id` `None` = the current provider. Returns `(provider id, model ids)`.
    async fn list(&self, provider_id: Option<&str>) -> Result<(String, Vec<String>), CatalogError>;
}

/// Options for the protocol server beyond the runtime deps.
#[derive(Clone)]
pub struct ServeOptions {
    pub config: Arc<dyn ConfigStore>,
    pub provider_listener: Option<Arc<dyn ProviderConfigListener>>,
    /// Backs `models.list`; without one the method answers `PROVIDER_NOT_CONFIGURED`.
    pub models: Option<Arc<dyn ModelCatalog>>,
    /// Database schema version this host supports, reported by `initialize`.
    pub schema_version: Option<u32>,
    /// `Primary` (the user's client, default) or a restricted plugin connection.
    pub role: ConnectionRole,
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            config: Arc::new(InMemoryConfigStore::new()),
            provider_listener: None,
            models: None,
            schema_version: None,
            role: ConnectionRole::Primary,
        }
    }
}

impl ServeOptions {
    /// Serve the connection with `role` (a plugin child's stdio gets
    /// `ConnectionRole::Plugin(scope)`).
    pub fn with_role(mut self, role: ConnectionRole) -> Self {
        self.role = role;
        self
    }

    pub fn with_config(mut self, config: Arc<dyn ConfigStore>) -> Self {
        self.config = config;
        self
    }
    pub fn with_models(mut self, m: Arc<dyn ModelCatalog>) -> Self {
        self.models = Some(m);
        self
    }
    pub fn with_schema_version(mut self, v: u32) -> Self {
        self.schema_version = Some(v);
        self
    }
    pub fn with_provider_listener(mut self, l: Arc<dyn ProviderConfigListener>) -> Self {
        self.provider_listener = Some(l);
        self
    }
}

impl std::fmt::Debug for ServeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeOptions")
            .field("provider_listener", &self.provider_listener.is_some())
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

fn is_secret_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase().replace(['_', '-'], "");
    ["apikey", "token", "secret", "password", "authorization"]
        .iter()
        .any(|s| k.contains(s))
}

/// Replace every secret-looking field (recursively) by [`REDACTED`].
pub fn redact_value(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| {
                    if is_secret_key(k) && !v.is_null() {
                        (k.clone(), Value::String(REDACTED.into()))
                    } else {
                        (k.clone(), redact_value(v))
                    }
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(redact_value).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_nested_secrets() {
        let v = json!({"apiKey":"sk-1","a":{"Auth_Token":"t","ok":1},"l":[{"password":"p"}],"n":{"apiKey":null}});
        let r = redact_value(&v);
        let s = r.to_string();
        assert!(!s.contains("sk-1") && !s.contains("\"t\"") && !s.contains("\"p\""));
        assert_eq!(r["a"]["ok"], 1);
        assert!(r["n"]["apiKey"].is_null());
    }

    #[test]
    fn store_debug_hides_values() {
        let s = InMemoryConfigStore::new();
        s.set("provider", json!({"apiKey":"sk-secret"})).unwrap();
        let d = format!("{s:?}");
        assert!(d.contains("provider") && !d.contains("sk-secret"));
    }
}
