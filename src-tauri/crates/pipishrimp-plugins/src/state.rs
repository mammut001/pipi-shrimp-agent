//! Locations and persisted state: `<config dir>/plugins.toml`,
//! `<config dir>/plugins.lock`, packages under `<data dir>/plugins/<name>/<version>/`.

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl Paths {
    /// `PIPISHRIMP_CONFIG_DIR` / `PIPI_SHRIMP_DATA_DIR`, else the platform dirs
    /// (same conventions as the CLI config and the engine database).
    pub fn from_env() -> Option<Paths> {
        let config_dir = match std::env::var("PIPISHRIMP_CONFIG_DIR") {
            Ok(d) if !d.is_empty() => PathBuf::from(d),
            _ => dirs::config_dir()?.join("pipishrimp"),
        };
        let data_dir = match std::env::var("PIPI_SHRIMP_DATA_DIR") {
            Ok(d) if !d.is_empty() => PathBuf::from(d),
            _ => dirs::data_local_dir()?.join("pipi-shrimp-agent"),
        };
        Some(Paths {
            config_dir,
            data_dir,
        })
    }

    pub fn state_file(&self) -> PathBuf {
        self.config_dir.join("plugins.toml")
    }
    pub fn lock_file(&self) -> PathBuf {
        self.config_dir.join("plugins.lock")
    }
    pub fn plugins_dir(&self) -> PathBuf {
        self.data_dir.join("plugins")
    }
    /// `<data dir>/plugins/.cache` (registry index cache; never a valid plugin name).
    pub fn cache_dir(&self) -> PathBuf {
        self.plugins_dir().join(".cache")
    }
    pub fn index_cache_file(&self) -> PathBuf {
        self.cache_dir().join("index.json")
    }
    /// Scratch space for downloads/extraction, on the same filesystem as the plugins.
    pub fn tmp_dir(&self) -> PathBuf {
        self.plugins_dir().join(".tmp")
    }
    pub fn plugin_dir(&self, name: &str) -> PathBuf {
        self.plugins_dir().join(name)
    }
    pub fn version_dir(&self, name: &str, version: &str) -> PathBuf {
        self.plugin_dir(name).join(version)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PluginState {
    pub enabled: bool,
    /// Pinned (active) version: the directory under `<data>/plugins/<name>/`.
    pub version: String,
    /// The user's values for variables the manifest's `permissions.env` names
    /// (`pipishrimp plugin env`): passed to the plugin's processes instead of the parent's.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct StateFile {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<String, PluginState>,
    /// `[suggestions] dismissed = [...]`: plugins the user said no to when offered.
    #[serde(default, skip_serializing_if = "SuggestionsState::is_empty")]
    pub suggestions: SuggestionsState,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SuggestionsState {
    #[serde(default)]
    pub dismissed: Vec<String>,
}

impl SuggestionsState {
    pub fn is_empty(&self) -> bool {
        self.dismissed.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LockEntry {
    pub name: String,
    pub version: String,
    pub sha256: String,
    pub source: String,
    /// Dev install via `--link`: the checksum is recorded but not enforced.
    #[serde(default)]
    pub linked: bool,
    /// sha256 of the downloaded `.tar.gz` (registry installs only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_sha256: Option<String>,
    /// Id of the trusted key that verified the downloaded archive at install time (registry
    /// installs under a signature policy only). Absent: not verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_by: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LockFile {
    #[serde(default, rename = "plugin")]
    pub plugins: Vec<LockEntry>,
}

impl LockFile {
    pub fn find(&self, name: &str, version: &str) -> Option<&LockEntry> {
        self.plugins
            .iter()
            .find(|e| e.name == name && e.version == version)
    }
    fn sort(&mut self) {
        self.plugins
            .sort_by(|a, b| (&a.name, &a.version).cmp(&(&b.name, &b.version)));
    }
}

fn read_toml<T: Default + for<'de> Deserialize<'de>>(path: &Path, what: &str) -> Result<T> {
    match fs::read_to_string(path) {
        Ok(s) if s.trim().is_empty() => Ok(T::default()),
        Ok(s) => toml::from_str(&s).map_err(|e| {
            anyhow!(
                "{what} {} is corrupted ({}); fix it by hand or delete it (installed plugins stay on disk)",
                path.display(),
                e.message()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => bail!("cannot read {what} {}: {e}", path.display()),
    }
}

pub fn load_state(paths: &Paths) -> Result<StateFile> {
    read_toml(&paths.state_file(), "plugin state file")
}

pub fn load_lock(paths: &Paths) -> Result<LockFile> {
    read_toml(&paths.lock_file(), "plugin lock file")
}

thread_local! {
    /// How many `StateLock`s this thread holds (taking one inside another must not wait on itself).
    static LOCK_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How long `lock_state` waits for another process before giving up.
const LOCK_WAIT: Duration = Duration::from_secs(30);

#[cfg(test)]
static LOCK_WAITERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
thread_local! {
    // Only the test that sets this (on its own thread) is counted. Other tests block on their
    // own lock files at the same time; a process-wide counter would let them wake each other.
    static COUNT_THIS_WAIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Counts a thread blocked in `wait_exclusive` so a test can write the state file only after
/// the other thread is waiting, not before it has read anything.
#[cfg(test)]
struct WaitFlag {
    counted: bool,
}
#[cfg(not(test))]
struct WaitFlag;

impl WaitFlag {
    fn arm() -> Self {
        #[cfg(test)]
        {
            let counted = COUNT_THIS_WAIT.with(|c| c.get());
            if counted {
                LOCK_WAITERS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            Self { counted }
        }
        #[cfg(not(test))]
        Self
    }
}

#[cfg(test)]
impl Drop for WaitFlag {
    fn drop(&mut self) {
        if self.counted {
            LOCK_WAITERS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

fn lock_file_path(paths: &Paths) -> PathBuf {
    // Kept forever. Deleting it would not release a lock another process still holds
    // (the kernel drops that when the process exits) and the next command would recreate it.
    paths.config_dir.join(".plugins.lock")
}

fn wait_label(wait: Duration) -> String {
    let ms = wait.as_millis();
    if ms >= 1000 && ms.is_multiple_of(1000) {
        format!("{}s", ms / 1000)
    } else {
        format!("{ms}ms")
    }
}

fn wait_exclusive(file: &fs::File, path: &Path, wait: Duration) -> Result<()> {
    wait_exclusive_with(|| file.try_lock(), path, wait)
}

fn wait_exclusive_with(
    mut try_lock: impl FnMut() -> std::result::Result<(), std::fs::TryLockError>,
    path: &Path,
    wait: Duration,
) -> Result<()> {
    let start = std::time::Instant::now();
    let mut waiting: Option<WaitFlag> = None;
    loop {
        match try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {
                if waiting.is_none() {
                    waiting = Some(WaitFlag::arm());
                }
                if start.elapsed() >= wait {
                    bail!(
                        "timed out after {} waiting for the plugin state lock {} (another pipishrimp command is changing plugins)",
                        wait_label(wait),
                        path.display()
                    );
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            // Some network file systems do not support file locks; keep working unlocked.
            Err(std::fs::TryLockError::Error(e)) if e.kind() == std::io::ErrorKind::Unsupported => {
                return Ok(());
            }
            Err(std::fs::TryLockError::Error(e)) => {
                bail!("cannot lock the plugin state lock {}: {e}", path.display());
            }
        }
    }
}

/// Held while a command reads the plugin state/lock files, changes them and writes them back:
/// two `pipishrimp plugin ...` processes (or a TUI offer and a terminal) at the same time would
/// otherwise each write back a copy that lacks the other's change. An advisory lock on
/// `<config dir>/.plugins.lock`; released on drop. Taking it again on the same thread is free
/// (a second `flock` on a new descriptor in this thread would wait on the one we already hold).
#[must_use = "the lock is released when this is dropped"]
pub struct StateLock {
    file: Option<fs::File>,
}

pub fn lock_state(paths: &Paths) -> Result<StateLock> {
    lock_state_for(paths, LOCK_WAIT)
}

fn lock_state_for(paths: &Paths, wait: Duration) -> Result<StateLock> {
    let nested = LOCK_DEPTH.with(|d| d.get()) > 0;
    let file = if nested {
        None
    } else {
        let path = lock_file_path(paths);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| anyhow!("cannot open the plugin state lock {}: {e}", path.display()))?;
        wait_exclusive(&file, &path, wait)?;
        Some(file)
    };
    LOCK_DEPTH.with(|d| d.set(d.get() + 1));
    Ok(StateLock { file })
}

/// Bytes of `plugins.toml` and `plugins.lock` at one moment.
pub(crate) struct StateSnapshot {
    state: Option<String>,
    lock: Option<String>,
}

impl StateSnapshot {
    fn capture(paths: &Paths) -> Self {
        Self {
            state: fs::read_to_string(paths.state_file()).ok(),
            lock: fs::read_to_string(paths.lock_file()).ok(),
        }
    }

    pub(crate) fn restore(&self, paths: &Paths) {
        restore_bytes(&paths.state_file(), &self.state, atomic_write_private);
        restore_bytes(&paths.lock_file(), &self.lock, atomic_write);
    }
}

fn restore_bytes(path: &Path, content: &Option<String>, write: fn(&Path, &str) -> Result<()>) {
    match content {
        Some(c) => {
            let _ = write(path, c);
        }
        None => {
            let _ = fs::remove_file(path);
        }
    }
}

/// Lock, then copy the state files. The copy is taken after the lock so a rollback puts back
/// what was current when this command became the only writer, not a stale snapshot from before
/// it waited (that would delete a plugin another process installed in between).
pub(crate) fn lock_for_update(paths: &Paths) -> Result<(StateLock, StateSnapshot)> {
    let guard = lock_state(paths)?;
    Ok((guard, StateSnapshot::capture(paths)))
}

impl Drop for StateLock {
    fn drop(&mut self) {
        LOCK_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        if let Some(f) = self.file.take() {
            let _ = f.unlock();
        }
    }
}

/// Write via a temp file in the same directory, then rename.
pub fn atomic_write(path: &Path, content: &str) -> Result<()> {
    write_via_temp(path, content, false)
}

/// [`atomic_write`] for a file only its owner may read (`plugins.toml` holds `plugin env`
/// values). No effect on the mode outside unix.
fn atomic_write_private(path: &Path, content: &str) -> Result<()> {
    write_via_temp(path, content, true)
}

fn write_via_temp(path: &Path, content: &str, private: bool) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| anyhow!("no parent directory for {}", path.display()))?;
    fs::create_dir_all(dir)?;
    // Unique per call: two threads writing the same file at once must not share a temp file.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = dir.join(format!(
        ".{}.tmp-{}-{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("state"),
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    options
        .open(&tmp)
        .and_then(|mut f| std::io::Write::write_all(&mut f, content.as_bytes()))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        anyhow!("cannot replace {}: {e}", path.display())
    })
}

pub fn save_state(paths: &Paths, s: &StateFile) -> Result<()> {
    let body = format!(
        "# Managed by `pipishrimp plugin`. Safe to edit `enabled` by hand.\n{}",
        toml::to_string_pretty(s)?
    );
    atomic_write_private(&paths.state_file(), &body)
}

pub fn save_lock(paths: &Paths, l: &LockFile) -> Result<()> {
    let mut l = l.clone();
    l.sort();
    let body = format!(
        "# Managed by `pipishrimp plugin`. Do not edit.\n{}",
        toml::to_string_pretty(&l)?
    );
    atomic_write(&paths.lock_file(), &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_state_file_is_private_also_after_a_rollback() {
        use std::os::unix::fs::PermissionsExt as _;
        let t = tempfile::tempdir().unwrap();
        let p = Paths {
            config_dir: t.path().join("cfg"),
            data_dir: t.path().join("data"),
        };
        let mode = || fs::metadata(p.state_file()).unwrap().permissions().mode() & 0o777;
        save_state(&p, &StateFile::default()).unwrap();
        assert_eq!(mode(), 0o600);
        let snap = StateSnapshot::capture(&p);
        fs::remove_file(p.state_file()).unwrap();
        snap.restore(&p);
        assert_eq!(mode(), 0o600);
    }

    fn paths(t: &Path) -> Paths {
        Paths {
            config_dir: t.join("cfg"),
            data_dir: t.join("data"),
        }
    }

    #[test]
    fn concurrent_changes_are_not_lost_and_a_nested_lock_does_not_wait_on_itself() {
        let d = tempfile::tempdir().unwrap();
        let p = paths(d.path());
        {
            let _a = lock_state(&p).unwrap();
            let _b = lock_state(&p).unwrap(); // same thread: no deadlock
        }
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let p = p.clone();
                std::thread::spawn(move || {
                    for i in 0..15 {
                        let _l = lock_state(&p).unwrap();
                        let mut s = load_state(&p).unwrap();
                        s.plugins.insert(
                            format!("p{t}-{i}"),
                            PluginState {
                                enabled: true,
                                version: "1.0.0".into(),
                                env: Default::default(),
                            },
                        );
                        save_state(&p, &s).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(load_state(&p).unwrap().plugins.len(), 8 * 15);
    }

    #[test]
    fn roundtrip_and_missing() {
        let t = tempfile::tempdir().unwrap();
        let p = paths(t.path());
        assert!(load_state(&p).unwrap().plugins.is_empty());
        let mut s = StateFile::default();
        s.plugins.insert(
            "a".into(),
            PluginState {
                enabled: true,
                version: "1.0.0".into(),
                env: [("A_B".to_string(), "c d".to_string())].into(),
            },
        );
        save_state(&p, &s).unwrap();
        assert_eq!(load_state(&p).unwrap(), s);
        let l = LockFile {
            plugins: vec![LockEntry {
                name: "a".into(),
                version: "1.0.0".into(),
                sha256: "ab".into(),
                source: "/x".into(),
                linked: false,
                archive_sha256: None,
                verified_by: None,
            }],
        };
        save_lock(&p, &l).unwrap();
        assert_eq!(load_lock(&p).unwrap(), l);
        // no temp files left behind
        let left: Vec<_> = fs::read_dir(&p.config_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");
    }

    #[test]
    fn corrupted_state_is_an_error_not_a_panic() {
        let t = tempfile::tempdir().unwrap();
        let p = paths(t.path());
        fs::create_dir_all(&p.config_dir).unwrap();
        fs::write(p.state_file(), "plugins = [[[ nope").unwrap();
        let e = load_state(&p).unwrap_err().to_string();
        assert!(e.contains("corrupted") && e.contains("plugins.toml"), "{e}");
        fs::write(p.lock_file(), "\u{0}\u{1} garbage = ").unwrap();
        assert!(load_lock(&p).unwrap_err().to_string().contains("corrupted"));
    }

    fn put(p: &Paths, names: &[&str]) {
        let mut s = StateFile::default();
        for n in names {
            s.plugins.insert(
                (*n).into(),
                PluginState {
                    enabled: true,
                    version: "1.0.0".into(),
                    env: Default::default(),
                },
            );
        }
        save_state(p, &s).unwrap();
    }

    #[test]
    fn waiting_for_the_lock_gives_up_and_names_the_file() {
        assert_eq!(LOCK_WAIT, Duration::from_secs(30));
        let d = tempfile::tempdir().unwrap();
        let p = paths(d.path());
        let path = p.config_dir.join(".plugins.lock");
        let _held = lock_state(&p).unwrap();
        let p2 = p.clone();
        let err =
            std::thread::spawn(move || lock_state_for(&p2, Duration::from_millis(80)).map(|_| ()))
                .join()
                .unwrap()
                .unwrap_err()
                .to_string();
        assert!(err.contains("timed out"), "{err}");
        assert!(
            err.contains(&path.display().to_string()),
            "{err} (lock file {path:?})"
        );
        drop(_held);
        assert!(path.is_file(), "the lock file is never deleted");
        // The same thread can take it again once the holder is gone (under 3s, not the 30s cap).
        let _again = lock_state_for(&p, Duration::from_millis(200)).unwrap();
        assert!(path.is_file());
    }

    #[test]
    fn rollback_snapshot_includes_a_write_that_landed_before_the_lock() {
        let d = tempfile::tempdir().unwrap();
        let p = paths(d.path());
        put(&p, &["keep"]);
        let hold = lock_state(&p).unwrap();
        let p2 = p.clone();
        let worker = std::thread::spawn(move || {
            COUNT_THIS_WAIT.with(|c| c.set(true));
            let (guard, snap) = lock_for_update(&p2).unwrap();
            // A failed update puts these bytes back. If the snapshot was taken before the
            // lock, it misses `extra` and the restore deletes it.
            fs::write(p2.state_file(), "garbage").unwrap();
            snap.restore(&p2);
            drop(guard);
            load_state(&p2).unwrap()
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while LOCK_WAITERS.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            if std::time::Instant::now() > deadline {
                panic!("updater never waited on the lock");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        put(&p, &["keep", "extra"]);
        drop(hold);
        let restored = worker.join().unwrap();
        assert!(restored.plugins.contains_key("keep"), "{restored:?}");
        assert!(restored.plugins.contains_key("extra"), "{restored:?}");
        assert!(p.config_dir.join(".plugins.lock").is_file());
    }

    #[test]
    fn unsupported_lock_continues_unlocked_while_other_errors_fail() {
        let p = Path::new("plugins.lock");
        wait_exclusive_with(
            || {
                Err(std::fs::TryLockError::Error(std::io::Error::from(
                    std::io::ErrorKind::Unsupported,
                )))
            },
            p,
            Duration::from_millis(50),
        )
        .expect("unsupported file locks should proceed unlocked");

        let err = wait_exclusive_with(
            || {
                Err(std::fs::TryLockError::Error(std::io::Error::from(
                    std::io::ErrorKind::PermissionDenied,
                )))
            },
            p,
            Duration::from_millis(50),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("cannot lock") && err.contains("plugins.lock"),
            "{err}"
        );
    }
}
