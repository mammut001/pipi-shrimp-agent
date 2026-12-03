//! API key storage. Primary: OS keychain, service `com.pipishrimp.agent`
//! (same as the desktop app's `secure_storage`), account
//! `provider-api-key:<provider-id>`. Fallback only when the keychain is
//! unavailable: a 0600 file `<config dir>/secrets.toml`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

pub const KEYCHAIN_SERVICE: &str = "com.pipishrimp.agent";

pub fn account_for(provider_id: &str) -> String {
    format!("provider-api-key:{provider_id}")
}

pub trait SecretStore: Send + Sync {
    fn get(&self, account: &str) -> anyhow::Result<Option<String>>;
    fn set(&self, account: &str, value: &str) -> anyhow::Result<()>;
    fn delete(&self, account: &str) -> anyhow::Result<()>;
}

#[derive(Default)]
pub struct MemorySecretStore(Mutex<HashMap<String, String>>);

impl SecretStore for MemorySecretStore {
    fn get(&self, a: &str) -> anyhow::Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(a).cloned())
    }
    fn set(&self, a: &str, v: &str) -> anyhow::Result<()> {
        self.0.lock().unwrap().insert(a.into(), v.into());
        Ok(())
    }
    fn delete(&self, a: &str) -> anyhow::Result<()> {
        self.0.lock().unwrap().remove(a);
        Ok(())
    }
}

pub struct KeyringStore;

impl SecretStore for KeyringStore {
    fn get(&self, a: &str) -> anyhow::Result<Option<String>> {
        match keyring::Entry::new(KEYCHAIN_SERVICE, a)?.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("OS keychain unavailable: {e}")),
        }
    }
    fn set(&self, a: &str, v: &str) -> anyhow::Result<()> {
        keyring::Entry::new(KEYCHAIN_SERVICE, a)?
            .set_password(v)
            .map_err(|e| anyhow::anyhow!("could not save to OS keychain: {e}"))
    }
    fn delete(&self, a: &str) -> anyhow::Result<()> {
        match keyring::Entry::new(KEYCHAIN_SERVICE, a)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(anyhow::anyhow!("could not delete from OS keychain: {e}")),
        }
    }
}

/// Plain 0600 TOML file; last resort (headless Linux without a secret service).
pub struct FileSecretStore {
    pub path: PathBuf,
}

impl FileSecretStore {
    fn read(&self) -> anyhow::Result<HashMap<String, String>> {
        match std::fs::read_to_string(&self.path) {
            Ok(s) => Ok(toml::from_str(&s)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
            Err(e) => Err(e.into()),
        }
    }
    fn write(&self, m: &HashMap<String, String>) -> anyhow::Result<()> {
        if let Some(p) = self.path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let body = toml::to_string_pretty(m)?;
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&self.path)?;
            f.write_all(body.as_bytes())?;
        }
        #[cfg(not(unix))]
        std::fs::write(&self.path, body)?;
        Ok(())
    }
}

impl SecretStore for FileSecretStore {
    fn get(&self, a: &str) -> anyhow::Result<Option<String>> {
        Ok(self.read()?.get(a).cloned())
    }
    fn set(&self, a: &str, v: &str) -> anyhow::Result<()> {
        let mut m = self.read()?;
        m.insert(a.into(), v.into());
        self.write(&m)
    }
    fn delete(&self, a: &str) -> anyhow::Result<()> {
        let mut m = self.read()?;
        m.remove(a);
        self.write(&m)
    }
}

/// Tries `primary`; falls back to `fallback` when the primary errors.
pub struct FallbackStore {
    pub primary: Box<dyn SecretStore>,
    pub fallback: Box<dyn SecretStore>,
}

impl SecretStore for FallbackStore {
    fn get(&self, a: &str) -> anyhow::Result<Option<String>> {
        match self.primary.get(a) {
            Ok(Some(v)) => Ok(Some(v)),
            _ => self.fallback.get(a),
        }
    }
    fn set(&self, a: &str, v: &str) -> anyhow::Result<()> {
        match self.primary.set(a, v) {
            Ok(()) => Ok(()),
            Err(e1) => self.fallback.set(a, v).map_err(|e2| {
                anyhow::anyhow!("could not store the API key securely ({e1}); fallback file failed: {e2}")
            }),
        }
    }
    fn delete(&self, a: &str) -> anyhow::Result<()> {
        let r1 = self.primary.delete(a);
        let r2 = self.fallback.delete(a);
        r1.and(r2)
    }
}

pub fn default_store() -> Box<dyn SecretStore> {
    let path = super::config::config_dir()
        .map(|d| d.join("secrets.toml"))
        .unwrap_or_else(|| PathBuf::from("pipishrimp-secrets.toml"));
    Box::new(FallbackStore {
        primary: Box::new(KeyringStore),
        fallback: Box::new(FileSecretStore { path }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_roundtrip() {
        let s = MemorySecretStore::default();
        let a = account_for("openai");
        assert_eq!(a, "provider-api-key:openai");
        assert_eq!(s.get(&a).unwrap(), None);
        s.set(&a, "sk-1").unwrap();
        assert_eq!(s.get(&a).unwrap().as_deref(), Some("sk-1"));
        s.delete(&a).unwrap();
        assert_eq!(s.get(&a).unwrap(), None);
    }

    #[test]
    fn file_roundtrip_and_mode() {
        let dir = tempfile::tempdir().unwrap();
        let s = FileSecretStore { path: dir.path().join("secrets.toml") };
        s.set("provider-api-key:x", "k").unwrap();
        assert_eq!(s.get("provider-api-key:x").unwrap().as_deref(), Some("k"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&s.path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    struct Broken;
    impl SecretStore for Broken {
        fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
            anyhow::bail!("no keychain")
        }
        fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
            anyhow::bail!("no keychain")
        }
        fn delete(&self, _: &str) -> anyhow::Result<()> {
            anyhow::bail!("no keychain")
        }
    }

    #[test]
    fn fallback_used_when_primary_broken() {
        let s = FallbackStore {
            primary: Box::new(Broken),
            fallback: Box::new(MemorySecretStore::default()),
        };
        s.set("a", "v").unwrap();
        assert_eq!(s.get("a").unwrap().as_deref(), Some("v"));
    }
}
