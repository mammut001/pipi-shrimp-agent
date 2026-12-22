//! A session's turn runs in one process at a time: a turn takes an exclusive, non-blocking
//! `flock` on `<dir>/<session>.lock` and holds it until the turn ends (the kernel drops it when
//! the process dies, so a crash never leaves a stale lock). Two processes (`run -c` and a chat,
//! or the desktop) would otherwise both append to the same conversation.

use std::fs::File;
use std::path::Path;

/// Held while a turn runs; dropping it releases the lock.
pub struct TurnLock(#[allow(dead_code)] File);

#[cfg(unix)]
impl Drop for TurnLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        // Closing is not enough: a child process being started on another thread holds a copy of
        // the descriptor until it execs, and the lock with it.
        // SAFETY: a valid fd owned by `self.0`.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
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

/// `Ok(Some(lock))` when this process may run the session's turn, `Ok(None)` when another
/// process holds it. Errors (no lock folder, ...) let the turn run unlocked.
pub fn try_lock(dir: &Path, session: &str) -> std::io::Result<Option<TurnLock>> {
    std::fs::create_dir_all(dir)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{}.lock", safe(session))))?;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: a valid fd owned by `file` for the whole call.
        let r = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if r != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(e);
        }
    }
    Ok(Some(TurnLock(file)))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_second_holder_is_refused_until_the_first_lets_go() {
        let d = tempfile::tempdir().unwrap();
        let first = try_lock(d.path(), "s1").unwrap();
        assert!(first.is_some());
        assert!(try_lock(d.path(), "s1").unwrap().is_none(), "held");
        assert!(
            try_lock(d.path(), "s2").unwrap().is_some(),
            "other sessions are free"
        );
        drop(first);
        assert!(try_lock(d.path(), "s1").unwrap().is_some(), "released");
    }

    #[test]
    fn a_copied_descriptor_does_not_keep_the_lock() {
        let d = tempfile::tempdir().unwrap();
        let lock = try_lock(d.path(), "s1").unwrap().unwrap();
        // What a forked child has until it execs.
        let copy = lock.0.try_clone().unwrap();
        drop(lock);
        assert!(try_lock(d.path(), "s1").unwrap().is_some(), "released");
        drop(copy);
    }
}
