//! API key storage. Primary: OS keychain, service `com.pipishrimp.agent`
//! (same as the desktop app's `secure_storage`), account
//! `provider-api-key:<provider-id>`. Fallback only when the keychain is
//! unavailable: a 0600 file `<config dir>/secrets.toml`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const KEYCHAIN_SERVICE: &str = "com.pipishrimp.agent";

pub fn account_for(provider_id: &str) -> String {
    format!("provider-api-key:{provider_id}")
}

pub trait SecretStore: Send + Sync {
    fn get(&self, account: &str) -> anyhow::Result<Option<String>>;
    fn set(&self, account: &str, value: &str) -> anyhow::Result<()>;
    fn delete(&self, account: &str) -> anyhow::Result<()>;
    /// The plain file that holds this account's secret, when it is not in the OS keychain.
    fn file_location(&self, _account: &str) -> Option<PathBuf> {
        None
    }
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
            // No secret service at all (headless Linux).
            #[cfg(target_os = "linux")]
            Err(e @ keyring::Error::PlatformFailure(_)) => Err(NoKeychain(e.to_string()).into()),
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
            #[cfg(target_os = "linux")]
            Err(e @ keyring::Error::PlatformFailure(_)) => Err(NoKeychain(e.to_string()).into()),
            Err(e) => Err(anyhow::anyhow!("could not delete from OS keychain: {e}")),
        }
    }
}

/// Marker error: this host has no OS keychain to ask.
#[derive(Debug)]
pub struct NoKeychain(pub String);

impl std::fmt::Display for NoKeychain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OS keychain unavailable: {}", self.0)
    }
}

impl std::error::Error for NoKeychain {}

/// True when `e` says there is no OS keychain.
pub fn is_no_keychain(e: &anyhow::Error) -> bool {
    e.downcast_ref::<NoKeychain>().is_some()
}

/// Plain 0600 TOML file; last resort (headless Linux without a secret service).
pub struct FileSecretStore {
    pub path: PathBuf,
}

impl FileSecretStore {
    fn read(&self) -> anyhow::Result<HashMap<String, String>> {
        match std::fs::read_to_string(&self.path) {
            // Only the message: the parser's full text quotes the line, which may hold a key.
            Ok(s) => toml::from_str(&s).map_err(|e| {
                anyhow::anyhow!("{} is not valid: {}", self.path.display(), e.message())
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
            Err(e) => Err(e.into()),
        }
    }
    fn write(&self, m: &HashMap<String, String>) -> anyhow::Result<()> {
        let body = toml::to_string_pretty(m)?;
        // Replaced in one step and always 0600 (a plain truncate-and-write loses the keys on a
        // crash and keeps whatever mode an older file had).
        super::config::write_atomic(&self.path, body.as_bytes(), true)
    }
}

impl SecretStore for FileSecretStore {
    fn file_location(&self, a: &str) -> Option<PathBuf> {
        matches!(self.get(a), Ok(Some(_))).then(|| self.path.clone())
    }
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

/// Tries `primary`, then `fallback`. A primary error is returned when the fallback has no value:
/// "could not read" is not "nothing stored".
pub struct FallbackStore {
    pub primary: Box<dyn SecretStore>,
    pub fallback: Box<dyn SecretStore>,
}

impl SecretStore for FallbackStore {
    fn file_location(&self, a: &str) -> Option<PathBuf> {
        match self.primary.get(a) {
            Ok(Some(_)) => None,
            _ => self.fallback.file_location(a),
        }
    }
    fn get(&self, a: &str) -> anyhow::Result<Option<String>> {
        match self.primary.get(a) {
            Ok(Some(v)) => Ok(Some(v)),
            Ok(None) => self.fallback.get(a),
            Err(e) => match self.fallback.get(a) {
                Ok(Some(v)) => Ok(Some(v)),
                // With no keychain the file is the only place: its own error is the one.
                Err(file) if is_no_keychain(&e) => Err(file),
                _ => Err(e),
            },
        }
    }
    fn set(&self, a: &str, v: &str) -> anyhow::Result<()> {
        match self.primary.set(a, v) {
            Ok(()) => Ok(()),
            Err(e1) => self.fallback.set(a, v).map_err(|e2| {
                anyhow::anyhow!(
                    "could not store the API key securely ({e1}); fallback file failed: {e2}"
                )
            }),
        }
    }
    fn delete(&self, a: &str) -> anyhow::Result<()> {
        let had_fallback = matches!(self.fallback.get(a), Ok(Some(_)));
        let r1 = self.primary.delete(a);
        let r2 = self.fallback.delete(a);
        match (r1, r2) {
            (Ok(()), Ok(())) => Ok(()),
            // On headless hosts the keychain errors even though the key lived only in fallback.
            // With no keychain at all there is nothing in it to leave behind.
            (Err(e), Ok(())) if had_fallback || is_no_keychain(&e) => Ok(()),
            (Err(e1), _) => Err(e1),
            (Ok(()), Err(e2)) => Err(e2),
        }
    }
}

/// Used as the fallback store when no config directory exists so secrets are
/// never written into the current working directory.
struct NoConfigDirStore;

impl SecretStore for NoConfigDirStore {
    // Nothing was ever stored here: a key from the keychain or the environment still works.
    fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
        Err(anyhow::anyhow!(
            "no config directory available (set PIPISHRIMP_CONFIG_DIR)"
        ))
    }
    fn delete(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

fn fallback_store_for(config_dir: Option<PathBuf>) -> Box<dyn SecretStore> {
    match config_dir {
        Some(d) => Box::new(FileSecretStore {
            path: d.join("secrets.toml"),
        }),
        None => Box::new(NoConfigDirStore),
    }
}

pub fn default_store() -> Box<dyn SecretStore> {
    Box::new(TimeoutStore::new(
        Arc::new(FallbackStore {
            primary: Box::new(KeyringStore),
            fallback: fallback_store_for(super::config::config_dir()),
        }),
        KEYCHAIN_TIMEOUT,
    ))
}

/// How long a keychain call may take before we assume the OS is waiting on a
/// permission dialog.
pub const KEYCHAIN_TIMEOUT: Duration = Duration::from_secs(8);

/// Marker error: the secret store did not answer in time.
#[derive(Debug)]
pub struct KeychainTimeout;

pub const KEYCHAIN_TIMEOUT_MSG: &str = "macOS is waiting for permission to read the saved key from the keychain; approve the dialog, or set <PROVIDER>_API_KEY";

impl std::fmt::Display for KeychainTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(KEYCHAIN_TIMEOUT_MSG)
    }
}

impl std::error::Error for KeychainTimeout {}

/// True when `e` came from [`TimeoutStore`] timing out.
pub fn is_keychain_timeout(e: &anyhow::Error) -> bool {
    e.downcast_ref::<KeychainTimeout>().is_some()
}

/// Runs every call of `inner` on a worker thread and gives up after `timeout`,
/// so a blocked keychain prompt can never hang the CLI with no output. The
/// stuck worker thread is abandoned (the process exits anyway).
pub struct TimeoutStore {
    inner: Arc<dyn SecretStore>,
    timeout: Duration,
}

impl TimeoutStore {
    pub fn new(inner: Arc<dyn SecretStore>, timeout: Duration) -> Self {
        Self { inner, timeout }
    }

    fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&dyn SecretStore) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let (tx, rx) = std::sync::mpsc::channel();
        let inner = self.inner.clone();
        std::thread::spawn(move || {
            let _ = tx.send(f(inner.as_ref()));
        });
        match rx.recv_timeout(self.timeout) {
            Ok(r) => r,
            Err(_) => Err(KeychainTimeout.into()),
        }
    }
}

impl SecretStore for TimeoutStore {
    fn file_location(&self, a: &str) -> Option<PathBuf> {
        let a = a.to_string();
        self.call(move |s| Ok(s.file_location(&a))).ok().flatten()
    }
    fn get(&self, a: &str) -> anyhow::Result<Option<String>> {
        let a = a.to_string();
        self.call(move |s| s.get(&a))
    }
    fn set(&self, a: &str, v: &str) -> anyhow::Result<()> {
        let (a, v) = (a.to_string(), v.to_string());
        self.call(move |s| s.set(&a, &v))
    }
    fn delete(&self, a: &str) -> anyhow::Result<()> {
        let a = a.to_string();
        self.call(move |s| s.delete(&a))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Blocking(Mutex<std::sync::mpsc::Receiver<()>>);
    impl SecretStore for Blocking {
        fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
            let _ = self.0.lock().unwrap().recv(); // blocks until the test drops the sender
            Ok(None)
        }
        fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
            let _ = self.0.lock().unwrap().recv();
            Ok(())
        }
        fn delete(&self, _: &str) -> anyhow::Result<()> {
            let _ = self.0.lock().unwrap().recv();
            Ok(())
        }
    }

    #[test]
    fn timeout_store_gives_up_on_blocked_backend() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let s = TimeoutStore::new(
            Arc::new(Blocking(Mutex::new(rx))),
            Duration::from_millis(100),
        );
        let t = std::time::Instant::now();
        let e = s.get("a").unwrap_err();
        assert!(is_keychain_timeout(&e), "{e}");
        assert!(e.to_string().contains("macOS is waiting for permission"));
        assert!(t.elapsed() < Duration::from_secs(3));
        assert!(is_keychain_timeout(&s.set("a", "b").unwrap_err()));
        assert!(is_keychain_timeout(&s.delete("a").unwrap_err()));
        drop(tx);
    }

    #[test]
    fn timeout_store_passes_through_fast_backends() {
        let s = TimeoutStore::new(
            Arc::new(MemorySecretStore::default()),
            Duration::from_secs(5),
        );
        s.set("a", "v").unwrap();
        assert_eq!(s.get("a").unwrap().as_deref(), Some("v"));
        s.delete("a").unwrap();
        assert_eq!(s.get("a").unwrap(), None);
    }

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
        let s = FileSecretStore {
            path: dir.path().join("secrets.toml"),
        };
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
    fn file_location_names_the_fallback_file_only_when_it_holds_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.toml");
        let s = FallbackStore {
            primary: Box::new(Broken),
            fallback: Box::new(FileSecretStore { path: path.clone() }),
        };
        assert_eq!(s.file_location("a"), None);
        s.set("a", "v").unwrap();
        assert_eq!(s.file_location("a"), Some(path.clone()));
        let keychain = MemorySecretStore::default();
        keychain.set("a", "v").unwrap();
        let s = FallbackStore {
            primary: Box::new(keychain),
            fallback: Box::new(FileSecretStore { path }),
        };
        assert_eq!(s.file_location("a"), None);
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

    #[test]
    fn a_keychain_error_is_not_read_as_no_key() {
        let s = FallbackStore {
            primary: Box::new(Broken),
            fallback: Box::new(MemorySecretStore::default()),
        };
        assert!(s.get("a").unwrap_err().to_string().contains("no keychain"));
        let s = FallbackStore {
            primary: Box::new(MemorySecretStore::default()),
            fallback: Box::new(MemorySecretStore::default()),
        };
        assert_eq!(s.get("a").unwrap(), None);
        s.fallback.set("a", "v").unwrap();
        assert_eq!(s.get("a").unwrap().as_deref(), Some("v"));
    }

    #[test]
    fn without_a_keychain_a_broken_secrets_file_is_reported() {
        struct NoService;
        impl SecretStore for NoService {
            fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
                Err(NoKeychain("no secret service".into()).into())
            }
            fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn delete(&self, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.toml");
        std::fs::write(&path, "a = sk-HIDDEN\n").unwrap();
        let s = FallbackStore {
            primary: Box::new(NoService),
            fallback: Box::new(FileSecretStore { path }),
        };
        let e = s.get("a").unwrap_err();
        assert!(!is_no_keychain(&e));
        let text = e.to_string();
        assert!(
            text.contains("secrets.toml") && !text.contains("HIDDEN"),
            "{text}"
        );
    }

    #[test]
    fn without_a_keychain_deleting_a_key_that_was_never_stored_succeeds() {
        struct NoService;
        impl SecretStore for NoService {
            fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
                Err(NoKeychain("no secret service".into()).into())
            }
            fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
                Err(NoKeychain("no secret service".into()).into())
            }
            fn delete(&self, _: &str) -> anyhow::Result<()> {
                Err(NoKeychain("no secret service".into()).into())
            }
        }
        let s = FallbackStore {
            primary: Box::new(NoService),
            fallback: Box::new(MemorySecretStore::default()),
        };
        s.delete("a").unwrap();
    }

    #[test]
    fn fallback_delete_handles_broken_primary_without_losing_keychain_guarantee() {
        let s = FallbackStore {
            primary: Box::new(Broken),
            fallback: Box::new(MemorySecretStore::default()),
        };
        // No fallback entry: a key may still exist in the keychain, so delete must fail.
        assert!(s.delete("a").is_err());

        // Stored in fallback: deleting it succeeds even when the keychain is unavailable.
        s.set("a", "v").unwrap();
        assert!(s.delete("a").is_ok());
        assert_eq!(s.fallback.get("a").unwrap(), None);

        // If deleting the fallback itself fails, delete must fail.
        struct HasEntryDeleteFails;
        impl SecretStore for HasEntryDeleteFails {
            fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
                Ok(Some("v".into()))
            }
            fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn delete(&self, _: &str) -> anyhow::Result<()> {
                anyhow::bail!("read-only secrets.toml")
            }
        }
        let s = FallbackStore {
            primary: Box::new(Broken),
            fallback: Box::new(HasEntryDeleteFails),
        };
        assert!(s.delete("a").is_err());
        let s = FallbackStore {
            primary: Box::new(MemorySecretStore::default()),
            fallback: Box::new(HasEntryDeleteFails),
        };
        assert!(s.delete("a").is_err());
    }

    #[test]
    fn fallback_store_without_config_dir_fails_instead_of_writing_to_cwd() {
        let s = fallback_store_for(None);
        let err = s.set("a", "secret").unwrap_err().to_string();
        assert!(err.contains("PIPISHRIMP_CONFIG_DIR"), "{err}");
        assert_eq!(s.get("a").unwrap(), None);
        s.delete("a").unwrap();
    }
}
