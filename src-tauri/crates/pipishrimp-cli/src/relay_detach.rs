//! Detached launch for `pipishrimp relay`: the run survives when the caller exits.

use crate::relay::StopFlag;
use crate::relay_log;
use serde_json::Value;
#[cfg(unix)]
use std::collections::HashSet;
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
/// Poll interval while waiting for another bare start's `flock`.
#[cfg(unix)]
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Exclusive `flock` held while checking for a duplicate bare run and waiting for the
/// detached child to write its `run.json` (or exit). Dropping it releases the lock.
#[cfg(unix)]
pub struct StartLock {
    _file: std::fs::File,
}

#[cfg(not(unix))]
pub struct StartLock;

/// Deterministic 128-bit FNV-1a hash so separate invocations pick the same lock file name.
#[cfg(unix)]
fn fnv1a_128(parts: &[&[u8]]) -> u128 {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET;
    for &part in parts {
        for &byte in part {
            hash ^= u128::from(byte);
            hash = hash.wrapping_mul(PRIME);
        }
    }
    hash
}

#[cfg(unix)]
fn start_lock_path(root: &Path, repo: &Path, task: &str) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let repo_bytes = repo.as_os_str().as_bytes();
    let repo_len = (repo_bytes.len() as u64).to_le_bytes();
    let hash = fnv1a_128(&[&repo_len, repo_bytes, task.as_bytes()]);
    // One byte of the hash: at most 256 files are ever left in `root`, and two tasks that share
    // one only wait for each other's start.
    root.join(format!("start-{:02x}.lock", hash & 0xff))
}

/// Take an exclusive `flock` on a private, close-on-exec file in `root` named from a hash of
/// the repository's common git directory and `task`.
///
/// Returns `Err(sig_code)` if `stop` is triggered while waiting, `Ok(None)` when outside a git
/// repository or when `flock` / opening the lock file fails, and `Ok(Some(lock))` while held.
#[cfg(unix)]
pub fn lock_start(
    root: &Path,
    cwd: &Path,
    task: &str,
    stop: &StopFlag,
) -> Result<Option<StartLock>, i32> {
    let Some(repo) = relay_log::common_dir(cwd) else {
        return Ok(None);
    };
    if relay_log::make_private_dir(root).is_err() {
        return Ok(None);
    }
    let path = start_lock_path(root, &repo, task);
    lock_start_file(&path, stop, LOCK_POLL_INTERVAL)
}

#[cfg(unix)]
fn lock_start_file(path: &Path, stop: &StopFlag, poll: Duration) -> Result<Option<StartLock>, i32> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
    {
        Ok(f) => f,
        Err(_) => return Ok(None),
    };
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is an open descriptor owned by `file`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags != -1 && (flags & libc::FD_CLOEXEC) == 0 {
        // SAFETY: `fd` is owned by `file`; keeps the lock descriptor out of child processes.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
    loop {
        if let Some(code) = stop.exit_code() {
            return Err(code);
        }
        // SAFETY: `fd` is an open descriptor owned by `file`.
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(Some(StartLock { _file: file }));
        }
        let raw = std::io::Error::last_os_error().raw_os_error();
        if raw == Some(libc::EWOULDBLOCK) || raw == Some(libc::EAGAIN) {
            std::thread::sleep(poll);
        } else if raw == Some(libc::EINTR) {
            if let Some(code) = stop.exit_code() {
                return Err(code);
            }
        } else {
            // Some network file systems do not support flock; proceed without it.
            return Ok(None);
        }
    }
}

#[cfg(not(unix))]
pub fn lock_start(
    _root: &Path,
    _cwd: &Path,
    _task: &str,
    _stop: &StopFlag,
) -> Result<Option<StartLock>, i32> {
    Ok(None)
}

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

/// Collect directory names currently in `root` so a spawned child cannot match an older
/// record whose pid was reused by the OS.
#[cfg(unix)]
fn existing_run_dirs(root: &Path) -> HashSet<OsString> {
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name())
        .collect()
}

/// Scan `root` for a run directory not in `skip` whose `run.json` records `pid == child_pid`.
/// Never writes to any record or takes a lock.
#[cfg(unix)]
fn find_run_for_pid(
    root: &Path,
    child_pid: u32,
    skip: &HashSet<OsString>,
) -> Option<(PathBuf, String)> {
    let rd = std::fs::read_dir(root).ok()?;
    for entry in rd.flatten() {
        if skip.contains(&entry.file_name()) {
            continue;
        }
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
/// the child's pid. Holds `start_lock` (when provided) until the child's record is found or the
/// child has ended.
#[cfg(unix)]
pub fn spawn_and_wait<W: Write>(
    out: &mut W,
    exe: &Path,
    child_args: &[OsString],
    log_root: &Path,
    stdin_task: Option<&str>,
    stop: &StopFlag,
    start_lock: Option<StartLock>,
) -> i32 {
    spawn_and_wait_with(
        out,
        exe,
        child_args,
        log_root,
        stdin_task,
        stop,
        start_lock,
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
    mut start_lock: Option<StartLock>,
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

    let existing = existing_run_dirs(log_root);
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
                             log_path: &mut PathBuf,
                             start_lock: &mut Option<StartLock>| {
        if found.is_some() {
            return;
        }
        if let Some((dir, id)) = find_run_for_pid(log_root, child_pid, &existing) {
            let target = dir.join("output.log");
            if std::fs::rename(&start_log, &target).is_ok() {
                *log_path = target;
            }
            *found = Some((dir, id, Instant::now()));
            drop(start_lock.take());
        }
    };

    loop {
        try_attach_record(&mut found, &mut log_path, &mut start_lock);

        match child.try_wait() {
            Ok(Some(status)) => {
                try_attach_record(&mut found, &mut log_path, &mut start_lock);
                drop(start_lock.take());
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
    _start_lock: Option<StartLock>,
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

    #[cfg(unix)]
    #[test]
    fn find_run_for_pid_skips_preexisting_record_with_same_pid() {
        use serde_json::json;
        let logs = tempfile::tempdir().unwrap();
        let child_pid = 42_424u32;
        let write = |id: &str, v: Value| {
            let d = logs.path().join(id);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("run.json"), v.to_string()).unwrap();
        };
        write(
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": relay_log::now(), "pid": child_pid,
                "finished": true, "accepted": true,
            }),
        );
        let before = existing_run_dirs(logs.path());
        assert_eq!(find_run_for_pid(logs.path(), child_pid, &before), None);

        write(
            "relay-2-0-0",
            json!({
                "id": "relay-2-0-0", "started": relay_log::now(), "pid": child_pid,
                "finished": false,
            }),
        );
        assert_eq!(
            find_run_for_pid(logs.path(), child_pid, &before),
            Some((logs.path().join("relay-2-0-0"), "relay-2-0-0".to_string()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn start_lock_is_private_cloexec_ignored_and_interruptible() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::io::AsRawFd;

        let logs = tempfile::tempdir().unwrap();
        let p1 = start_lock_path(logs.path(), Path::new("/repo/a"), "fix bug");
        let p2 = start_lock_path(logs.path(), Path::new("/repo/a"), "fix bug");
        let p3 = start_lock_path(logs.path(), Path::new("/repo/a"), "other bug");
        let p4 = start_lock_path(logs.path(), Path::new("/repo/b"), "fix bug");
        assert_eq!(p1, p2);
        assert_ne!(p1, p3);
        assert_ne!(p1, p4);
        let name = p1.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("start-") && name.ends_with(".lock"));

        let running = StopFlag::new();
        let lock = lock_start_file(&p1, &running, Duration::from_millis(5))
            .unwrap()
            .expect("first lock should succeed");
        let mode = std::fs::metadata(&p1).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // SAFETY: `lock._file` owns the descriptor.
        let fd_flags = unsafe { libc::fcntl(lock._file.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(fd_flags & libc::FD_CLOEXEC, 0);
        assert!(relay_log::try_runs(logs.path()).unwrap().is_empty());

        let stopped = StopFlag::new();
        stopped.request(143);
        assert_eq!(
            lock_start_file(&p1, &stopped, Duration::from_millis(5)).err(),
            Some(143)
        );

        drop(lock);
        assert!(lock_start_file(&p1, &running, Duration::from_millis(5))
            .unwrap()
            .is_some());
    }
}
