//! Terminal hygiene: keep stray stderr writes off the alternate screen.

use std::path::PathBuf;

use ratatui::crossterm::event::{DisableBracketedPaste, DisableMouseCapture, EnableMouseCapture};
use ratatui::crossterm::execute;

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

/// Escape sequences that switch off every input mode we may have turned on (mouse capture,
/// bracketed paste). Written on every exit path; disabling a mode that is off is harmless.
pub fn input_modes_off() -> Vec<u8> {
    let mut out = Vec::new();
    let _ = execute!(out, DisableMouseCapture, DisableBracketedPaste);
    out
}

/// Turn mouse capture on or off (`/mouse`, start-up).
pub fn set_mouse_capture(on: bool) {
    let mut out = std::io::stdout();
    let _ = if on {
        execute!(out, EnableMouseCapture)
    } else {
        execute!(out, DisableMouseCapture)
    };
}

/// Leave the TUI: input modes off, then ratatui's restore (raw mode, alternate screen).
pub fn restore_terminal() {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(&input_modes_off());
    let _ = out.flush();
    ratatui::restore();
}

/// Wrap the current panic hook (ratatui's, after `ratatui::init`) so stderr is
/// restored first and the message prints on the normal screen.
/// A panic ends the TUI only on the thread that runs it. A task or worker thread that panics is
/// caught by its runtime and the UI carries on: tearing the terminal down then would leave a live
/// event loop drawing on a cooked-mode screen.
fn ui_thread() -> bool {
    std::thread::current().name() == Some("main")
}

pub fn chain_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !ui_thread() {
            // stderr is redirected to the log while the TUI runs
            let t = std::thread::current();
            eprintln!(
                "panic in {}: {info}",
                t.name().unwrap_or("a background thread")
            );
            return;
        }
        restore_now();
        {
            use std::io::Write;
            let mut out = std::io::stdout();
            let _ = out.write_all(&input_modes_off());
            let _ = out.flush();
        }
        prev(info);
    }));
}

#[cfg(test)]
mod mode_tests {
    use super::*;

    #[test]
    fn only_the_main_thread_counts_as_the_ui() {
        let other = std::thread::Builder::new()
            .name("worker".into())
            .spawn(ui_thread)
            .unwrap()
            .join()
            .unwrap();
        assert!(!other);
    }

    #[test]
    fn restore_sequences_switch_off_mouse_and_paste() {
        let s = String::from_utf8(input_modes_off()).unwrap();
        // mouse tracking (button, drag, any-motion) and the SGR encoding
        for code in ["\x1b[?1000l", "\x1b[?1002l", "\x1b[?1003l", "\x1b[?1006l"] {
            assert!(s.contains(code), "missing {code:?} in {s:?}");
        }
        assert!(s.contains("\x1b[?2004l"), "bracketed paste off: {s:?}");
    }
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
