//! Advisory per-path write locks shared by the workers of one orchestrator
//! session. A worker takes the lock the first time it writes a path and keeps
//! it until it finishes (see [`WorkerLocks`], released on drop, so a cancelled
//! or crashed worker never leaves a path locked).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Tools that write to the file system and are subject to the lock registry.
pub const WRITE_TOOLS: &[&str] = &["write_file", "edit_file", "create_directory"];

#[derive(Default)]
pub struct LockRegistry {
    held: Mutex<HashMap<PathBuf, String>>,
}

impl LockRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Take the lock on `path` for `agent`. `Err(holder)` when another agent holds it.
    pub fn try_lock(&self, path: &Path, agent: &str) -> Result<(), String> {
        let mut held = self.held.lock().unwrap();
        match held.get(path) {
            Some(h) if h != agent => Err(h.clone()),
            Some(_) => Ok(()),
            None => {
                held.insert(path.to_path_buf(), agent.to_string());
                Ok(())
            }
        }
    }

    pub fn release_all(&self, agent: &str) {
        self.held.lock().unwrap().retain(|_, h| h != agent);
    }

    pub fn holder(&self, path: &Path) -> Option<String> {
        self.held.lock().unwrap().get(path).cloned()
    }

    pub fn held_by(&self, agent: &str) -> Vec<PathBuf> {
        self.held
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, h)| h.as_str() == agent)
            .map(|(p, _)| p.clone())
            .collect()
    }
}

/// RAII owner of a worker's locks: dropping it releases everything the worker held.
pub struct WorkerLocks {
    registry: Arc<LockRegistry>,
    agent: String,
}

impl WorkerLocks {
    pub fn new(registry: Arc<LockRegistry>, agent: impl Into<String>) -> Self {
        Self {
            registry,
            agent: agent.into(),
        }
    }
}

impl Drop for WorkerLocks {
    fn drop(&mut self) {
        self.registry.release_all(&self.agent);
    }
}

/// Canonical form of `raw` (relative paths resolve against `work_dir`): `.`/`..`
/// resolved, symlinks resolved for the deepest existing ancestor, so two spellings
/// of the same file map to the same key even when the file does not exist yet.
pub fn canonical_path(raw: &str, work_dir: Option<&str>) -> PathBuf {
    let p = Path::new(raw);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        let base = work_dir
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        base.join(p)
    };
    let mut norm = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::ParentDir => {
                norm.pop();
            }
            Component::CurDir => {}
            other => norm.push(other.as_os_str()),
        }
    }
    // Canonicalise the deepest existing ancestor, re-append the rest.
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = norm.clone();
    loop {
        if let Ok(c) = cur.canonicalize() {
            let mut out = c;
            for t in tail.iter().rev() {
                out.push(t);
            }
            return out;
        }
        match (
            cur.file_name().map(|f| f.to_os_string()),
            cur.parent().map(|p| p.to_path_buf()),
        ) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                cur = parent;
            }
            _ => return norm,
        }
    }
}

/// The path argument of a write tool call, if any.
pub fn path_arg(arguments: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(arguments).ok()?;
    ["path", "file_path", "filePath", "directory", "dir_path"]
        .iter()
        .find_map(|k| v.get(*k).and_then(|x| x.as_str()))
        .map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_conflict_and_release() {
        let r = LockRegistry::new();
        let p = Path::new("/x/a.rs");
        assert!(r.try_lock(p, "a1").is_ok());
        assert!(r.try_lock(p, "a1").is_ok());
        assert_eq!(r.try_lock(p, "a2"), Err("a1".to_string()));
        {
            let _g = WorkerLocks::new(r.clone(), "a1");
        }
        assert!(r.try_lock(p, "a2").is_ok());
    }

    #[test]
    fn canonical_resolves_dotdot_and_missing_files() {
        let d = std::env::temp_dir().join(format!("lk-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let a = canonical_path("sub/../new.txt", Some(d.to_str().unwrap()));
        let b = canonical_path(d.join("new.txt").to_str().unwrap(), None);
        assert_eq!(a, b);
        std::fs::remove_dir_all(&d).ok();
    }
}
