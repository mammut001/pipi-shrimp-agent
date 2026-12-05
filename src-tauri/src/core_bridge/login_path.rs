//! `PATH` for the core, as the user's terminal has it.
//!
//! Apps opened from the Finder or the Dock get launchd's minimal `PATH` (`/usr/bin:/bin:/usr/sbin:
//! /sbin`), so the core would not find `npx`, `node` or `uvx` (Homebrew, nvm, the Node installer),
//! which plugin MCP servers such as the browser plugins are started with. The shell asks the user's
//! login shell for its `PATH` once and starts the core with it.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

const MARK: &str = "__PIPISHRIMP_PATH__";
/// A slow profile (oh-my-zsh, nvm) takes a second or two; a broken one must not hold up the core.
const TIMEOUT: Duration = Duration::from_secs(5);

/// The `PATH` to start the core with: the login shell's entries first, then the app's own.
/// `None` on Windows, or when the shell does not answer in time (the core keeps the app's `PATH`).
/// Computed once; [`warm_up`] starts it early so the first core start does not wait.
pub fn core_path() -> Option<&'static str> {
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    PATH.get_or_init(|| {
        if cfg!(windows) {
            return None;
        }
        let login = from_login_shell()?;
        Some(merge(&login, &std::env::var("PATH").unwrap_or_default()))
    })
    .as_deref()
}

/// Ask the login shell in the background, at app start.
pub fn warm_up() {
    std::thread::spawn(|| {
        let _ = core_path();
    });
}

fn from_login_shell() -> Option<String> {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| s.starts_with('/'))
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "/bin/zsh"
            } else {
                "/bin/sh"
            }
            .to_string()
        });
    // -i and -l: zsh reads .zprofile and .zshrc, bash .bash_profile (and .bashrc from it).
    let mut child = Command::new(shell)
        .args(["-ilc", &format!("printf '{MARK}%s{MARK}' \"$PATH\"")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    // Read on a thread: something the profile starts in the background may keep the pipe open.
    std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        let _ = tx.send(out);
    });
    let out = rx.recv_timeout(TIMEOUT).ok();
    let _ = child.kill();
    let _ = child.wait();
    parse(&out?)
}

/// The value between the two marks (profiles may print their own text around it).
fn parse(out: &str) -> Option<String> {
    let start = out.find(MARK)? + MARK.len();
    let len = out[start..].find(MARK)?;
    let path = out[start..start + len].trim();
    (!path.is_empty()).then(|| path.to_string())
}

/// `login` entries first (a terminal's order), then the rest of `current`, without duplicates.
fn merge(login: &str, current: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    login
        .split(':')
        .chain(current.split(':'))
        .filter(|d| !d.is_empty() && seen.insert(*d))
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(test)]
mod tests {
    use super::{merge, parse, MARK};

    #[test]
    fn the_path_is_read_between_the_marks() {
        let out = format!("Welcome back!\n{MARK}/opt/homebrew/bin:/usr/bin{MARK}");
        assert_eq!(parse(&out).as_deref(), Some("/opt/homebrew/bin:/usr/bin"));
        assert_eq!(parse("no marks here"), None);
        assert_eq!(parse(&format!("{MARK}{MARK}")), None);
        assert_eq!(parse(&format!("{MARK}/usr/bin")), None);
    }

    #[test]
    fn login_entries_come_first_and_nothing_is_lost() {
        assert_eq!(
            merge(
                "/opt/homebrew/bin:/usr/bin:/bin",
                "/usr/bin:/bin:/usr/sbin:/sbin"
            ),
            "/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"
        );
        assert_eq!(merge("/a::/b", ""), "/a:/b");
    }

    #[cfg(unix)]
    #[test]
    fn a_real_login_shell_answers() {
        // Whatever shell this machine has: it must give a PATH that contains /bin or /usr/bin.
        if let Some(p) = super::from_login_shell() {
            assert!(p.split(':').any(|d| d == "/bin" || d == "/usr/bin"), "{p}");
        }
    }
}
