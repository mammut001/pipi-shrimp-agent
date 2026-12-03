//! Terminal hygiene: keep stray stderr writes off the alternate screen.

use std::path::PathBuf;

pub fn log_path() -> Option<PathBuf> {
    crate::onboarding::config::config_dir().map(|d| d.join("pipishrimp-tui.log"))
}

#[cfg(unix)]
mod imp {
    use std::sync::atomic::{AtomicI32, Ordering};

    static SAVED: AtomicI32 = AtomicI32::new(-1);

    /// Restore fd 2 right away (also used by the panic hook, so a panic
    /// message reaches the real terminal instead of the log).
    pub fn restore_now() {
        let saved = SAVED.swap(-1, Ordering::SeqCst);
        if saved >= 0 {
            // SAFETY: `saved` is a valid fd we duplicated earlier and own.
            unsafe {
                libc::dup2(saved, 2);
                libc::close(saved);
            }
        }
    }

    pub struct StderrGuard;

    impl StderrGuard {
        /// Redirect fd 2 to the log file; `None` when the file can't be opened.
        pub fn redirect(path: &std::path::Path) -> Option<Self> {
            use std::os::fd::AsRawFd;
            if let Some(d) = path.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()?;
            // SAFETY: plain fd duplication; failures are checked.
            unsafe {
                let saved = libc::dup(2);
                if saved < 0 {
                    return None;
                }
                if libc::dup2(file.as_raw_fd(), 2) < 0 {
                    libc::close(saved);
                    return None;
                }
                SAVED.store(saved, Ordering::SeqCst);
            }
            Some(Self)
        }
    }

    impl Drop for StderrGuard {
        fn drop(&mut self) {
            restore_now();
        }
    }
}

#[cfg(not(unix))]
mod imp {
    pub fn restore_now() {}
    pub struct StderrGuard;
    impl StderrGuard {
        pub fn redirect(_: &std::path::Path) -> Option<Self> {
            None
        }
    }
}

pub use imp::{restore_now, StderrGuard};

/// Wrap the current panic hook (ratatui's, after `ratatui::init`) so stderr is
/// restored first and the message prints on the normal screen.
pub fn chain_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_now();
        prev(info);
    }));
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn redirects_and_restores_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.log");
        let g = StderrGuard::redirect(&p).expect("redirect");
        // Raw write to fd 2 lands in the file.
        unsafe {
            libc::write(2, b"stray\n".as_ptr().cast(), 6);
        }
        drop(g);
        assert!(std::fs::read_to_string(&p).unwrap().contains("stray"));
    }
}
