//! Acceptance-command runner. Unlike the TS port (which routes through the
//! tool executor) this spawns the shell directly via `tokio::process`: the
//! gate is the runtime's own verification and bypasses tool permissions, same
//! as the TS default of `permissionMode: 'bypass'`.

use super::contract::{AcceptanceCommand, DEFAULT_ACCEPTANCE_TIMEOUT_MS};
use serde::{Deserialize, Serialize};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AcceptanceRunStatus {
    Pass,
    Failed,
    /// Could not be executed at all (no workDir, spawn failure).
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AcceptanceCommandResult {
    pub command: String,
    pub status: AcceptanceRunStatus,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub detail: Option<String>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Default)]
pub struct AcceptanceRunDeps {
    pub work_dir: Option<String>,
    pub cancel: Option<CancellationToken>,
}

/// Cap kept per stream so a chatty command cannot exhaust memory.
const MAX_CAPTURE_BYTES: usize = 64 * 1024;

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}\n... [truncated]")
}

pub fn format_acceptance_output_for_repair(
    result: &AcceptanceCommandResult,
    max_chars: usize,
) -> String {
    let mut parts = Vec::new();
    if !result.stdout.is_empty() {
        parts.push(format!("stdout:\n{}", result.stdout));
    }
    if !result.stderr.is_empty() {
        parts.push(format!("stderr:\n{}", result.stderr));
    }
    if let Some(d) = &result.detail {
        parts.push(format!("detail: {d}"));
    }
    let combined = parts.join("\n");
    truncate_chars(
        if combined.is_empty() {
            "(no output)"
        } else {
            &combined
        },
        max_chars,
    )
}

fn blocked(command: &str, detail: String) -> AcceptanceCommandResult {
    AcceptanceCommandResult {
        command: command.into(),
        status: AcceptanceRunStatus::Blocked,
        exit_code: None,
        stdout: String::new(),
        stderr: String::new(),
        detail: Some(detail),
        duration_ms: 0,
    }
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(mut r: R) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if buf.len() < MAX_CAPTURE_BYTES {
                    let take = n.min(MAX_CAPTURE_BYTES - buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Process groups of the acceptance commands running now, so a host that is about to exit can
/// take them down: each runs in its own group (a timeout kills it whole), which a signal sent
/// to the host never reaches.
static RUNNING: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

/// Kill every running acceptance command with everything it started.
pub fn kill_running() {
    let pids: Vec<u32> = RUNNING.lock().map(|g| g.clone()).unwrap_or_default();
    #[cfg(unix)]
    for pid in pids {
        // SAFETY: plain kill(2) on a process group created in `run_one` (pgid == pid).
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pids;
}

/// Registers a command for [`kill_running`] until dropped.
struct Running(u32);
impl Running {
    fn new(pid: u32) -> Self {
        if let Ok(mut g) = RUNNING.lock() {
            g.push(pid);
        }
        Self(pid)
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        if let Ok(mut g) = RUNNING.lock() {
            g.retain(|p| *p != self.0);
        }
    }
}

async fn drain(mut task: tokio::task::JoinHandle<String>) -> String {
    match tokio::time::timeout(Duration::from_secs(2), &mut task).await {
        Ok(r) => r.unwrap_or_default(),
        Err(_) => {
            task.abort();
            String::new()
        }
    }
}

async fn run_one(
    item: &AcceptanceCommand,
    work_dir: &str,
    cancel: Option<&CancellationToken>,
) -> AcceptanceCommandResult {
    let started = Instant::now();
    let timeout = Duration::from_millis(item.timeout_ms.unwrap_or(DEFAULT_ACCEPTANCE_TIMEOUT_MS));
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(&item.command);
        c
    } else {
        let mut c = Command::new("sh");
        c.arg("-c").arg(&item.command);
        c
    };
    cmd.current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Own process group, so a timeout/cancel can kill everything the command started (not just
    // `sh`: on dash `sh -c "sleep 30"` keeps `sleep` as a child holding our output pipes).
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return blocked(
                &item.command,
                format!("the acceptance command could not start: {e}"),
            )
        }
    };
    let _running = child.id().map(Running::new);
    let out_task = tokio::spawn(read_capped(child.stdout.take().unwrap()));
    let err_task = tokio::spawn(read_capped(child.stderr.take().unwrap()));

    let never = CancellationToken::new();
    let cancel = cancel.unwrap_or(&never);
    enum End {
        Exited(std::io::Result<std::process::ExitStatus>),
        TimedOut,
        Cancelled,
    }
    let end = tokio::select! {
        r = child.wait() => End::Exited(r),
        _ = tokio::time::sleep(timeout) => End::TimedOut,
        _ = cancel.cancelled() => End::Cancelled,
    };
    if !matches!(end, End::Exited(_)) {
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            // SAFETY: plain kill(2) on the process group we created above (pgid == pid).
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
        let _ = child.kill().await;
    }
    // A background process the command left running can still hold the pipes: never wait long.
    let stdout = drain(out_task).await;
    let stderr = drain(err_task).await;
    let duration_ms = started.elapsed().as_millis() as u64;
    let (status, exit_code, detail) = match end {
        End::Exited(Ok(s)) => match s.code() {
            Some(0) => (AcceptanceRunStatus::Pass, Some(0), None),
            Some(c) => (
                AcceptanceRunStatus::Failed,
                Some(c),
                Some(format!("the command exited with {c}.")),
            ),
            None => (
                AcceptanceRunStatus::Failed,
                None,
                Some("the command was killed by a signal.".to_string()),
            ),
        },
        End::Exited(Err(e)) => (AcceptanceRunStatus::Failed, None, Some(e.to_string())),
        End::TimedOut => (
            AcceptanceRunStatus::Failed,
            None,
            Some(format!(
                "the command timed out ({} ms).",
                timeout.as_millis()
            )),
        ),
        End::Cancelled => (
            AcceptanceRunStatus::Failed,
            None,
            Some("the command was cancelled.".to_string()),
        ),
    };
    AcceptanceCommandResult {
        command: item.command.clone(),
        status,
        exit_code,
        stdout,
        stderr,
        detail,
        duration_ms,
    }
}

/// Run commands sequentially (all of them, even after a failure, like TS).
/// Without a `work_dir` every command is reported `Blocked`.
pub async fn run_acceptance_commands(
    commands: &[AcceptanceCommand],
    deps: &AcceptanceRunDeps,
) -> Vec<AcceptanceCommandResult> {
    let Some(dir) = deps.work_dir.as_deref() else {
        return commands
            .iter()
            .map(|c| {
                blocked(
                    &c.command,
                    "acceptance commands need a project folder, and this session has none (workDir).".into(),
                )
            })
            .collect();
    };
    let mut out = Vec::with_capacity(commands.len());
    for c in commands {
        out.push(run_one(c, dir, deps.cancel.as_ref()).await);
    }
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn deps(dir: &std::path::Path) -> AcceptanceRunDeps {
        AcceptanceRunDeps {
            work_dir: Some(dir.to_string_lossy().into()),
            cancel: None,
        }
    }

    #[tokio::test]
    async fn pass_fail_and_output_capture() {
        let dir = tempfile::tempdir().unwrap();
        let cmds = vec![
            AcceptanceCommand::new("echo hello"),
            AcceptanceCommand::new("echo oops >&2; exit 3"),
        ];
        let r = run_acceptance_commands(&cmds, &deps(dir.path())).await;
        assert_eq!(r[0].status, AcceptanceRunStatus::Pass);
        assert_eq!(r[0].stdout.trim(), "hello");
        assert_eq!(r[1].status, AcceptanceRunStatus::Failed);
        assert_eq!(r[1].exit_code, Some(3));
        assert!(r[1].stderr.contains("oops"));
        assert!(format_acceptance_output_for_repair(&r[1], 4000).contains("stderr:"));
    }

    #[tokio::test]
    async fn runs_in_work_dir_and_blocks_without_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker.txt"), "x").unwrap();
        let r = run_acceptance_commands(
            &[AcceptanceCommand::new("test -f marker.txt")],
            &deps(dir.path()),
        )
        .await;
        assert_eq!(r[0].status, AcceptanceRunStatus::Pass);
        let r = run_acceptance_commands(
            &[AcceptanceCommand::new("true")],
            &AcceptanceRunDeps::default(),
        )
        .await;
        assert_eq!(r[0].status, AcceptanceRunStatus::Blocked);
    }

    #[tokio::test]
    async fn timeout_kills_command() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = AcceptanceCommand {
            command: "sleep 30".into(),
            timeout_ms: Some(100),
        };
        let r = run_acceptance_commands(&[cmd], &deps(dir.path())).await;
        assert_eq!(r[0].status, AcceptanceRunStatus::Failed);
        assert!(r[0].detail.as_deref().unwrap().contains("timed out"));
        assert!(r[0].duration_ms < 5000);
    }

    /// A compound command keeps `sh` alive as the parent of `sleep` on every platform; killing only
    /// the shell used to leave `sleep` holding the output pipes until it ended.
    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = AcceptanceCommand {
            command: "sleep 30; true".into(),
            timeout_ms: Some(100),
        };
        let r = run_acceptance_commands(&[cmd], &deps(dir.path())).await;
        assert_eq!(r[0].status, AcceptanceRunStatus::Failed);
        assert!(r[0].duration_ms < 3000, "took {} ms", r[0].duration_ms);
    }

    /// A background process left running by a finished command must not stall the run.
    #[cfg(unix)]
    #[tokio::test]
    async fn background_process_holding_the_pipes_does_not_stall() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = AcceptanceCommand {
            command: "sleep 6 & echo hi".into(),
            timeout_ms: Some(10_000),
        };
        let r = run_acceptance_commands(&[cmd], &deps(dir.path())).await;
        assert_eq!(r[0].status, AcceptanceRunStatus::Pass);
        assert!(r[0].duration_ms < 4500, "took {} ms", r[0].duration_ms);
    }
}
