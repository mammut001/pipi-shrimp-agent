//! Detached launch for `pipishrimp relay`: the run survives when the caller exits.

use crate::relay::StopFlag;
use crate::relay_log;
use serde_json::Value;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Printed as the first line when a run that would detach falls back to the foreground.
pub const FOREGROUND_NOTE: &str = "note: running in the foreground; this can take many minutes";

/// How long `live.json` must exist before the parent prints `Started:` and returns.
#[cfg(unix)]
const LIVE_WAIT: Duration = Duration::from_secs(5);
/// Maximum wait after `run.json` exists before the parent prints `Started:` and returns.
#[cfg(unix)]
const RECORD_WAIT: Duration = Duration::from_secs(20);
/// Poll interval while waiting for `run.json`, `live.json`, or child exit.
#[cfg(unix)]
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How long the parent waits for the child to exit after forwarding SIGTERM.
#[cfg(unix)]
const FORWARD_GRACE: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    Foreground,
    Detached,
}

/// Mode precedence:
/// 1. `--foreground`
/// 2. `--detach`
/// 3. `--resume`, or `--chain` and `--accept` both typed: foreground
/// 4. any other call: detached
///
/// Returns `(mode, warn_foreground_fallback)`.
pub fn decide_mode(
    foreground: bool,
    detach: bool,
    is_resume: bool,
    has_chain: bool,
    has_accept: bool,
    can_detach: bool,
) -> (RunMode, bool) {
    let want_detach = if foreground {
        false
    } else if detach {
        true
    } else {
        !(is_resume || (has_chain && has_accept))
    };
    if want_detach && can_detach {
        (RunMode::Detached, false)
    } else if want_detach {
        (RunMode::Foreground, true)
    } else {
        (RunMode::Foreground, false)
    }
}

/// Build the child argv from the parent's arguments (without argv[0]):
/// insert `--detached-child` right after `relay` and drop `--detach` before `--`.
pub fn build_child_args(args: &[OsString]) -> Vec<OsString> {
    let mut out = Vec::with_capacity(args.len() + 1);
    let mut saw_double_dash = false;
    let mut inserted = false;
    for arg in args {
        if !saw_double_dash && arg == "--" {
            saw_double_dash = true;
            out.push(arg.clone());
            continue;
        }
        if !saw_double_dash && !inserted && arg == "relay" {
            inserted = true;
            out.push(arg.clone());
            out.push(OsString::from("--detached-child"));
            continue;
        }
        if !saw_double_dash && inserted && (arg == "--detach" || arg == "--detached-child") {
            continue;
        }
        out.push(arg.clone());
    }
    out
}

/// Return the id of a live run in `cwd`'s repository whose task text equals `task`.
pub fn same_task_running(root: &Path, cwd: &Path, task: &str) -> Option<String> {
    let mut here = relay_log::Here::new(cwd);
    if !here.in_git() {
        return None;
    }
    relay_log::runs(root)
        .into_iter()
        .find(|r| {
            r["finished"].as_bool() != Some(true)
                && !relay_log::is_interrupted(r)
                && relay_log::alive(r) == Some(true)
                && r["task"].as_str() == Some(task)
                && here.owns(r)
        })
        .and_then(|r| r["id"].as_str().map(str::to_string))
}

pub fn format_already_running(id: &str) -> String {
    format!(
        "this task is already running as {id}. Wait: pipishrimp relay-wait {id}   Stop it first to start again: pipishrimp relay-stop {id}"
    )
}

pub fn format_started(id: &str) -> String {
    format!(
        "Started: {id} is still running and goes on when this command ends. Do not start it again.\n\
         Wait:  pipishrimp relay-wait {id}     (returns within 100 s; repeat until it prints a result)\n\
         Stop:  pipishrimp relay-stop {id}\n"
    )
}

/// Scan `root` for a run directory whose `run.json` records `pid == child_pid`.
/// Never writes to any record or takes a lock.
#[cfg(unix)]
fn find_run_for_pid(root: &Path, child_pid: u32) -> Option<(PathBuf, String)> {
    let rd = std::fs::read_dir(root).ok()?;
    for entry in rd.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(dir.join("run.json")) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if v["pid"].as_u64() == Some(u64::from(child_pid)) {
            let id = v["id"]
                .as_str()
                .map(str::to_string)
                .or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()))?;
            return Some((dir, id));
        }
    }
    None
}

#[cfg(unix)]
fn write_file_contents<W: Write>(out: &mut W, path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    if bytes.is_empty() {
        return false;
    }
    let _ = out.write_all(&bytes);
    let _ = out.flush();
    bytes.ends_with(b"\n")
}

#[cfg(unix)]
fn open_start_log(root: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    relay_log::make_private_dir(root)?;
    let pid = std::process::id();
    for attempt in 0u32..16 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
            .saturating_add(u128::from(attempt));
        let path = root.join(format!("start-{pid}-{nanos}.log"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not create a unique start log file",
    ))
}

#[cfg(unix)]
fn exit_code_of(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    if let Some(code) = status.code() {
        code
    } else if let Some(sig) = status.signal() {
        128 + sig
    } else {
        1
    }
}

/// Spawn `exe` with `child_args` in its own session, redirecting stdout and stderr to a private
/// `start-<pid>-<nanos>.log` file that is renamed to `<run dir>/output.log` once `run.json` shows
/// the child's pid.
#[cfg(unix)]
pub fn spawn_and_wait<W: Write>(
    out: &mut W,
    exe: &Path,
    child_args: &[OsString],
    log_root: &Path,
    stdin_task: Option<&str>,
    stop: &StopFlag,
) -> i32 {
    spawn_and_wait_with(
        out,
        exe,
        child_args,
        log_root,
        stdin_task,
        stop,
        LIVE_WAIT,
        RECORD_WAIT,
        POLL_INTERVAL,
    )
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn spawn_and_wait_with<W: Write>(
    out: &mut W,
    exe: &Path,
    child_args: &[OsString],
    log_root: &Path,
    stdin_task: Option<&str>,
    stop: &StopFlag,
    live_wait: Duration,
    record_wait: Duration,
    poll: Duration,
) -> i32 {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let (start_log, file) = match open_start_log(log_root) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("relay: could not create start log: {e}");
            return 2;
        }
    };
    let (Ok(stdout_file), Ok(stderr_file)) = (file.try_clone(), file.try_clone()) else {
        let _ = std::fs::remove_file(&start_log);
        eprintln!("relay: could not duplicate start log descriptor");
        return 2;
    };
    drop(file);

    let mut cmd = Command::new(exe);
    cmd.args(child_args)
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .stdin(if stdin_task.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    // SAFETY: `setsid` is async-signal-safe and takes no locks or allocations.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&start_log);
            eprintln!("relay: could not start detached run: {e}");
            return 2;
        }
    };
    let child_pid = child.id();

    // Feed a task read from stdin over a pipe on a helper thread so large tasks cannot deadlock.
    if let (Some(text), Some(mut stdin)) = (stdin_task, child.stdin.take()) {
        let bytes = text.as_bytes().to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }

    let mut log_path = start_log.clone();
    let mut found: Option<(PathBuf, String, Instant)> = None;
    let mut live_first_seen: Option<Instant> = None;
    let mut forwarded: Option<(i32, Instant)> = None;

    let try_attach_record = |found: &mut Option<(PathBuf, String, Instant)>,
                             log_path: &mut PathBuf| {
        if found.is_some() {
            return;
        }
        if let Some((dir, id)) = find_run_for_pid(log_root, child_pid) {
            let target = dir.join("output.log");
            if std::fs::rename(&start_log, &target).is_ok() {
                *log_path = target;
            }
            *found = Some((dir, id, Instant::now()));
        }
    };

    loop {
        try_attach_record(&mut found, &mut log_path);

        match child.try_wait() {
            Ok(Some(status)) => {
                try_attach_record(&mut found, &mut log_path);
                let _ = write_file_contents(out, &log_path);
                if found.is_none() {
                    let _ = std::fs::remove_file(&start_log);
                }
                return exit_code_of(status);
            }
            Ok(None) => {}
            Err(_) => {
                let _ = write_file_contents(out, &log_path);
                return 1;
            }
        }

        if let Some((sig_code, at)) = forwarded {
            if at.elapsed() >= FORWARD_GRACE {
                let _ = write_file_contents(out, &log_path);
                return sig_code;
            }
        } else if let Some(sig_code) = stop.exit_code() {
            if let Ok(pid) = libc::pid_t::try_from(child_pid) {
                if pid > 0 {
                    // SAFETY: `pid` is the live child we spawned above.
                    unsafe {
                        libc::kill(pid, libc::SIGTERM);
                    }
                }
            }
            forwarded = Some((sig_code, Instant::now()));
        } else if let Some((ref dir, ref id, seen_at)) = found {
            if dir.join("live.json").is_file() {
                live_first_seen.get_or_insert_with(Instant::now);
            } else {
                live_first_seen = None;
            }
            let live_ready = live_first_seen.is_some_and(|t| t.elapsed() >= live_wait);
            let record_old = seen_at.elapsed() >= record_wait;
            if live_ready || record_old {
                let ended_nl = write_file_contents(out, &log_path);
                if !ended_nl && log_path.metadata().is_ok_and(|m| m.len() > 0) {
                    let _ = writeln!(out);
                }
                let _ = write!(out, "{}", format_started(id));
                let _ = out.flush();
                return 0;
            }
        }

        std::thread::sleep(poll);
    }
}

#[cfg(not(unix))]
pub fn spawn_and_wait<W: Write>(
    _out: &mut W,
    _exe: &Path,
    _child_args: &[OsString],
    _log_root: &Path,
    _stdin_task: Option<&str>,
    _stop: &StopFlag,
) -> i32 {
    eprintln!("relay: detached mode is not supported on this platform");
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_precedence_matches_spec() {
        // 1. --foreground always wins (even with everything else missing).
        assert_eq!(
            decide_mode(true, false, false, false, false, true),
            (RunMode::Foreground, false)
        );
        // 2. --detach wins over --resume and explicit --chain --accept.
        assert_eq!(
            decide_mode(false, true, true, true, true, true),
            (RunMode::Detached, false)
        );
        // 3. --resume, or both --chain and --accept, stay in foreground.
        assert_eq!(
            decide_mode(false, false, true, false, false, true),
            (RunMode::Foreground, false)
        );
        assert_eq!(
            decide_mode(false, false, false, true, true, true),
            (RunMode::Foreground, false)
        );
        // 4. Missing --chain or --accept detaches.
        assert_eq!(
            decide_mode(false, false, false, false, false, true),
            (RunMode::Detached, false)
        );
        assert_eq!(
            decide_mode(false, false, false, true, false, true),
            (RunMode::Detached, false)
        );
        assert_eq!(
            decide_mode(false, false, false, false, true, true),
            (RunMode::Detached, false)
        );
        // No detach capability falls back to foreground with note.
        assert_eq!(
            decide_mode(false, false, false, false, false, false),
            (RunMode::Foreground, true)
        );
        assert_eq!(
            decide_mode(false, true, true, true, true, false),
            (RunMode::Foreground, true)
        );
    }

    #[test]
    fn build_child_args_inserts_marker_and_drops_detach() {
        let to_os = |xs: &[&str]| xs.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            build_child_args(&to_os(&["relay", "fix bug"])),
            to_os(&["relay", "--detached-child", "fix bug"])
        );
        assert_eq!(
            build_child_args(&to_os(&["--no-plugins", "relay", "--detach", "fix bug"])),
            to_os(&["--no-plugins", "relay", "--detached-child", "fix bug"])
        );
        assert_eq!(
            build_child_args(&to_os(&["relay", "fix bug", "--detach"])),
            to_os(&["relay", "--detached-child", "fix bug"])
        );
        assert_eq!(
            build_child_args(&to_os(&["relay", "--", "--detach"])),
            to_os(&["relay", "--detached-child", "--", "--detach"])
        );
    }

    #[cfg(unix)]
    #[test]
    fn same_task_running_matches_live_same_repo_and_exact_task() {
        use serde_json::json;
        let repo = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let init = |dir: &Path| {
            for args in [
                &["init", "-q"][..],
                &["config", "user.name", "t"],
                &["config", "user.email", "t@t"],
            ] {
                assert!(std::process::Command::new("git")
                    .current_dir(dir)
                    .args(args)
                    .status()
                    .unwrap()
                    .success());
            }
        };
        init(repo.path());
        init(other.path());
        let logs = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let write = |id: &str, v: Value| {
            let d = logs.path().join(id);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("run.json"), v.to_string()).unwrap();
        };
        write(
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": relay_log::now(), "pid": pid,
                "finished": false, "repo": other.path().display().to_string(),
                "task": "fix the bug"
            }),
        );
        write(
            "relay-2-0-0",
            json!({
                "id": "relay-2-0-0", "started": relay_log::now(), "pid": pid,
                "finished": true, "accepted": true, "repo": repo.path().display().to_string(),
                "task": "fix the bug"
            }),
        );
        assert_eq!(
            same_task_running(logs.path(), repo.path(), "fix the bug"),
            None
        );

        write(
            "relay-3-0-0",
            json!({
                "id": "relay-3-0-0", "started": relay_log::now(), "pid": pid,
                "finished": false, "repo": repo.path().display().to_string(),
                "task": "fix the bug"
            }),
        );
        assert_eq!(
            same_task_running(logs.path(), repo.path(), "fix the bug").as_deref(),
            Some("relay-3-0-0")
        );
        assert_eq!(
            same_task_running(logs.path(), repo.path(), "fix another bug"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn start_log_is_private_and_ignored_by_try_runs() {
        use std::os::unix::fs::PermissionsExt;
        let logs = tempfile::tempdir().unwrap();
        let (path, _file) = open_start_log(logs.path()).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("start-"));
        assert!(relay_log::try_runs(logs.path()).unwrap().is_empty());
    }
}
