//! File checkpoints for `/undo`: before a turn's first write to a file (write_file, edit_file),
//! its content (or that it did not exist) is saved; undoing a turn puts every file it touched
//! back. Changes made by shell commands are not tracked.
//!
//! Layout: `<root>/<session>/<millis>-<turn>/manifest.json` plus one blob per file. Turns are
//! ordered by the time of their first checkpoint. Checkpoints older than [`KEEP_DAYS`] are
//! removed when the store is opened.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Files larger than this are not saved (their undo is reported as impossible).
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
pub const KEEP_DAYS: u64 = 14;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Entry {
    path: PathBuf,
    /// The file existed before the turn changed it.
    existed: bool,
    /// Blob file name in the turn dir; `None` when the file was too large to save.
    blob: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
struct Manifest {
    turn_id: String,
    entries: Vec<Entry>,
}

/// What undoing a turn did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Undone {
    pub turn_id: String,
    /// Files put back to their earlier content.
    pub restored: Vec<PathBuf>,
    /// Files the turn had created, now deleted.
    pub removed: Vec<PathBuf>,
    /// Files that could not be put back, with why.
    pub failed: Vec<(PathBuf, String)>,
}

#[derive(Debug, Clone)]
pub struct Checkpoints {
    root: PathBuf,
}

fn safe(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect()
}

impl Checkpoints {
    pub fn open(root: PathBuf) -> Self {
        let cp = Self { root };
        cp.prune(std::time::Duration::from_secs(KEEP_DAYS * 24 * 3600));
        cp
    }

    fn session_dir(&self, session: &str) -> PathBuf {
        self.root.join(safe(session))
    }

    /// Turn dirs of a session, oldest first.
    fn turn_dirs(&self, session: &str) -> Vec<PathBuf> {
        let Ok(rd) = std::fs::read_dir(self.session_dir(session)) else {
            return vec![];
        };
        let mut dirs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        dirs
    }

    fn turn_dir(&self, session: &str, turn: &str) -> PathBuf {
        let suffix = format!("-{}", safe(turn));
        if let Some(d) = self.turn_dirs(session).into_iter().find(|d| {
            d.file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(&suffix))
        }) {
            return d;
        }
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        self.session_dir(session)
            .join(format!("{millis:015}{suffix}"))
    }

    fn read_manifest(dir: &Path) -> Manifest {
        std::fs::read_to_string(dir.join("manifest.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    /// Save `file` as it is now, unless this turn already saved it. Call before the write.
    pub fn record(&self, session: &str, turn: &str, file: &Path) -> std::io::Result<()> {
        let dir = self.turn_dir(session, turn);
        let mut m = Self::read_manifest(&dir);
        if m.entries.iter().any(|e| e.path == file) {
            return Ok(());
        }
        std::fs::create_dir_all(&dir)?;
        m.turn_id = turn.to_string();
        let entry = match std::fs::symlink_metadata(file) {
            Ok(meta) if meta.is_file() && meta.len() <= MAX_FILE_BYTES => {
                let blob = format!("{}.bin", m.entries.len());
                std::fs::copy(file, dir.join(&blob))?;
                Entry {
                    path: file.to_path_buf(),
                    existed: true,
                    blob: Some(blob),
                }
            }
            Ok(_) => Entry {
                path: file.to_path_buf(),
                existed: true,
                blob: None,
            },
            Err(_) => Entry {
                path: file.to_path_buf(),
                existed: false,
                blob: None,
            },
        };
        m.entries.push(entry);
        std::fs::write(dir.join("manifest.json"), serde_json::to_string(&m)?)?;
        Ok(())
    }

    /// Undo the most recent turn that changed files: restore, delete what it created, and forget
    /// the checkpoint. `None` when there is nothing to undo.
    pub fn undo_last(&self, session: &str) -> Option<Undone> {
        let dir = self.turn_dirs(session).pop()?;
        let m = Self::read_manifest(&dir);
        let mut out = Undone {
            turn_id: m.turn_id.clone(),
            ..Default::default()
        };
        for e in m.entries.iter().rev() {
            if !e.existed {
                match std::fs::remove_file(&e.path) {
                    Ok(()) => out.removed.push(e.path.clone()),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => out.failed.push((e.path.clone(), err.to_string())),
                }
                continue;
            }
            let Some(blob) = &e.blob else {
                out.failed
                    .push((e.path.clone(), "too large to have been saved".into()));
                continue;
            };
            let res = e
                .path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|_| std::fs::copy(dir.join(blob), &e.path).map(|_| ()));
            match res {
                Ok(()) => out.restored.push(e.path.clone()),
                Err(err) => out.failed.push((e.path.clone(), err.to_string())),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        Some(out)
    }

    /// Forget a session's checkpoints (the session was deleted).
    pub fn forget(&self, session: &str) {
        let _ = std::fs::remove_dir_all(self.session_dir(session));
    }

    fn prune(&self, older_than: std::time::Duration) {
        let Ok(rd) = std::fs::read_dir(&self.root) else {
            return;
        };
        for s in rd.flatten() {
            let old = s
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > older_than);
            if old {
                let _ = std::fs::remove_dir_all(s.path());
            }
        }
    }
}

/// The file a write tool call will change, resolved against the work dir.
pub fn written_file(tool: &str, arguments: &str, work_dir: Option<&str>) -> Option<PathBuf> {
    if !matches!(tool, "write_file" | "edit_file") {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let raw = ["path", "file_path", "filePath"]
        .iter()
        .find_map(|k| v.get(*k)?.as_str())?;
    let p = Path::new(raw);
    Some(match (p.is_absolute(), work_dir) {
        (true, _) | (false, None) => p.to_path_buf(),
        (false, Some(w)) => Path::new(w).join(p),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_restores_changed_files_and_removes_created_ones() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let a = work.path().join("a.txt");
        let b = work.path().join("new/b.txt");
        std::fs::write(&a, "before").unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        cp.record("s1", "t1", &a).unwrap();
        cp.record("s1", "t1", &b).unwrap();
        std::fs::write(&a, "after").unwrap();
        // a second write in the same turn keeps the first snapshot
        cp.record("s1", "t1", &a).unwrap();
        std::fs::write(&a, "after again").unwrap();
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        std::fs::write(&b, "created").unwrap();

        let u = cp.undo_last("s1").unwrap();
        assert_eq!(u.turn_id, "t1");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "before");
        assert!(!b.exists());
        assert_eq!(
            (u.restored.len(), u.removed.len(), u.failed.len()),
            (1, 1, 0)
        );
        assert!(cp.undo_last("s1").is_none(), "nothing left");
    }

    #[test]
    fn turns_are_undone_newest_first_and_sessions_are_separate() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let f = work.path().join("f.txt");
        std::fs::write(&f, "v1").unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        cp.record("s", "t1", &f).unwrap();
        std::fs::write(&f, "v2").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        cp.record("s", "t2", &f).unwrap();
        std::fs::write(&f, "v3").unwrap();
        cp.record("other", "x", &f).unwrap();
        assert_eq!(cp.undo_last("s").unwrap().turn_id, "t2");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v2");
        assert_eq!(cp.undo_last("s").unwrap().turn_id, "t1");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
        assert!(cp.undo_last("other").is_some());
    }

    #[test]
    fn written_file_is_resolved_against_the_work_dir() {
        assert_eq!(
            written_file(
                "write_file",
                r#"{"path":"src/a.rs","content":""}"#,
                Some("/w")
            ),
            Some(PathBuf::from("/w/src/a.rs"))
        );
        assert_eq!(
            written_file("edit_file", r#"{"path":"/abs/b.rs"}"#, Some("/w")),
            Some(PathBuf::from("/abs/b.rs"))
        );
        assert_eq!(
            written_file("read_file", r#"{"path":"a"}"#, Some("/w")),
            None
        );
    }
}
