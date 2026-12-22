//! Acceptance-command runner. Unlike the TS port (which routes through the
//! tool executor) this spawns the shell directly via `tokio::process`: the
//! gate is the runtime's own verification and bypasses tool permissions, same
//! as the TS default of `permissionMode: 'bypass'`.

use super::contract::{AcceptanceCommand, DEFAULT_ACCEPTANCE_TIMEOUT_MS};
use serde::{Deserialize, Serialize};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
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

/// Cap kept per stream so a chatty command cannot exhaust memory: the first and the last half,
/// because a failure is announced at the end (a summary, a traceback) as often as at the start.
const MAX_CAPTURE_BYTES: usize = 64 * 1024;

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}\n... [truncated]")
}

/// stdout, stderr and detail of a finished command, untruncated.
fn full_output(result: &AcceptanceCommandResult) -> String {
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
    parts.join("\n")
}

pub fn format_acceptance_output_for_repair(
    result: &AcceptanceCommandResult,
    max_chars: usize,
) -> String {
    let combined = full_output(result);
    truncate_chars(
        if combined.is_empty() {
            "(no output)"
        } else {
            &combined
        },
        max_chars,
    )
}

/// Note saying which acceptance commands already fail before the model changes anything, worded
/// by what happened (a command that could not run or timed out is not "failing"). A failing
/// command shows the END of its output, where the error is.
pub fn baseline_note(results: &[AcceptanceCommandResult]) -> String {
    let mut blocks = Vec::new();
    for r in results
        .iter()
        .filter(|r| r.status != AcceptanceRunStatus::Pass)
    {
        let what = match (r.status, r.exit_code) {
            (AcceptanceRunStatus::Blocked, _) => "could not run".to_string(),
            (_, Some(c)) => format!("already fails (exit {c})"),
            (_, None) => "did not finish (timed out or was killed)".to_string(),
        };
        // stdout then stderr, as a terminal shows them: the end is the end of the stderr. The
        // detail line only when there is nothing else to show.
        let mut output = [r.stdout.as_str(), r.stderr.as_str()]
            .iter()
            .filter(|s| !s.trim().is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("\n");
        if output.is_empty() {
            output = r.detail.clone().unwrap_or_default();
        }
        let lines: Vec<&str> = output.lines().collect();
        let tail = lines[lines.len().saturating_sub(20)..].join("\n");
        let n = tail.chars().count();
        let tail: String = if n > 1500 {
            tail.chars().skip(n - 1500).collect()
        } else {
            tail
        };
        let tail = if tail.is_empty() {
            "(no output)".to_string()
        } else {
            tail
        };
        blocks.push(format!(
            "Before any change, `{}` {what}:\n{tail}",
            r.command
        ));
    }
    if blocks.is_empty() {
        return "Before any change, the acceptance commands already pass.".into();
    }
    truncate_chars(&blocks.join("\n"), 4000)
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

/// What one output stream has produced so far, shared with its reader so that it survives the
/// reader being abandoned.
#[derive(Default)]
struct Capture {
    head: Vec<u8>,
    tail: Vec<u8>,
    omitted: usize,
}

impl Capture {
    fn push(&mut self, mut bytes: &[u8]) {
        let half = MAX_CAPTURE_BYTES / 2;
        if self.head.len() < half {
            let take = bytes.len().min(half - self.head.len());
            self.head.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
        }
        // Past the head: keep the last `half` bytes, counting what falls out.
        self.tail.extend_from_slice(bytes);
        if self.tail.len() > half {
            let drop = self.tail.len() - half;
            self.tail.drain(..drop);
            self.omitted += drop;
        }
    }

    fn text(&self) -> String {
        let mut out = String::from_utf8_lossy(&self.head).into_owned();
        if self.omitted > 0 {
            out.push_str(&format!("\n... [{} bytes omitted] ...\n", self.omitted));
        }
        out.push_str(&String::from_utf8_lossy(&self.tail));
        out
    }
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(mut r: R, into: Arc<Mutex<Capture>>) {
    let mut chunk = [0u8; 8192];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Ok(mut capture) = into.lock() {
                    capture.push(&chunk[..n]);
                }
            }
        }
    }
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

/// A reader of one output stream, and what it has read.
struct Stream {
    task: tokio::task::JoinHandle<()>,
    capture: Arc<Mutex<Capture>>,
}

impl Stream {
    fn read<R: tokio::io::AsyncRead + Unpin + Send + 'static>(r: R) -> Self {
        let capture = Arc::new(Mutex::new(Capture::default()));
        let task = tokio::spawn(read_capped(r, capture.clone()));
        Self { task, capture }
    }

    /// Wait briefly for the end of the stream, then take what there is.
    async fn drain(mut self) -> String {
        if tokio::time::timeout(Duration::from_secs(2), &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
        }
        self.capture.lock().map(|c| c.text()).unwrap_or_default()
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
    // Taken now: `id()` is `None` once the child has been waited for.
    let pid = child.id();
    let _running = pid.map(Running::new);
    let out = Stream::read(child.stdout.take().unwrap());
    let err = Stream::read(child.stderr.take().unwrap());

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
    // However it ended, nothing it started stays behind: a server left running would keep its
    // port, and the next run of this check would test the old one.
    #[cfg(unix)]
    if let Some(pid) = pid {
        // SAFETY: plain kill(2) on the process group we created above (pgid == pid).
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    if !matches!(end, End::Exited(_)) {
        let _ = child.kill().await;
    }
    // A process that left the group (`setsid`) can still hold the pipes: never wait long.
    let stdout = out.drain().await;
    let stderr = err.drain().await;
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

    /// A server left in the background must not answer the next run of the check.
    #[tokio::test]
    async fn a_command_that_exits_takes_its_background_processes_along() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = AcceptanceCommand::new(
            "(i=0; while [ $i -lt 100 ]; do echo x >> beat; sleep 0.1; i=$((i+1)); done) \
             >/dev/null 2>&1 & sleep 0.3",
        );
        let r = run_acceptance_commands(&[cmd], &deps(dir.path())).await;
        assert_eq!(r[0].status, AcceptanceRunStatus::Pass);
        let size = || std::fs::metadata(dir.path().join("beat")).map_or(0, |m| m.len());
        tokio::time::sleep(Duration::from_millis(300)).await;
        let before = size();
        assert!(before > 0, "the background process never ran");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(before, size(), "the background process is still running");
    }

    /// `setsid` leaves the group, so it survives and keeps the pipes open.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn output_is_kept_when_a_detached_process_holds_the_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = AcceptanceCommand::new("setsid sleep 8 & sleep 0.3; echo hi; echo oops >&2");
        let r = run_acceptance_commands(&[cmd], &deps(dir.path())).await;
        assert_eq!(r[0].status, AcceptanceRunStatus::Pass);
        assert_eq!(r[0].stdout.trim(), "hi");
        assert_eq!(r[0].stderr.trim(), "oops");
    }

    fn result(
        command: &str,
        status: AcceptanceRunStatus,
        exit_code: Option<i32>,
        stdout: &str,
    ) -> AcceptanceCommandResult {
        AcceptanceCommandResult {
            command: command.into(),
            status,
            exit_code,
            stdout: stdout.into(),
            stderr: String::new(),
            detail: None,
            duration_ms: 0,
        }
    }

    #[test]
    fn baseline_note_says_so_when_everything_passes() {
        let r = [result(
            "make check",
            AcceptanceRunStatus::Pass,
            Some(0),
            "ok",
        )];
        assert_eq!(
            baseline_note(&r),
            "Before any change, the acceptance commands already pass."
        );
    }

    #[test]
    fn baseline_note_keeps_the_last_20_lines_of_a_failure() {
        let out: String = (1..=30).map(|i| format!("line {i}\n")).collect();
        let r = [result(
            "make check",
            AcceptanceRunStatus::Failed,
            Some(2),
            &out,
        )];
        let note = baseline_note(&r);
        assert!(note.starts_with("Before any change, `make check` already fails (exit 2):\n"));
        assert!(note.contains("line 11\n"));
        assert!(note.ends_with("line 30"));
        assert!(!note.contains("line 10"));
    }

    #[test]
    fn baseline_note_caps_the_tail_at_1500_chars_keeping_the_end() {
        let out = format!("{}END", "a".repeat(3000));
        let r = [result(
            "make check",
            AcceptanceRunStatus::Failed,
            Some(1),
            &out,
        )];
        let note = baseline_note(&r);
        assert!(note.ends_with(&format!("{}END", "a".repeat(1497))));
        assert!(!note.contains(&"a".repeat(1498)));
    }

    #[test]
    fn baseline_note_names_a_blocked_command_without_exit_code() {
        let mut r = result("make check", AcceptanceRunStatus::Blocked, None, "");
        r.detail = Some("no project folder".into());
        let note = baseline_note(&[r]);
        // Not "already fails": nothing ran.
        assert!(note.contains("`make check` could not run:"), "{note}");
        assert!(!note.contains("already fails"));
        assert!(note.ends_with("no project folder"), "{note}");
    }

    #[test]
    fn baseline_note_says_when_a_command_did_not_finish() {
        let mut r = result("make check", AcceptanceRunStatus::Failed, None, "");
        r.detail = Some("the command timed out (120000 ms).".into());
        let note = baseline_note(&[r]);
        assert!(
            note.contains("`make check` did not finish (timed out or was killed):"),
            "{note}"
        );
        assert!(
            note.ends_with("the command timed out (120000 ms)."),
            "{note}"
        );
    }

    #[test]
    fn baseline_note_ends_with_the_stderr_not_with_a_detail_line() {
        let mut r = result(
            "pytest",
            AcceptanceRunStatus::Failed,
            Some(1),
            "collected 3 items",
        );
        r.stderr = "Traceback...\nValueError: boom".into();
        r.detail = Some("exit code 1".into());
        let note = baseline_note(&[r]);
        assert!(note.ends_with("ValueError: boom"), "{note}");
        assert!(!note.contains("detail:"), "{note}");
    }

    async fn read_all(bytes: Vec<u8>) -> String {
        Stream::read(std::io::Cursor::new(bytes)).drain().await
    }

    #[tokio::test]
    async fn a_long_stream_keeps_its_start_and_its_end() {
        let big: String = (0..40_000).map(|i| format!("line {i}\n")).collect();
        assert!(big.len() > 2 * MAX_CAPTURE_BYTES);
        let got = read_all(big.clone().into_bytes()).await;
        assert!(got.starts_with("line 0\n"), "start");
        assert!(
            got.ends_with("line 39999\n"),
            "the end is kept, not cut off"
        );
        assert!(got.contains("bytes omitted"));
        assert!(got.len() <= MAX_CAPTURE_BYTES + 64);
        // A short stream is returned whole.
        let small = read_all(b"ok\n".to_vec()).await;
        assert_eq!(small, "ok\n");
    }

    #[test]
    fn baseline_note_lists_only_failing_commands_and_caps_the_whole_note() {
        let long = "b".repeat(1400);
        let r = [
            result("fine", AcceptanceRunStatus::Pass, Some(0), "ok"),
            result("bad 1", AcceptanceRunStatus::Failed, Some(1), &long),
            result("bad 2", AcceptanceRunStatus::Failed, Some(1), &long),
            result("bad 3", AcceptanceRunStatus::Failed, Some(1), &long),
            result("bad 4", AcceptanceRunStatus::Failed, Some(1), &long),
        ];
        let note = baseline_note(&r);
        assert!(!note.contains("`fine`"));
        assert!(note.contains("`bad 1`"));
        assert!(note.chars().count() <= 4100);
        assert!(note.ends_with("[truncated]"));
    }
}
