//! Resolve the effective provider settings for a run:
//! flags > env > saved config / keychain > catalog defaults.

use super::config::Config;
use super::providers::{self, ProviderInfo};
use super::secrets::{account_for, SecretStore};

#[derive(Debug, Default, Clone)]
pub struct Overrides {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
}

pub struct Resolved {
    pub provider: &'static ProviderInfo,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
}

// Deliberately no Debug: must never print the key.
impl std::fmt::Debug for Resolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Resolved({} {} {})",
            self.provider.id, self.base_url, self.model
        )
    }
}

/// What to say when no provider is configured but a provider's key variable is set. The key is
/// not used on its own; this only names the command that would use it.
pub fn env_key_hint(env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let lines: Vec<String> = providers::PROVIDERS
        .iter()
        .filter(|p| !p.base_url.is_empty())
        .filter(|p| env(p.env_var).is_some_and(|k| !k.is_empty()))
        .map(|p| {
            format!(
                "${} is set: run `pipishrimp config set provider {id}` to use it, or pass `--provider {id}`",
                p.env_var,
                id = p.id
            )
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    Env,
    Store,
}

/// Which API key `provider` gets; every lookup goes through this order.
///
/// A provider with a built-in endpoint: its env variable first, then the saved key. A custom
/// endpoint (`*-compatible`) shares that variable with the official provider, so the saved key
/// comes first and the variable is used only when the store says there is none. A store error is
/// returned, never replaced by the variable: the official key must not reach another host.
pub fn pick_key<E>(
    provider: &ProviderInfo,
    env_key: Option<String>,
    saved: impl FnOnce() -> Result<Option<String>, E>,
) -> Result<Option<(String, KeySource)>, E> {
    let env_key = env_key
        .filter(|k| !k.is_empty())
        .map(|k| (k, KeySource::Env));
    if !provider.needs_base_url() && env_key.is_some() {
        return Ok(env_key);
    }
    Ok(match saved()?.filter(|k| !k.is_empty()) {
        Some(k) => Some((k, KeySource::Store)),
        None => env_key,
    })
}

/// [`pick_key`] over the process environment and the secret store.
pub fn find_key(
    provider: &ProviderInfo,
    env: &dyn Fn(&str) -> Option<String>,
    store: &dyn SecretStore,
) -> anyhow::Result<Option<(String, KeySource)>> {
    pick_key(provider, env(provider.env_var), || {
        match store.get(&account_for(provider.id)) {
            // A host without any keychain (a server, a container) has no saved key there.
            Err(e) if super::secrets::is_no_keychain(&e) => Ok(None),
            saved => saved,
        }
    })
}

/// What a failed key read says. The usual timeout text offers the env variable, which a custom
/// endpoint does not get while the saved key cannot be read.
pub fn key_read_error(provider: &ProviderInfo, e: &anyhow::Error) -> String {
    let var = provider.env_var;
    if super::secrets::is_keychain_timeout(e) && provider.needs_base_url() {
        return format!("macOS is waiting for permission to read the saved key from the keychain; approve the dialog, or run `pipishrimp login` (${var} is not used for a custom endpoint while the saved key cannot be read)");
    }
    e.to_string().replace("<PROVIDER>_API_KEY", var)
}

/// Why the saved key could not be read, and what to do about it.
fn store_error(provider: &ProviderInfo, e: anyhow::Error) -> String {
    if super::secrets::is_keychain_timeout(&e) {
        return key_read_error(provider, &e);
    }
    let var = provider.env_var;
    let fix = if provider.needs_base_url() {
        format!("allow access / unlock the keychain, or run `pipishrimp login` (${var} is not sent to a custom endpoint while the saved key cannot be read)")
    } else {
        format!("allow access / unlock the keychain, or set {var}, or run `pipishrimp login`")
    };
    format!(
        "cannot read the saved API key for '{}': {e}\n{fix}",
        provider.id
    )
}

#[derive(Debug, PartialEq)]
pub enum ResolveError {
    /// Nothing configured: point the user at `pipishrimp login`.
    NotConfigured(String),
    Invalid(String),
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured(m) | Self::Invalid(m) => f.write_str(m),
        }
    }
}

pub fn resolve(
    ov: &Overrides,
    cfg: Option<&Config>,
    env: &dyn Fn(&str) -> Option<String>,
    store: &dyn SecretStore,
) -> Result<Resolved, ResolveError> {
    let hint = "run `pipishrimp login` to configure a provider";
    let id = ov
        .provider
        .clone()
        .or_else(|| cfg.and_then(|c| c.provider.clone()))
        .ok_or_else(|| {
            let extra = env_key_hint(env)
                .map(|h| format!("\n{h}"))
                .unwrap_or_default();
            ResolveError::NotConfigured(format!("no provider configured; {hint}{extra}"))
        })?;
    let provider = providers::find(&id)
        .ok_or_else(|| ResolveError::Invalid(format!("unknown provider '{id}'")))?;
    // Saved model/base URL only apply to the saved provider.
    let saved = cfg.filter(|c| c.provider.as_deref() == Some(provider.id));
    let base_url = ov
        .base_url
        .clone()
        .or_else(|| saved.and_then(|c| c.base_url.clone()))
        .unwrap_or_else(|| provider.base_url.to_string());
    if base_url.is_empty() {
        return Err(ResolveError::Invalid(format!(
            "provider '{}' needs --base-url (or run `pipishrimp login`)",
            provider.id
        )));
    }
    if !super::state::has_http_scheme(&base_url) {
        return Err(ResolveError::Invalid(
            "the base URL must start with https:// (or http://); check --base-url or `pipishrimp config show`"
                .into(),
        ));
    }
    let model = ov
        .model
        .clone()
        .or_else(|| saved.and_then(|c| c.model.clone()))
        .or_else(|| provider.models.first().map(|m| m.to_string()))
        .ok_or_else(|| ResolveError::Invalid("no model configured; pass --model".into()))?;
    let api_key = find_key(provider, env, store)
        .map_err(|e| ResolveError::Invalid(store_error(provider, e)))?
        .map(|(k, _)| k)
        .ok_or_else(|| {
            ResolveError::NotConfigured(format!(
                "no API key for '{}': set {} or {hint}",
                provider.id, provider.env_var
            ))
        })?;
    Ok(Resolved {
        provider,
        base_url,
        model,
        api_key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onboarding::secrets::MemorySecretStore;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn nothing_configured() {
        let r = resolve(
            &Overrides::default(),
            None,
            &no_env,
            &MemorySecretStore::default(),
        );
        assert!(matches!(r, Err(ResolveError::NotConfigured(m)) if m.contains("pipishrimp login")));
    }

    #[test]
    fn an_exported_key_is_mentioned_but_not_used() {
        let env = |k: &str| (k == "ANTHROPIC_API_KEY").then(|| "sk-env-secret".to_string());
        match resolve(
            &Overrides::default(),
            None,
            &env,
            &MemorySecretStore::default(),
        ) {
            Err(ResolveError::NotConfigured(m)) => {
                assert!(m.contains("config set provider anthropic"), "{m}");
                assert!(!m.contains("sk-env-secret"), "{m}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_base_url_scheme_is_case_insensitive() {
        let ov = Overrides {
            provider: Some("openai".into()),
            base_url: Some("HTTP://127.0.0.1:38417".into()),
            ..Default::default()
        };
        let env = |k: &str| (k == "OPENAI_API_KEY").then(|| "fake".to_string());
        let r = resolve(&ov, None, &env, &MemorySecretStore::default());
        assert!(r.is_ok(), "{r:?}");
    }

    #[test]
    fn a_base_url_without_a_scheme_is_refused() {
        let ov = Overrides {
            provider: Some("openai".into()),
            base_url: Some("api.example.com/v1".into()),
            ..Default::default()
        };
        let r = resolve(&ov, None, &no_env, &MemorySecretStore::default());
        assert!(matches!(r, Err(ResolveError::Invalid(m)) if m.contains("https://")));
    }

    #[test]
    fn keychain_timeout_is_reported_not_swallowed() {
        use crate::onboarding::secrets::{KeychainTimeout, SecretStore};
        struct Hung;
        impl SecretStore for Hung {
            fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
                Err(KeychainTimeout.into())
            }
            fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn delete(&self, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }
        let ov = Overrides {
            provider: Some("anthropic".into()),
            ..Default::default()
        };
        match resolve(&ov, None, &no_env, &Hung) {
            Err(ResolveError::Invalid(m)) => {
                assert!(
                    m.contains("macOS is waiting for permission")
                        && m.contains("ANTHROPIC_API_KEY"),
                    "{m}"
                )
            }
            _ => panic!("expected Invalid"),
        }
        // env var bypasses the store entirely
        let env = |k: &str| (k == "ANTHROPIC_API_KEY").then(|| "sk".to_string());
        assert!(resolve(&ov, None, &env, &Hung).is_ok());
    }

    /// A keychain whose dialog was denied.
    struct Denied;
    impl SecretStore for Denied {
        fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
            anyhow::bail!("OS keychain unavailable: denied")
        }
        fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn delete(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn custom(id: &str) -> Overrides {
        Overrides {
            provider: Some(id.into()),
            base_url: Some("https://proxy.test/v1".into()),
            model: Some("m".into()),
        }
    }

    #[test]
    fn a_custom_endpoint_gets_its_saved_key_not_the_shared_env_key() {
        for id in ["openai-compatible", "anthropic-compatible"] {
            let env = |_: &str| Some("sk-official".to_string());
            let store = MemorySecretStore::default();
            store.set(&account_for(id), "sk-proxy").unwrap();
            let r = resolve(&custom(id), None, &env, &store).unwrap();
            assert_eq!(r.api_key, "sk-proxy");
            // nothing saved: the variable is the way to give the key
            let r = resolve(&custom(id), None, &env, &MemorySecretStore::default()).unwrap();
            assert_eq!(r.api_key, "sk-official");
            match resolve(&custom(id), None, &env, &Denied) {
                Err(ResolveError::Invalid(m)) => {
                    assert!(m.contains("denied") && !m.contains("sk-official"), "{m}")
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn a_host_without_a_keychain_can_give_a_custom_endpoint_its_key_by_variable() {
        struct NoService;
        impl SecretStore for NoService {
            fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
                Err(super::super::secrets::NoKeychain("no secret service".into()).into())
            }
            fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn delete(&self, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }
        let env = |_: &str| Some("sk-proxy".to_string());
        let r = resolve(&custom("openai-compatible"), None, &env, &NoService).unwrap();
        assert_eq!(r.api_key, "sk-proxy");
        assert!(resolve(&custom("openai-compatible"), None, &no_env, &NoService).is_err());
    }

    #[test]
    fn a_host_without_a_keychain_and_no_key_is_not_configured() {
        struct NoService;
        impl SecretStore for NoService {
            fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
                Err(super::super::secrets::NoKeychain("no secret service".into()).into())
            }
            fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn delete(&self, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }
        let ov = Overrides {
            provider: Some("anthropic".into()),
            ..Default::default()
        };
        let r = resolve(&ov, None, &no_env, &NoService);
        assert!(
            matches!(&r, Err(ResolveError::NotConfigured(m)) if m.contains("ANTHROPIC_API_KEY")),
            "{r:?}"
        );
    }

    #[test]
    fn a_timeout_on_a_custom_endpoint_does_not_suggest_the_env_variable() {
        struct Hung;
        impl SecretStore for Hung {
            fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
                Err(crate::onboarding::secrets::KeychainTimeout.into())
            }
            fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn delete(&self, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }
        for id in ["openai-compatible", "anthropic-compatible"] {
            match resolve(&custom(id), None, &no_env, &Hung) {
                Err(ResolveError::Invalid(m)) => assert!(
                    m.contains("pipishrimp login")
                        && m.contains("is not used")
                        && !m.contains("or set "),
                    "{m}"
                ),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn a_denied_keychain_is_not_reported_as_a_missing_key() {
        let ov = Overrides {
            provider: Some("anthropic".into()),
            ..Default::default()
        };
        match resolve(&ov, None, &no_env, &Denied) {
            Err(ResolveError::Invalid(m)) => assert!(
                m.contains("denied")
                    && m.contains("ANTHROPIC_API_KEY")
                    && m.contains("pipishrimp login"),
                "{m}"
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn env_only_with_flag_provider() {
        let ov = Overrides {
            provider: Some("openai".into()),
            ..Default::default()
        };
        let env = |k: &str| (k == "OPENAI_API_KEY").then(|| "sk-env".to_string());
        let r = resolve(&ov, None, &env, &MemorySecretStore::default()).unwrap();
        assert_eq!(r.api_key, "sk-env");
        assert_eq!(r.model, super::providers::find("openai").unwrap().models[0]);
        assert_eq!(r.base_url, "https://api.openai.com/v1");
    }

    #[test]
    fn saved_config_and_keychain() {
        let store = MemorySecretStore::default();
        store.set(&account_for("deepseek"), "sk-saved").unwrap();
        let cfg = Config {
            provider: Some("deepseek".into()),
            base_url: None,
            model: Some("deepseek-reasoner".into()),
            effort: None,
            mouse: false,
            orchestrator: None,
            plugins: None,
        };
        let r = resolve(&Overrides::default(), Some(&cfg), &no_env, &store).unwrap();
        assert_eq!(
            (r.model.as_str(), r.api_key.as_str()),
            ("deepseek-reasoner", "sk-saved")
        );
        // Overriding the provider ignores saved model.
        let ov = Overrides {
            provider: Some("openai".into()),
            ..Default::default()
        };
        let env = |k: &str| (k == "OPENAI_API_KEY").then(|| "x".to_string());
        assert_eq!(
            resolve(&ov, Some(&cfg), &env, &store).unwrap().model,
            super::providers::find("openai").unwrap().models[0]
        );
    }

    #[test]
    fn compat_requires_base_url() {
        let ov = Overrides {
            provider: Some("openai-compatible".into()),
            ..Default::default()
        };
        let env = |_: &str| Some("k".to_string());
        let r = resolve(&ov, None, &env, &MemorySecretStore::default());
        assert!(matches!(r, Err(ResolveError::Invalid(_))));
        let ov = Overrides {
            base_url: Some("https://x.test/v1".into()),
            model: Some("m".into()),
            ..ov
        };
        assert!(resolve(&ov, None, &env, &MemorySecretStore::default()).is_ok());
    }
}
