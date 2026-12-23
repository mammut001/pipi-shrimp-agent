//! File checkpoints for `/undo`: before a turn's first write to a file (write_file, edit_file),
//! its content (or that it did not exist) is saved, and after the write how the turn left it.
//! Undoing a turn puts every file it touched back, except files changed again since (those are
//! left alone and reported). Changes made by shell commands are not tracked. A file that
//! something else changed between two of the turn's writes is still put back, and its last
//! content is first copied to `<root>/<session>/<millis>-<n>-<name>.before-undo`.
//!
//! Layout: `<root>/<session>/<millis>-<turn>/manifest.json` plus one blob per file. Turns are
//! ordered by the time of their first checkpoint; at most [`KEEP_TURNS`] per session, and turns
//! older than [`KEEP_DAYS`] are removed when the store is opened.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Files larger than this are not saved (their undo is reported as impossible).
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
pub const KEEP_DAYS: u64 = 14;
/// Most turns kept per session (the oldest go first).
pub const KEEP_TURNS: usize = 30;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Entry {
    path: PathBuf,
    /// The file existed before the turn changed it.
    existed: bool,
    /// Blob file name in the turn dir; `None` when the file could not be saved (too large, not
    /// a regular file).
    blob: Option<String>,
    /// The file before the turn, when it existed but could not be saved (too large): lets a
    /// write that changed nothing be told apart from one that did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before: Option<String>,
    /// The file as the turn left it (`None`: not known, e.g. the write never finished). Undo only
    /// touches a file that still looks like this, so later edits are never overwritten.
    #[serde(default)]
    after: Option<String>,
    /// Something else changed the file between two of the turn's writes, so `after` holds that
    /// change too: undo saves a copy of the file before putting the old one back.
    #[serde(default)]
    mixed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
struct Manifest {
    turn_id: String,
    entries: Vec<Entry>,
    /// Only files changed since the turn are left: an undo reported them and kept their saved
    /// copies. Skipped (older turns come first) until one of them is as the turn left it again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    parked: bool,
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
    /// Files changed again after that turn (by you, a command or a later turn): left alone.
    pub changed_since: Vec<PathBuf>,
    /// `(file, copy)`: restored or removed files that something else had also changed during the
    /// turn, and where their content from before the undo was saved.
    pub saved: Vec<(PathBuf, PathBuf)>,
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

/// Length plus an FNV-1a hash of the content; `None` for a missing or unreadable file.
pub(crate) fn fingerprint(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let mut h: u64 = 0xcbf29ce484222325;
    for b in &bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    Some(format!("{}:{h:016x}", bytes.len()))
}

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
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

    /// The turn's dir if it has one.
    fn existing_turn_dir(&self, session: &str, turn: &str) -> Option<PathBuf> {
        let suffix = format!("-{}", safe(turn));
        self.turn_dirs(session).into_iter().find(|d| {
            d.file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(&suffix))
        })
    }

    /// The turn's dir, named for a new turn when it has none (making room under the cap).
    fn turn_dir(&self, session: &str, turn: &str) -> PathBuf {
        if let Some(d) = self.existing_turn_dir(session, turn) {
            return d;
        }
        let dirs = self.turn_dirs(session);
        if dirs.len() >= KEEP_TURNS {
            for d in &dirs[..dirs.len() + 1 - KEEP_TURNS] {
                let _ = std::fs::remove_dir_all(d);
            }
        }
        self.session_dir(session)
            .join(format!("{:015}-{}", now_millis(), safe(turn)))
    }

    fn read_manifest(dir: &Path) -> Manifest {
        std::fs::read_to_string(dir.join("manifest.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn write_manifest(dir: &Path, m: &Manifest) -> std::io::Result<()> {
        std::fs::write(dir.join("manifest.json"), serde_json::to_string(m)?)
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
        let entry = |existed: bool, blob: Option<String>| Entry {
            path: file.to_path_buf(),
            existed,
            blob,
            before: None,
            after: None,
            mixed: false,
        };
        // Through symlinks: the content is what matters (a copy writes through a link too).
        let e = match std::fs::metadata(file) {
            Ok(meta) if meta.is_file() && meta.len() <= MAX_FILE_BYTES => {
                // A free name: entries can be dropped (see `written`), so the count is not one.
                let blob = (0..)
                    .map(|n| format!("{n}.bin"))
                    .find(|b| {
                        !dir.join(b).exists()
                            && !m.entries.iter().any(|e| e.blob.as_ref() == Some(b))
                    })
                    .expect("a free blob name");
                std::fs::copy(file, dir.join(&blob))?;
                entry(true, Some(blob))
            }
            Ok(meta) if meta.is_file() => Entry {
                before: fingerprint(file),
                ..entry(true, None)
            },
            Ok(_) => entry(true, None),
            // Only a path that truly does not exist (not a dangling symlink or permission error)
            // may be removed on undo.
            Err(err)
                if err.kind() == std::io::ErrorKind::NotFound
                    && matches!(
                        std::fs::symlink_metadata(file),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound
                    ) =>
            {
                entry(false, None)
            }
            Err(_) => entry(true, None),
        };
        m.entries.push(e);
        Self::write_manifest(&dir, &m)
    }

    /// After the write: note how the file looks now (what undo will expect to find). An entry
    /// for a file the turn left as it was is dropped: one the write did not create after all,
    /// or one whose content still equals the saved copy (a failed `edit_file`). Otherwise a turn
    /// that changed nothing would be the newest checkpoint, and `/undo` would undo it instead of
    /// the turn that did change the file.
    ///
    /// `before` is the [`fingerprint`] taken just before this write: when the write changed
    /// nothing, what the turn left stays as noted, so someone else's edit in between is not
    /// taken for the turn's.
    pub fn written(&self, session: &str, turn: &str, file: &Path, before: Option<&str>) {
        let Some(dir) = self.existing_turn_dir(session, turn) else {
            return;
        };
        let mut m = Self::read_manifest(&dir);
        let now = fingerprint(file);
        let unchanged = |e: &Entry| match &e.blob {
            Some(blob) => e.existed && now.is_some() && fingerprint(&dir.join(blob)) == now,
            // Covers both oversized files (`before = Some`) and unreadable/non-regular paths
            // (`before = None`): unchanged when both sides match (or are both unreadable).
            None if e.existed => e.before == now,
            None => now.is_none(),
        };
        let (gone, kept): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut m.entries)
            .into_iter()
            .partition(|e| e.path == file && unchanged(e));
        for e in gone {
            if let Some(blob) = e.blob {
                let _ = std::fs::remove_file(dir.join(blob));
            }
        }
        m.entries = kept;
        if now.as_deref() != before {
            for e in m.entries.iter_mut().filter(|e| e.path == file) {
                // Not what the turn last left: someone else changed it in between.
                e.mixed |= e.after.is_some() && e.after.as_deref() != before;
                e.after = now.clone();
            }
        }
        if m.entries.is_empty() {
            let _ = std::fs::remove_dir_all(&dir);
        } else {
            let _ = Self::write_manifest(&dir, &m);
        }
    }

    /// Undo the most recent turn that changed files: restore, delete what it created, and forget
    /// the checkpoint (except entries that failed, kept for another try). A file changed again
    /// since is left alone. `None` when there is nothing to undo.
    pub fn undo_last(&self, session: &str) -> Option<Undone> {
        self.undo_last_with(session, restore_file)
    }

    fn undo_last_with<F>(&self, session: &str, mut restore: F) -> Option<Undone>
    where
        F: FnMut(&Path, &Path, &mut bool) -> std::io::Result<()>,
    {
        let dirs = self.turn_dirs(session);
        let ready = |d: &&PathBuf| {
            let m = Self::read_manifest(d);
            !m.parked
                || m.entries
                    .iter()
                    .any(|e| e.after.is_some() && fingerprint(&e.path) == e.after)
        };
        let dir = dirs.iter().rev().find(ready).or(dirs.last())?.clone();
        let m = Self::read_manifest(&dir);
        let mut out = Undone {
            turn_id: m.turn_id.clone(),
            ..Default::default()
        };
        let mut retry: Vec<Entry> = Vec::new();
        let mut kept: Vec<Entry> = Vec::new();
        for e in m.entries.iter().rev() {
            if e.after.is_none() || fingerprint(&e.path) != e.after {
                out.changed_since.push(e.path.clone());
                // Not thrown away: once the file is as the turn left it, /undo works.
                if e.after.is_some() && (e.blob.is_some() || !e.existed) {
                    kept.push(e.clone());
                }
                continue;
            }
            if e.existed && e.blob.is_none() {
                out.failed.push((
                    e.path.clone(),
                    "it could not be saved (too large or not a regular file)".into(),
                ));
                continue;
            }
            if e.mixed {
                match self.save_before_undo(session, &e.path) {
                    Ok(copy) => out.saved.push((e.path.clone(), copy)),
                    // Without the copy the other change would be lost: leave the file.
                    Err(err) => {
                        out.failed.push((
                            e.path.clone(),
                            format!("a copy of it could not be saved first: {err}"),
                        ));
                        retry.push(e.clone());
                        continue;
                    }
                }
            }
            if !e.existed {
                match std::fs::remove_file(&e.path) {
                    Ok(()) => out.removed.push(e.path.clone()),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        out.failed.push((e.path.clone(), err.to_string()));
                        retry.push(e.clone());
                    }
                }
                continue;
            }
            let Some(blob) = &e.blob else {
                continue;
            };
            let mut in_place = false;
            let res = e
                .path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|_| restore(&dir.join(blob), &e.path, &mut in_place));
            match res {
                Ok(()) => out.restored.push(e.path.clone()),
                Err(err) => {
                    out.failed.push((e.path.clone(), err.to_string()));
                    let mut entry = e.clone();
                    // An in-place copy may have truncated the target; record its current
                    // fingerprint so a later /undo can finish restoring it.
                    if in_place {
                        if let Some(now) = fingerprint(&e.path) {
                            entry.after = Some(now);
                        }
                    }
                    retry.push(entry);
                }
            }
        }
        let parked = retry.is_empty();
        retry.extend(kept);
        if retry.is_empty() {
            let _ = std::fs::remove_dir_all(&dir);
        } else {
            // Keep what could not be put back (and its saved copy) for another /undo.
            let _ = Self::write_manifest(
                &dir,
                &Manifest {
                    turn_id: m.turn_id.clone(),
                    entries: retry,
                    parked,
                },
            );
        }
        Some(out)
    }

    /// Copy `file` next to the session's turn folders, where it outlives the turn's (and is
    /// pruned by age like them).
    fn save_before_undo(&self, session: &str, file: &Path) -> std::io::Result<PathBuf> {
        let name: String = file
            .file_name()
            .map(|n| n.to_string_lossy().chars().take(60).collect())
            .unwrap_or_default();
        let dir = self.session_dir(session);
        let now = now_millis();
        let copy = (0..)
            .map(|n| dir.join(format!("{now:015}-{n}-{name}.before-undo")))
            .find(|p| !p.exists())
            .expect("a free copy name");
        std::fs::copy(file, &copy)?;
        Ok(copy)
    }

    /// Forget a session's checkpoints (the session was deleted).
    pub fn forget(&self, session: &str) {
        let _ = std::fs::remove_dir_all(self.session_dir(session));
    }

    /// Remove turns older than `older_than` (by the time in their name), and empty sessions.
    fn prune(&self, older_than: std::time::Duration) {
        let Ok(rd) = std::fs::read_dir(&self.root) else {
            return;
        };
        let now = now_millis();
        for s in rd.flatten().filter(|s| s.path().is_dir()) {
            let Ok(turns) = std::fs::read_dir(s.path()) else {
                continue;
            };
            let mut left = 0;
            for t in turns.flatten() {
                let name = t.file_name().to_string_lossy().into_owned();
                let born: Option<u128> = name.split('-').next().and_then(|n| n.parse().ok());
                if born.is_some_and(|b| now.saturating_sub(b) > older_than.as_millis()) {
                    // A turn's folder, or a `.before-undo` copy.
                    let _ = std::fs::remove_dir_all(t.path())
                        .or_else(|_| std::fs::remove_file(t.path()));
                } else {
                    left += 1;
                }
            }
            if left == 0 {
                let _ = std::fs::remove_dir_all(s.path());
            }
        }
    }
}

fn copy_in_place(
    src: &Path,
    dst: &Path,
    create_perms: Option<&std::fs::Permissions>,
) -> std::io::Result<()> {
    let mut reader = std::fs::File::open(src)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).truncate(true);
    if let Some(perms) = create_perms {
        opts.create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            // Never create the file more readable than its final mode.
            opts.mode(perms.mode() & 0o7777);
        }
    }
    let mut writer = opts.open(dst)?;
    #[cfg(unix)]
    if let Some(perms) = create_perms {
        writer.set_permissions(perms.clone())?;
    }
    std::io::copy(&mut reader, &mut writer)?;
    drop(writer);
    #[cfg(not(unix))]
    if let Some(perms) = create_perms {
        std::fs::set_permissions(dst, perms.clone())?;
    }
    Ok(())
}

/// Restore `src` to `path` via a temp file in the target's folder and rename, following symlinks.
/// Preserves the target's current permissions when it exists (using `src`'s only to recreate it).
/// Falls back to an in-place copy for dangling symlinks, non-regular files, multi-linked files,
/// files owned by another user, or when creating/renaming the temp file is denied; sets
/// `in_place` when that fallback runs.
fn restore_file(src: &Path, path: &Path, in_place: &mut bool) -> std::io::Result<()> {
    // Follow symlinks so the link stays intact and its target is replaced.
    // Dangling symlinks cannot be canonicalized, so copy in place as today.
    let target = match std::fs::symlink_metadata(path) {
        Ok(lmeta) if lmeta.file_type().is_symlink() => match std::fs::canonicalize(path) {
            Ok(real) => real,
            Err(_) => {
                let src_perms = std::fs::metadata(src)?.permissions();
                *in_place = true;
                return copy_in_place(src, path, Some(&src_perms));
            }
        },
        Ok(_) => path.to_path_buf(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(e) => return Err(e),
    };
    let path = target.as_path();

    let existing_meta = match std::fs::metadata(path) {
        Ok(m) => Some(m),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };

    if let Some(meta) = &existing_meta {
        if !meta.is_file() {
            *in_place = true;
            return copy_in_place(src, path, None);
        }
        // Keep shared hard links pointing to the same inode so other names see the update.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // A file of another user would become ours with a rename.
            // SAFETY: geteuid has no preconditions.
            if meta.nlink() > 1 || meta.uid() != unsafe { libc::geteuid() } {
                *in_place = true;
                return copy_in_place(src, path, None);
            }
        }
        // A rename would replace a read-only file; restoring one has to fail.
        std::fs::OpenOptions::new().write(true).open(path)?;
    }

    // Keep the target's current permissions when it exists; use the saved copy's only to recreate.
    let perms = match &existing_meta {
        Some(meta) => meta.permissions(),
        None => std::fs::metadata(src)?.permissions(),
    };

    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    // Short unique name avoids ENAMETOOLONG on long basenames and concurrent collisions.
    let tmp = dir.join(format!(".pipi-tmp-{}", uuid::Uuid::new_v4().simple()));

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // Set mode at creation time so the temp file is never more readable than the final file.
        opts.mode(perms.mode() & 0o7777);
    }

    struct TempGuard<'a> {
        path: &'a Path,
        active: bool,
    }
    impl Drop for TempGuard<'_> {
        fn drop(&mut self) {
            if self.active {
                let _ = std::fs::remove_file(self.path);
            }
        }
    }

    // Declare guard before file so the handle closes before TempGuard removes tmp on error.
    let mut guard = TempGuard {
        path: &tmp,
        active: false,
    };
    let mut file = match opts.open(&tmp) {
        Ok(f) => f,
        Err(e) if existing_meta.is_some() && e.kind() == std::io::ErrorKind::PermissionDenied => {
            // Directory may not be writable while the file is; fall back to in-place copy.
            *in_place = true;
            return copy_in_place(src, path, None);
        }
        Err(e) => return Err(e),
    };
    guard.active = true;

    #[cfg(unix)]
    if let Some(meta) = &existing_meta {
        use std::os::unix::fs::MetadataExt;
        // Preserve the target's group before writing content or widening the mode;
        // if fchown is denied, remove the temp file and copy in place instead.
        let target_gid = meta.gid();
        if file.metadata()?.gid() != target_gid
            && std::os::unix::fs::fchown(&file, None, Some(target_gid)).is_err()
        {
            drop(file);
            drop(guard);
            *in_place = true;
            return copy_in_place(src, path, None);
        }
    }

    #[cfg(unix)]
    file.set_permissions(perms)?;
    let mut reader = std::fs::File::open(src)?;
    std::io::copy(&mut reader, &mut file)?;
    file.sync_all()?;
    drop(file);

    #[cfg(not(unix))]
    std::fs::set_permissions(&tmp, perms)?;

    match std::fs::rename(&tmp, path) {
        Ok(()) => {
            guard.active = false;
            Ok(())
        }
        Err(e) if existing_meta.is_some() && e.kind() == std::io::ErrorKind::PermissionDenied => {
            // Remove temp file before falling back (e.g. sticky directory).
            drop(guard);
            *in_place = true;
            copy_in_place(src, path, None)
        }
        Err(e) => Err(e),
    }
}

/// The file a write tool call will change, resolved against the work dir (never relative).
pub fn written_file(tool: &str, arguments: &str, work_dir: Option<&str>) -> Option<PathBuf> {
    if !matches!(tool, "write_file" | "edit_file") {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let raw = ["path", "file_path", "filePath"]
        .iter()
        .find_map(|k| v.get(*k)?.as_str())?;
    // `~/x` the way the file tools expand it.
    let expanded = match raw.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            match std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
                Some(home) => PathBuf::from(format!("{}{rest}", home.to_string_lossy())),
                None => PathBuf::from(raw),
            }
        }
        _ => PathBuf::from(raw),
    };
    // Never a relative path: undo may run with another current folder.
    Some(match (expanded.is_absolute(), work_dir) {
        (true, _) => expanded,
        (false, Some(w)) => Path::new(w).join(expanded),
        (false, None) => std::env::current_dir().ok()?.join(expanded),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(cp: &Checkpoints, s: &str, t: &str, f: &Path, text: &str) {
        cp.record(s, t, f).unwrap();
        let before = fingerprint(f);
        if let Some(p) = f.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(f, text).unwrap();
        cp.written(s, t, f, before.as_deref());
    }

    #[test]
    fn undo_restores_changed_files_and_removes_created_ones() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let a = work.path().join("a.txt");
        let b = work.path().join("new/b.txt");
        std::fs::write(&a, "before").unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        write(&cp, "s1", "t1", &a, "after");
        write(&cp, "s1", "t1", &b, "created");
        // a second write in the same turn keeps the first snapshot
        write(&cp, "s1", "t1", &a, "after again");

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
        write(&cp, "s", "t1", &f, "v2");
        std::thread::sleep(std::time::Duration::from_millis(5));
        write(&cp, "s", "t2", &f, "v3");
        let g = work.path().join("g.txt");
        write(&cp, "other", "x", &g, "g");
        assert_eq!(cp.undo_last("s").unwrap().turn_id, "t2");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v2");
        assert_eq!(cp.undo_last("s").unwrap().turn_id, "t1");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
        assert!(cp.undo_last("other").is_some());
    }

    #[test]
    fn a_file_changed_since_is_left_alone_and_a_failed_write_is_forgotten() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let f = work.path().join("f.txt");
        std::fs::write(&f, "v1").unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        write(&cp, "s", "t", &f, "agent");
        // a write that failed: the file it would have created does not exist
        let ghost = work.path().join("ghost.txt");
        cp.record("s", "t", &ghost).unwrap();
        cp.written("s", "t", &ghost, None);
        // the user edits the file afterwards
        std::fs::write(&f, "user work").unwrap();
        let u = cp.undo_last("s").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "user work");
        assert_eq!(u.changed_since, std::slice::from_ref(&f));
        assert!(u.removed.is_empty() && u.restored.is_empty());
    }

    #[test]
    fn an_undo_that_left_a_changed_file_alone_keeps_its_saved_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let cp = Checkpoints::open(tmp.path().join("cp"));
        let other = tmp.path().join("other.txt");
        std::fs::write(&other, "v0").unwrap();
        write(&cp, "s", "t0", &other, "v1");
        std::thread::sleep(std::time::Duration::from_millis(5));
        let f = tmp.path().join("cart.py");
        std::fs::write(&f, "before").unwrap();
        write(&cp, "s", "t1", &f, "agent");
        std::fs::write(&f, "user touched it").unwrap();
        let u = cp.undo_last("s").unwrap();
        assert_eq!(u.changed_since, std::slice::from_ref(&f));
        assert!(u.restored.is_empty());
        // the next /undo goes on to the older turn instead of being stuck here
        let u = cp.undo_last("s").unwrap();
        assert_eq!(u.restored, std::slice::from_ref(&other));
        // and with nothing else left it says so again
        let u = cp.undo_last("s").unwrap();
        assert_eq!(u.changed_since, std::slice::from_ref(&f));
        // back as the agent left it: the undo works
        std::fs::write(&f, "agent").unwrap();
        let u = cp.undo_last("s").unwrap();
        assert_eq!(u.restored, std::slice::from_ref(&f));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "before");
        assert!(cp.undo_last("s").is_none());
    }

    #[test]
    fn a_change_between_two_writes_of_a_turn_survives_undo_in_a_copy() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let (a, made, plain) = (
            work.path().join("a.rs"),
            work.path().join("made.rs"),
            work.path().join("plain.rs"),
        );
        std::fs::write(&a, "original").unwrap();
        std::fs::write(&plain, "original").unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        write(&cp, "s", "t", &a, "v1");
        write(&cp, "s", "t", &made, "v1");
        write(&cp, "s", "t", &plain, "v1");
        std::fs::write(&a, "v1 + user").unwrap();
        std::fs::write(&made, "v1 + user").unwrap();
        write(&cp, "s", "t", &a, "v2 + user");
        write(&cp, "s", "t", &made, "v2 + user");
        write(&cp, "s", "t", &plain, "v2");

        let u = cp.undo_last("s").unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "original");
        assert!(!made.exists());
        assert_eq!(u.restored.len(), 2);
        assert_eq!(u.removed, std::slice::from_ref(&made));
        assert_eq!(u.saved.len(), 2, "{:?}", u.saved);
        for (file, copy) in &u.saved {
            assert!(file == &a || file == &made);
            assert_eq!(std::fs::read_to_string(copy).unwrap(), "v2 + user");
        }
        // The copies are not turns, and stay after the checkpoint is gone.
        assert!(cp.undo_last("s").is_none());
        assert!(u.saved.iter().all(|(_, copy)| copy.exists()));
        // Old ones go with the other checkpoints.
        std::thread::sleep(std::time::Duration::from_millis(5));
        cp.prune(std::time::Duration::ZERO);
        assert!(u.saved.iter().all(|(_, copy)| !copy.exists()));
    }

    #[test]
    fn a_failed_edit_of_an_existing_file_leaves_no_checkpoint() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let f = work.path().join("a.rs");
        std::fs::write(&f, "v1").unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        write(&cp, "s", "t1", &f, "v2");
        std::thread::sleep(std::time::Duration::from_millis(5));
        // turn 2: edit_file fails (old text not found), the file stays as it is
        cp.record("s", "t2", &f).unwrap();
        cp.written("s", "t2", &f, fingerprint(&f).as_deref());
        // /undo reverts turn 1, the one that changed the file
        let u = cp.undo_last("s").unwrap();
        assert_eq!(u.turn_id, "t1");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
        assert!(cp.undo_last("s").is_none());
        // A turn that changed the file and changed it back also leaves nothing to undo.
        cp.record("s", "t3", &f).unwrap();
        let before = fingerprint(&f);
        std::fs::write(&f, "tmp").unwrap();
        cp.written("s", "t3", &f, before.as_deref());
        let before = fingerprint(&f);
        std::fs::write(&f, "v1").unwrap();
        cp.written("s", "t3", &f, before.as_deref());
        assert!(cp.undo_last("s").is_none());
    }

    #[test]
    fn a_failed_edit_after_the_user_changed_the_file_keeps_their_edit() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let f = work.path().join("a.rs");
        std::fs::write(&f, "v0").unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        write(&cp, "s", "t", &f, "v1");
        std::fs::write(&f, "v1 and the user's work").unwrap();
        // the agent's next edit_file fails: its old text is gone
        cp.record("s", "t", &f).unwrap();
        cp.written("s", "t", &f, fingerprint(&f).as_deref());
        let u = cp.undo_last("s").unwrap();
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            "v1 and the user's work"
        );
        assert_eq!(u.changed_since, std::slice::from_ref(&f));
        assert!(u.restored.is_empty());
    }

    #[test]
    fn a_dropped_entry_never_lets_another_file_reuse_its_saved_copy() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let (a, b, c) = (
            work.path().join("a.rs"),
            work.path().join("b.rs"),
            work.path().join("c.rs"),
        );
        for (f, t) in [(&a, "a0"), (&b, "b0"), (&c, "c0")] {
            std::fs::write(f, t).unwrap();
        }
        let cp = Checkpoints::open(root.path().to_path_buf());
        write(&cp, "s", "t", &a, "a1");
        write(&cp, "s", "t", &b, "b1");
        // a.rs is put back as it was: its entry and saved copy go.
        write(&cp, "s", "t", &a, "a0");
        write(&cp, "s", "t", &c, "c1");
        cp.undo_last("s").unwrap();
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "b0");
        assert_eq!(std::fs::read_to_string(&c).unwrap(), "c0");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a0");
    }

    #[test]
    fn a_failed_edit_of_a_file_too_large_to_save_leaves_no_checkpoint() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let small = work.path().join("a.rs");
        std::fs::write(&small, "v1").unwrap();
        let big = work.path().join("big.log");
        std::fs::write(&big, vec![b'x'; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        write(&cp, "s", "t1", &small, "v2");
        std::thread::sleep(std::time::Duration::from_millis(5));
        cp.record("s", "t2", &big).unwrap();
        cp.written("s", "t2", &big, fingerprint(&big).as_deref());
        assert_eq!(cp.undo_last("s").unwrap().turn_id, "t1");
        assert_eq!(std::fs::read_to_string(&small).unwrap(), "v1");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_behind_a_symlink_is_saved_and_restored() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let real = work.path().join("real.txt");
        let link = work.path().join("link.txt");
        std::fs::write(&real, "before").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        write(&cp, "s", "t", &link, "after");
        let u = cp.undo_last("s").unwrap();
        assert_eq!(u.restored, std::slice::from_ref(&link));
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "before");
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn undo_leaves_a_dangling_symlink_alone_and_reports_it() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let target = work.path().join("missing.txt");
        let link = work.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        write(&cp, "s", "t", &link, "created through link");
        let u = cp.undo_last("s").unwrap();
        assert!(u.removed.is_empty());
        assert!(u.restored.is_empty());
        assert_eq!(u.failed.len(), 1);
        assert_eq!(u.failed[0].0, link);
        assert!(
            u.failed[0].1.contains("could not be saved"),
            "{:?}",
            u.failed
        );
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn failed_writes_to_unreadable_paths_leave_no_phantom_checkpoint() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let f = work.path().join("a.rs");
        let dir = work.path().join("folder");
        std::fs::write(&f, "v1").unwrap();
        std::fs::create_dir(&dir).unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        write(&cp, "s", "t1", &f, "v2");

        // Turn 2: write under a regular file (ENOTDIR), never succeeds.
        let under_file = f.join("b.rs");
        cp.record("s", "t2", &under_file).unwrap();
        cp.written("s", "t2", &under_file, fingerprint(&under_file).as_deref());
        // Turn 3: write on a folder.
        cp.record("s", "t3", &dir).unwrap();
        cp.written("s", "t3", &dir, fingerprint(&dir).as_deref());
        // Turn 4 (unix): dangling symlink recorded but never written.
        #[cfg(unix)]
        {
            let link = work.path().join("dangling.txt");
            std::os::unix::fs::symlink(work.path().join("missing.txt"), &link).unwrap();
            cp.record("s", "t4", &link).unwrap();
            cp.written("s", "t4", &link, fingerprint(&link).as_deref());
        }

        let u = cp.undo_last("s").unwrap();
        assert_eq!(u.turn_id, "t1");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
        assert!(cp.undo_last("s").is_none());
    }

    #[test]
    fn a_deleted_file_too_large_to_save_stays_as_changed() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let small = work.path().join("a.rs");
        std::fs::write(&small, "v1").unwrap();
        let big = work.path().join("big.log");
        std::fs::write(&big, vec![b'x'; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        write(&cp, "s", "t1", &small, "v2");
        cp.record("s", "t2", &big).unwrap();
        let before = fingerprint(&big);
        std::fs::remove_file(&big).unwrap();
        cp.written("s", "t2", &big, before.as_deref());

        let u = cp.undo_last("s").unwrap();
        assert_eq!(u.turn_id, "t2");
        assert_eq!(u.changed_since, std::slice::from_ref(&big));
        assert_eq!(cp.undo_last("s").unwrap().turn_id, "t1");
        assert_eq!(std::fs::read_to_string(&small).unwrap(), "v1");
    }

    #[test]
    fn failed_atomic_restore_leaves_target_intact_and_cleans_temp_file() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let f = work.path().join("f.txt");
        std::fs::write(&f, "before").unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        write(&cp, "s", "t1", &f, "after");

        let blob = cp.existing_turn_dir("s", "t1").unwrap().join("0.bin");
        let saved = std::fs::read(&blob).unwrap();
        std::fs::remove_file(&blob).unwrap();

        let u = cp.undo_last("s").unwrap();
        assert_eq!(u.failed.len(), 1);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "after");
        let has_tmp = std::fs::read_dir(work.path())
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(".pipi-tmp-"));
        assert!(!has_tmp);

        std::fs::write(&blob, saved).unwrap();
        let u = cp.undo_last("s").unwrap();
        assert_eq!(u.restored, std::slice::from_ref(&f));
        assert!(u.failed.is_empty());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "before");
        assert!(cp.undo_last("s").is_none());
    }

    #[test]
    fn failed_in_place_restore_updates_after_so_retry_succeeds() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let f = work.path().join("f.txt");
        std::fs::write(&f, "before").unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        write(&cp, "s", "t1", &f, "after");

        let u = cp
            .undo_last_with("s", |_src, path, in_place| {
                *in_place = true;
                std::fs::write(path, "half")?;
                Err(std::io::Error::other("disk full"))
            })
            .unwrap();
        assert_eq!(u.failed.len(), 1);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "half");

        let u = cp.undo_last("s").unwrap();
        assert_eq!(u.restored, std::slice::from_ref(&f));
        assert!(u.failed.is_empty());
        assert!(u.changed_since.is_empty());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "before");
        assert!(cp.undo_last("s").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn restore_replaces_symlink_target_and_falls_back_in_place_for_hardlinks_and_readonly_dir() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        struct RestoreMode(PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }

        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        let no_tmp = |dir: &Path| {
            !std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with(".pipi-tmp-"))
        };

        // Symlink: replace the real target atomically (new inode) and keep the link.
        let real = work.path().join("real.txt");
        let link = work.path().join("link.txt");
        std::fs::write(&real, "before").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write(&cp, "s1", "t1", &link, "after");
        let old_real_ino = std::fs::metadata(&real).unwrap().ino();
        let u = cp.undo_last("s1").unwrap();
        assert_eq!(u.restored, std::slice::from_ref(&link));
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "before");
        assert_ne!(std::fs::metadata(&real).unwrap().ino(), old_real_ino);
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(no_tmp(work.path()));

        // Hard link (nlink > 1): copy in place so the inode and sibling stay in sync.
        let hl1 = work.path().join("hl1.txt");
        let hl2 = work.path().join("hl2.txt");
        std::fs::write(&hl1, "v1").unwrap();
        std::fs::hard_link(&hl1, &hl2).unwrap();
        let hl_ino = std::fs::metadata(&hl1).unwrap().ino();
        write(&cp, "s2", "t1", &hl1, "v2");
        let u = cp.undo_last("s2").unwrap();
        assert_eq!(u.restored, std::slice::from_ref(&hl1));
        assert_eq!(std::fs::read_to_string(&hl1).unwrap(), "v1");
        assert_eq!(std::fs::read_to_string(&hl2).unwrap(), "v1");
        assert_eq!(std::fs::metadata(&hl1).unwrap().ino(), hl_ino);
        assert_eq!(std::fs::metadata(&hl2).unwrap().ino(), hl_ino);
        assert!(no_tmp(work.path()));

        // Read-only dir with writable file: fall back to in-place copy.
        let ro = work.path().join("ro");
        std::fs::create_dir(&ro).unwrap();
        let ro_file = ro.join("f.txt");
        std::fs::write(&ro_file, "old").unwrap();
        std::fs::set_permissions(&ro_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let ro_ino = std::fs::metadata(&ro_file).unwrap().ino();
        write(&cp, "s3", "t1", &ro_file, "new");
        let _ro_guard = RestoreMode(ro.clone());
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        let u = cp.undo_last("s3").unwrap();
        assert_eq!(u.restored, std::slice::from_ref(&ro_file));
        assert_eq!(std::fs::read_to_string(&ro_file).unwrap(), "old");
        assert_eq!(std::fs::metadata(&ro_file).unwrap().ino(), ro_ino);
        assert!(no_tmp(&ro));
    }

    #[cfg(unix)]
    #[test]
    fn undo_keeps_existing_permissions_and_recreates_with_saved_permissions() {
        use std::os::unix::fs::PermissionsExt;

        struct RestoreMode(PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }

        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;

        // Existing target set to 0600 after the turn keeps 0600 (atomic path).
        let f = work.path().join("secret.txt");
        std::fs::write(&f, "v1").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        write(&cp, "s1", "t1", &f, "v2");
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        cp.undo_last("s1").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
        assert_eq!(mode(&f), 0o600);

        // Existing target set to 0600 after the turn keeps 0600 (in-place hardlink path).
        let hl1 = work.path().join("hl1.txt");
        let hl2 = work.path().join("hl2.txt");
        std::fs::write(&hl1, "v1").unwrap();
        std::fs::set_permissions(&hl1, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::hard_link(&hl1, &hl2).unwrap();
        write(&cp, "s2", "t1", &hl1, "v2");
        std::fs::set_permissions(&hl1, std::fs::Permissions::from_mode(0o600)).unwrap();
        cp.undo_last("s2").unwrap();
        assert_eq!(std::fs::read_to_string(&hl1).unwrap(), "v1");
        assert_eq!(mode(&hl1), 0o600);

        // Existing target set to 0600 after the turn keeps 0600 (in-place read-only dir path).
        let ro = work.path().join("ro");
        std::fs::create_dir(&ro).unwrap();
        let ro_file = ro.join("f.txt");
        std::fs::write(&ro_file, "v1").unwrap();
        std::fs::set_permissions(&ro_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        write(&cp, "s3", "t1", &ro_file, "v2");
        std::fs::set_permissions(&ro_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let _ro_guard = RestoreMode(ro.clone());
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        cp.undo_last("s3").unwrap();
        assert_eq!(std::fs::read_to_string(&ro_file).unwrap(), "v1");
        assert_eq!(mode(&ro_file), 0o600);

        // Missing target is recreated with the saved copy's permissions.
        let blob = work.path().join("blob.bin");
        std::fs::write(&blob, "saved").unwrap();
        std::fs::set_permissions(&blob, std::fs::Permissions::from_mode(0o600)).unwrap();
        let target = work.path().join("absent.txt");
        let mut in_place = false;
        restore_file(&blob, &target, &mut in_place).unwrap();
        assert!(!in_place);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "saved");
        assert_eq!(mode(&target), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn undo_preserves_target_group_when_chgrp_to_supplementary_group() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        let f = work.path().join("group.txt");
        std::fs::write(&f, "v1").unwrap();
        let initial_gid = std::fs::metadata(&f).unwrap().gid();

        // SAFETY: query supplementary group count with null pointer, then fill a sized buffer.
        let n = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        let groups = if n > 0 {
            let mut buf = vec![0 as libc::gid_t; n as usize];
            // SAFETY: `buf` has space for `n` entries.
            let m = unsafe { libc::getgroups(n, buf.as_mut_ptr()) };
            if m > 0 {
                buf.truncate(m as usize);
                buf
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        let Some(other_gid) = groups.into_iter().find(|&g| g != initial_gid) else {
            eprintln!("skipping: no supplementary group different from {initial_gid}");
            return;
        };

        write(&cp, "s1", "t1", &f, "v2");
        if let Err(e) = std::os::unix::fs::chown(&f, None, Some(other_gid)) {
            eprintln!("skipping: chown to supplementary group {other_gid} failed: {e}");
            return;
        }
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
        let old_ino = std::fs::metadata(&f).unwrap().ino();

        let u = cp.undo_last("s1").unwrap();
        assert_eq!(u.restored, std::slice::from_ref(&f));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
        let meta = std::fs::metadata(&f).unwrap();
        assert_eq!(meta.gid(), other_gid);
        assert_eq!(meta.permissions().mode() & 0o7777, 0o640);
        assert_ne!(meta.ino(), old_ino);
    }

    #[test]
    fn old_turns_beyond_the_cap_are_dropped() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let f = work.path().join("f.txt");
        std::fs::write(&f, "x").unwrap();
        let cp = Checkpoints::open(root.path().to_path_buf());
        for i in 0..KEEP_TURNS + 5 {
            cp.record("s", &format!("t{i}"), &f).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(cp.turn_dirs("s").len(), KEEP_TURNS);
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
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            written_file("write_file", r#"{"path":"~/n.txt"}"#, Some("/w")),
            Some(PathBuf::from(format!("{home}/n.txt")))
        );
        assert!(written_file("write_file", r#"{"path":"rel.txt"}"#, None)
            .unwrap()
            .is_absolute());
    }
}
