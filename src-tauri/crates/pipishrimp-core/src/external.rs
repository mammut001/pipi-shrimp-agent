//! Other coding agents on this machine, started as child processes.
//!
//! The table below was written from each tool's own `--help` (not from memory): how it takes one
//! prompt non-interactively, whether it can speak ACP, how it lists its models, and, only for tools
//! this was actually run with, the arguments that let it edit files unattended. Detection only
//! looks for the executable on PATH and runs nothing.
//!
//! An external agent always starts without the credentials and routing variables of the session
//! this process runs in (a child `claude` that inherited another agent's token answered 401), so it
//! uses its own saved login; nothing here reads or copies a credential.

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub struct KnownAgent {
    pub name: &'static str,
    /// The executable name looked up on PATH.
    pub binary: &'static str,
    /// How to run one prompt without the interactive UI.
    pub headless: &'static str,
    /// The argument that starts an ACP (Agent Client Protocol) server, if the tool has one.
    pub acp: Option<&'static str>,
    /// How the tool lists the models it can use, if it can.
    pub models: Option<&'static str>,
    /// The arguments for one prompt that may edit files and run commands without asking, `{prompt}`
    /// standing for the task. Only filled in for tools this was actually run with; `pipishrimp relay`
    /// refuses the others rather than guess flags that give a stranger write access.
    pub unattended: Option<&'static [&'static str]>,
}

pub const KNOWN: &[KnownAgent] = &[
    KnownAgent {
        name: "Claude Code",
        binary: "claude",
        headless: "claude -p <prompt>",
        acp: None,
        models: None,
        unattended: Some(&["-p", "{prompt}", "--permission-mode", "auto"]),
    },
    KnownAgent {
        name: "Antigravity",
        binary: "agy",
        headless: "agy -p <prompt>",
        acp: Some("agy acp"),
        models: Some("agy models"),
        unattended: Some(&["-p", "{prompt}", "--mode", "auto"]),
    },
    KnownAgent {
        name: "Command Code",
        binary: "cmd",
        headless: "cmd -p <prompt>",
        acp: Some("cmd acp"),
        models: Some("cmd --list-models"),
        unattended: None,
    },
    KnownAgent {
        name: "Grok",
        binary: "grok",
        headless: "grok -p <prompt>",
        acp: None,
        models: Some("grok models"),
        unattended: None,
    },
    KnownAgent {
        name: "opencode",
        binary: "opencode",
        headless: "opencode run <prompt>",
        acp: Some("opencode acp"),
        models: Some("opencode models"),
        unattended: None,
    },
    KnownAgent {
        name: "Cursor Agent",
        binary: "cursor-agent",
        headless: "cursor-agent -p <prompt>",
        acp: None,
        models: Some("cursor-agent models"),
        unattended: Some(&["-p", "{prompt}", "--force", "--sandbox", "enabled"]),
    },
    KnownAgent {
        name: "Qwen Code",
        binary: "qwen",
        headless: "qwen -p <prompt>",
        acp: None,
        models: None,
        unattended: None,
    },
    KnownAgent {
        name: "GitHub Copilot CLI",
        binary: "copilot",
        headless: "copilot -p <prompt>",
        acp: Some("copilot --acp"),
        models: None,
        unattended: None,
    },
];

pub struct Found {
    pub agent: &'static KnownAgent,
    pub path: PathBuf,
    pub version: Option<String>,
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// The known agents whose executable is in one of the directories of `path_var`. Runs nothing.
pub fn scan(path_var: &OsStr) -> Vec<Found> {
    let dirs: Vec<PathBuf> = std::env::split_paths(path_var).collect();
    KNOWN
        .iter()
        .filter_map(|agent| {
            let path = dirs
                .iter()
                .map(|d| d.join(agent.binary))
                .find(|p| is_executable(p))?;
            Some(Found {
                agent,
                path,
                version: None,
            })
        })
        .collect()
}

/// A command for an external agent: no stdin, and without the credentials and routing variables of the
/// session this process runs in (a child `claude` that inherited another agent's token answered 401).
pub fn clean_command(path: &Path) -> Command {
    let mut command = Command::new(path);
    command.stdin(Stdio::null());
    for (key, _) in std::env::vars() {
        if key.starts_with("ANTHROPIC_")
            || key.starts_with("CLAUDE")
            || key.starts_with("AI_AGENT")
            || key.starts_with("OPENAI_")
        {
            command.env_remove(key);
        }
    }
    command
}

/// `<tool> --version`, started like the relay starts external agents: no stdin, and without the
/// credentials and routing variables of whatever session this process runs in. Gives up after `limit`.
pub fn probe_version(path: &Path, limit: Duration) -> Option<String> {
    let mut command = clean_command(path);
    command
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait().ok()? {
            Some(_) => break,
            None if start.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    let out = child.wait_with_output().ok()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(80).collect())
}

// ---------------------------------------------------------------------------------------------
// Running one

pub fn known(binary: &str) -> Option<&'static KnownAgent> {
    KNOWN.iter().find(|a| a.binary == binary)
}

pub struct Outcome {
    pub exit: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub cancelled: bool,
}

impl Outcome {
    pub fn output(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

#[cfg(unix)]
fn kill_group(pid: u32) {
    // SAFETY: plain syscall; a negative pid addresses the process group started by `run_limited`.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_group(_pid: u32) {}

/// Run `command`, collecting stdout and stderr; stop it (and everything it started) when `limit`
/// passes or `cancel` is set.
pub fn run_limited(
    mut command: Command,
    limit: Duration,
    cancel: Option<&AtomicBool>,
) -> std::io::Result<Outcome> {
    // Its own process group, so stopping it can stop whatever it started: a child left holding the
    // output pipe would make us wait for it long after the tool itself was killed.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_string(&mut buf);
            }
            buf
        })
    };
    let out = reader(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err = reader(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let start = Instant::now();
    let (exit, timed_out, cancelled) = loop {
        if let Some(status) = child.try_wait()? {
            break (status.code(), false, false);
        }
        let cancelled = cancel.is_some_and(|c| c.load(Ordering::Relaxed));
        if cancelled || start.elapsed() > limit {
            kill_group(child.id());
            let _ = child.kill();
            let _ = child.wait();
            break (None, !cancelled, cancelled);
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    Ok(Outcome {
        exit,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
        timed_out,
        cancelled,
    })
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let mut c = Command::new("git");
    c.current_dir(dir)
        .args([
            "-c",
            "user.name=pipishrimp-relay",
            "-c",
            "user.email=relay@localhost",
        ])
        .args(args);
    run_limited(c, Duration::from_secs(60), None)
        .map(|o| o.output())
        .unwrap_or_default()
}

/// A checkout of the user's last commit on a new branch, in a temporary directory: where an
/// external agent may edit files without touching the user's own checkout.
pub struct Worktree {
    pub repo: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
}

impl Worktree {
    pub fn create(dir: &Path) -> Result<Worktree, String> {
        let top = git(dir, &["rev-parse", "--show-toplevel"]);
        let top = top.trim();
        let base = git(dir, &["rev-parse", "HEAD"]).trim().to_string();
        if top.is_empty() || base.is_empty() || !base.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!(
                "{} is not a git repository with a commit (external agents work in a git worktree)",
                dir.display()
            ));
        }
        let repo = PathBuf::from(top);
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let unique = format!(
            "{stamp}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let branch = format!("relay/{unique}");
        let path = std::env::temp_dir().join(format!("pipishrimp-relay-{unique}"));
        let made = git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &branch,
                &path.to_string_lossy(),
                &base,
            ],
        );
        if !path.exists() {
            return Err(format!("could not create a worktree: {}", made.trim()));
        }
        Ok(Worktree {
            repo,
            path,
            branch,
            base,
        })
    }

    /// Commit whatever the agent left, so each stage's changes are one commit.
    pub fn checkpoint(&self, label: &str) {
        git(&self.path, &["add", "-A"]);
        git(&self.path, &["commit", "-q", "--allow-empty", "-m", label]);
    }

    /// Files changed since the base commit.
    pub fn changed_files(&self) -> Vec<String> {
        git(&self.path, &["diff", "--name-only", &self.base, "HEAD"])
            .lines()
            .map(str::to_string)
            .collect()
    }

    pub fn diff_stat(&self) -> String {
        git(&self.path, &["diff", "--stat", &self.base, "HEAD"])
    }

    /// Delete the worktree and its branch (used when the agent changed nothing).
    pub fn discard(&self) {
        git(
            &self.repo,
            &[
                "worktree",
                "remove",
                "--force",
                &self.path.to_string_lossy(),
            ],
        );
        git(&self.repo, &["branch", "-D", &self.branch]);
    }
}

pub fn tail(text: &str, max_chars: usize) -> String {
    let n = text.chars().count();
    if n <= max_chars {
        return text.to_string();
    }
    text.chars().skip(n - max_chars).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Done,
    Failed,
    TimedOut,
    Cancelled,
}

pub struct TaskResult {
    pub status: TaskStatus,
    /// What to tell the agent that asked: the tool's own final words plus where its changes are.
    pub summary: String,
}

/// The arguments for one unattended turn of `agent` with `prompt`.
pub fn unattended_argv(agent: &KnownAgent, prompt: &str) -> Vec<String> {
    agent
        .unattended
        .unwrap_or(&[])
        .iter()
        .map(|a| a.replace("{prompt}", prompt))
        .collect()
}

/// Run `task` with an external agent in a fresh worktree of the git repository at `work_dir`.
/// Blocking; call it from a blocking thread. The user's checkout is never touched: the changes
/// are left on a branch (or nothing is left when the agent changed no file).
pub fn run_task(
    found: &Found,
    task: &str,
    work_dir: &Path,
    limit: Duration,
    cancel: &AtomicBool,
) -> TaskResult {
    let fail = |summary: String| TaskResult {
        status: TaskStatus::Failed,
        summary,
    };
    if found.agent.unattended.is_none() {
        return fail(format!(
            "{} has no verified unattended mode yet, so it cannot be started for a task",
            found.agent.binary
        ));
    }
    let wt = match Worktree::create(work_dir) {
        Ok(w) => w,
        Err(e) => return fail(e),
    };
    let mut command = clean_command(&found.path);
    command
        .current_dir(&wt.path)
        .args(unattended_argv(found.agent, task));
    let outcome = match run_limited(command, limit, Some(cancel)) {
        Ok(o) => o,
        Err(e) => {
            wt.discard();
            return fail(format!("could not start {}: {e}", found.agent.binary));
        }
    };
    wt.checkpoint(&format!("{} worker", found.agent.binary));
    let files = wt.changed_files();
    let said = outcome.stdout.trim();
    let mut summary = if said.is_empty() {
        String::new()
    } else {
        format!("{}\n\n", tail(said, 3000))
    };
    if files.is_empty() {
        wt.discard();
        summary.push_str("It changed no files.");
    } else {
        summary.push_str(&format!(
            "It changed {} file(s), on branch {} (worktree {}), not in your checkout. Review: git diff {}..{}   Keep: git merge {}\n{}",
            files.len(),
            wt.branch,
            wt.path.display(),
            wt.base,
            wt.branch,
            wt.branch,
            wt.diff_stat().trim()
        ));
    }
    let status = if outcome.cancelled {
        TaskStatus::Cancelled
    } else if outcome.timed_out {
        TaskStatus::TimedOut
    } else if outcome.exit == Some(0) {
        TaskStatus::Done
    } else {
        summary = format!(
            "{} exited with {}.\n{}\n\n{}",
            found.agent.binary,
            outcome
                .exit
                .map_or("no status".to_string(), |c| c.to_string()),
            tail(outcome.stderr.trim(), 1500),
            summary
        );
        TaskStatus::Failed
    };
    TaskResult { status, summary }
}
