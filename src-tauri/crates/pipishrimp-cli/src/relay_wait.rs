//! `pipishrimp relay-wait` and `pipishrimp relay-stop`.

use crate::relay::StopFlag;
use crate::relay_log::{
    self, alive, continue_command, is_interrupted, one_line, pick_run, pid_alive, result_word,
    still_running, try_runs, Here, RunPick,
};
use crate::relay_status;
use pipishrimp_core::external::GIT_REPO_VARS;
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_SECS: u64 = 100;
const OUTPUT_TAIL_BYTES: usize = 8 * 1024;
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const STOP_SLICE: Duration = Duration::from_millis(100);
const FINAL_PID_GRACE: Duration = Duration::from_secs(10);
const STOP_WAIT: Duration = Duration::from_secs(15);
const RECENT_RUN_SECS: u64 = 24 * 60 * 60;

fn is_running(run: &Value) -> bool {
    run["finished"].as_bool() != Some(true) && !is_interrupted(run) && alive(run) == Some(true)
}

fn is_ended(run: &Value) -> bool {
    run["finished"].as_bool() == Some(true) || is_interrupted(run) || alive(run) == Some(false)
}

fn is_recent(run: &Value, now: u64) -> bool {
    run["started"]
        .as_u64()
        .is_some_and(|started| now.saturating_sub(started) < RECENT_RUN_SECS)
}

fn read_run_json(dir: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(dir.join("run.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// Select the target run for `relay-wait` or `relay-stop`.
/// Returns `(run, is_recent_ended)` where `is_recent_ended` is true when `relay-wait` was called
/// without a run, nothing is running, and the newest ended run started less than 24 hours ago.
/// Returns exit code 2 on usage / missing / ambiguous selection.
fn select_run(
    cmd_name: &str,
    root: &Path,
    cwd: &Path,
    which: Option<&str>,
    allow_recent_ended: bool,
) -> Result<(Value, bool), i32> {
    let all = match try_runs(root) {
        Ok(all) => all,
        Err(e) => {
            eprintln!("{cmd_name}: cannot read {}: {e}", root.display());
            return Err(2);
        }
    };
    if let Some(id) = which {
        return match pick_run(&all, id) {
            RunPick::One(r) => Ok((r.clone(), false)),
            RunPick::None => {
                eprintln!("{cmd_name}: no run matches `{id}`");
                Err(2)
            }
            RunPick::Many => {
                eprintln!("{cmd_name}: `{id}` matches more than one run");
                Err(2)
            }
        };
    }
    let mut here = Here::new(cwd);
    if !here.in_git() {
        eprintln!("{cmd_name}: not in a git repository; name a run");
        return Err(2);
    }
    let mine: Vec<&Value> = all.iter().filter(|r| here.owns(r)).collect();
    let running: Vec<&Value> = mine.iter().copied().filter(|r| is_running(r)).collect();
    match running.as_slice() {
        [one] => Ok(((*one).clone(), false)),
        [] => {
            if let Some(newest) = mine.first() {
                if allow_recent_ended && is_ended(newest) && is_recent(newest, relay_log::now()) {
                    return Ok(((*newest).clone(), true));
                }
                let id = newest["id"].as_str().unwrap_or("?");
                let result = result_word(newest);
                eprintln!(
                    "{cmd_name}: no relay is running for this repository; the newest is {id} ({result}). Name a run."
                );
            } else {
                eprintln!("{cmd_name}: no relay is running for this repository. Name a run.");
            }
            Err(2)
        }
        many => {
            eprintln!("{cmd_name}: several relays are running for this repository. Name one:");
            for r in many {
                let id = r["id"].as_str().unwrap_or("?");
                let task = one_line(r["task"].as_str().unwrap_or(""), 60);
                eprintln!("  {id}  {task}");
            }
            Err(2)
        }
    }
}

/// Write up to the last `max_bytes` of `path`, starting at a line boundary.
fn write_tail_from_line<W: Write>(w: &mut W, path: &Path, max_bytes: usize) {
    let Ok(mut file) = std::fs::File::open(path) else {
        return;
    };
    let Ok(meta) = file.metadata() else {
        return;
    };
    let len = meta.len();
    if len == 0 {
        return;
    }
    if len <= max_bytes as u64 {
        let mut buf = Vec::with_capacity(len as usize);
        if file.read_to_end(&mut buf).is_err() {
            return;
        }
        let _ = w.write_all(&buf);
        let _ = w.flush();
        return;
    }
    let slice_start = len - max_bytes as u64 - 1;
    if file.seek(SeekFrom::Start(slice_start)).is_err() {
        return;
    }
    let mut buf = Vec::with_capacity(max_bytes + 1);
    if file.read_to_end(&mut buf).is_err() || buf.is_empty() {
        return;
    }
    let start = if buf[0] == b'\n' {
        1
    } else if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
        pos + 1
    } else {
        1
    };
    let _ = w.write_all(&buf[start..]);
    let _ = w.flush();
}

/// `pipishrimp relay-wait [RUN] [--max SECS]`.
/// Exit codes: 0 accepted, 1 not accepted, 2 usage, 3 not checked, 4 still running,
/// 129/130/143 interrupted. Never signals the relay run.
pub fn wait_run<W: Write>(
    w: &mut W,
    root: &Path,
    cwd: &Path,
    which: Option<&str>,
    max_secs: u64,
    stop: &StopFlag,
) -> i32 {
    wait_run_with(
        w,
        root,
        cwd,
        which,
        max_secs,
        POLL_INTERVAL,
        FINAL_PID_GRACE,
        stop,
    )
}

#[allow(clippy::too_many_arguments)]
fn wait_run_with<W: Write>(
    w: &mut W,
    root: &Path,
    cwd: &Path,
    which: Option<&str>,
    max_secs: u64,
    poll: Duration,
    final_grace: Duration,
    stop: &StopFlag,
) -> i32 {
    let (mut run, recent_ended) = match select_run("relay-wait", root, cwd, which, true) {
        Ok(sel) => sel,
        Err(code) => return code,
    };
    let id = run["id"].as_str().unwrap_or("?").to_string();
    if recent_ended {
        let _ = writeln!(
            w,
            "no relay is running here now; this is the newest one, {id}:"
        );
    }
    let run_dir = root.join(&id);
    let max_dur = (max_secs > 0).then(|| Duration::from_secs(max_secs));
    let start = Instant::now();
    let mut final_since: Option<Instant> = None;

    loop {
        if let Some(code) = stop.exit_code() {
            return code;
        }
        if let Some(fresh) = read_run_json(&run_dir) {
            run = fresh;
        }
        let is_final = run["finished"].as_bool() == Some(true) || is_interrupted(&run);
        let proc_alive = pid_alive(&run);
        if proc_alive == Some(false) || (proc_alive.is_none() && is_final) {
            break;
        }
        if is_final {
            let since = *final_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= final_grace {
                break;
            }
        } else {
            final_since = None;
        }
        if max_dur.is_some_and(|d| start.elapsed() >= d) {
            let _ = relay_status::show(w, root, cwd, Some(&id), false, false);
            let _ = writeln!(w, "Still running. Run again: pipishrimp relay-wait {id}");
            return 4;
        }
        // Sleep in small slices so Ctrl-C/SIGTERM interrupts promptly without polling ps faster.
        let mut waited = Duration::ZERO;
        while waited < poll {
            if let Some(code) = stop.exit_code() {
                return code;
            }
            let step = (poll - waited).min(STOP_SLICE);
            std::thread::sleep(step);
            waited += step;
        }
    }

    if let Some(fresh) = read_run_json(&run_dir) {
        run = fresh;
    }
    let output_log = run_dir.join("output.log");
    if run["finished"].as_bool() == Some(true) {
        if output_log.is_file() {
            write_tail_from_line(w, &output_log, OUTPUT_TAIL_BYTES);
        } else {
            let _ = relay_log::show(w, root, cwd, Some(&id), false, false);
        }
        return if run["accepted"].as_bool() == Some(true) {
            0
        } else if run["not_checked"].as_bool() == Some(true) {
            3
        } else {
            1
        };
    }
    if is_interrupted(&run) {
        if output_log.is_file() {
            write_tail_from_line(w, &output_log, OUTPUT_TAIL_BYTES);
        } else {
            let _ = relay_log::show(w, root, cwd, Some(&id), false, false);
        }
        return run["exit_code"]
            .as_i64()
            .map(|c| c as i32)
            .filter(|c| matches!(c, 129 | 130 | 143))
            .unwrap_or(143);
    }

    let _ = writeln!(w, "The relay process ended without a result.");
    if let Some(line) = continue_command(&run) {
        let _ = writeln!(w, "{line}");
    }
    if still_running(&run_dir).is_some() {
        let _ = relay_status::show(w, root, cwd, Some(&id), false, false);
    }
    1
}

#[cfg(any(unix, test))]
fn branch_has_commits(dir: &Path, base: &str, branch: &str) -> Option<bool> {
    if base.is_empty() || branch.is_empty() || base == "?" || branch == "?" {
        return None;
    }
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(["rev-list", "--count", &format!("{base}..{branch}")])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    for var in GIT_REPO_VARS {
        cmd.env_remove(var);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let count: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    Some(count > 0)
}

#[cfg(any(unix, test))]
fn worktree_has_changes(worktree: &Path) -> Option<bool> {
    if !worktree.is_dir() {
        return None;
    }
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C")
        .arg(worktree)
        .args([
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    for var in GIT_REPO_VARS {
        cmd.env_remove(var);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

#[cfg(any(unix, test))]
fn stop_summary(id: &str, run: &Value) -> String {
    let branch = run["branch"].as_str().unwrap_or("?");
    let worktree = run["worktree"].as_str().unwrap_or("?");
    let base = run["base"].as_str().unwrap_or("");
    let git_dir = ["worktree", "repo"]
        .into_iter()
        .filter_map(|k| run[k].as_str())
        .map(Path::new)
        .find(|p| p.is_dir());
    let has_commits = git_dir.and_then(|dir| branch_has_commits(dir, base, branch));
    let has_changes = worktree_has_changes(Path::new(worktree));
    match (has_commits, has_changes) {
        (Some(true), Some(true)) => format!(
            "Stopped {id}. Earlier work is on {branch}; the latest changes are only in the worktree {worktree}, not committed yet; Continue takes them along."
        ),
        (Some(false), Some(true)) => format!(
            "Stopped {id}. Its work is in the worktree {worktree}, not committed yet; Continue takes it along."
        ),
        (Some(false), Some(false)) => format!("Stopped {id}. It had changed nothing yet."),
        _ => format!("Stopped {id}. Its work is kept on {branch} ({worktree})."),
    }
}

/// `pipishrimp relay-stop [RUN]`.
pub fn stop_run<W: Write>(w: &mut W, root: &Path, cwd: &Path, which: Option<&str>) -> i32 {
    stop_run_with(w, root, cwd, which, STOP_WAIT)
}

fn stop_run_with<W: Write>(
    w: &mut W,
    root: &Path,
    cwd: &Path,
    which: Option<&str>,
    stop_wait: Duration,
) -> i32 {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let (mut run, _) = match select_run("relay-stop", root, cwd, which, false) {
        Ok(sel) => sel,
        Err(code) => return code,
    };
    let id = run["id"].as_str().unwrap_or("?").to_string();
    let run_dir = root.join(&id);
    let ended = run["finished"].as_bool() == Some(true)
        || is_interrupted(&run)
        || alive(&run) == Some(false);
    if ended {
        if run["finished"].as_bool() != Some(true) && still_running(&run_dir).is_some() {
            // Orphaned agent or check: print relay-status and signal nothing.
            let _ = relay_status::show(w, root, cwd, Some(&id), false, false);
            return 1;
        }
        let _ = writeln!(
            w,
            "{id} has already ended ({}); nothing to stop.",
            result_word(&run)
        );
        return 0;
    }
    if alive(&run) != Some(true) {
        let _ = relay_status::show(w, root, cwd, Some(&id), false, false);
        return 1;
    }
    #[cfg(unix)]
    {
        let Some(pid) = run["pid"]
            .as_u64()
            .and_then(|p| libc::pid_t::try_from(p).ok())
            .filter(|p| *p > 0)
        else {
            let _ = relay_status::show(w, root, cwd, Some(&id), false, false);
            return 1;
        };
        // SAFETY: `alive(&run) == Some(true)` confirmed this process matches `run`.
        let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                if let Some(fresh) = read_run_json(&run_dir) {
                    run = fresh;
                }
                let _ = writeln!(
                    w,
                    "{id} has already ended ({}); nothing to stop.",
                    result_word(&run)
                );
                return 0;
            }
            let _ = writeln!(w, "relay-stop: could not stop {id}: {err}");
            return 1;
        }
        let deadline = Instant::now() + stop_wait;
        while Instant::now() < deadline {
            if pid_alive(&run) == Some(false) {
                if let Some(fresh) = read_run_json(&run_dir) {
                    run = fresh;
                }
                let _ = writeln!(w, "{}", stop_summary(&id, &run));
                if let Some(line) = continue_command(&run) {
                    let _ = writeln!(w, "{line}");
                }
                return 0;
            }
            std::thread::sleep(STOP_SLICE);
        }
        let _ = relay_status::show(w, root, cwd, Some(&id), false, false);
        1
    }
    #[cfg(not(unix))]
    {
        let _ = stop_wait;
        let _ = relay_status::show(w, root, cwd, Some(&id), false, false);
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_tail_from_line_starts_on_line_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("output.log");
        let content = "line1-aaaa\nline2-bbbb\nline3-cccc\nline4-dddd\n";
        std::fs::write(&file, content).unwrap();

        let mut buf = Vec::new();
        write_tail_from_line(&mut buf, &file, 25);
        assert_eq!(String::from_utf8(buf).unwrap(), "line3-cccc\nline4-dddd\n");

        // Exact boundary where byte before tail is '\n'.
        let mut buf = Vec::new();
        write_tail_from_line(&mut buf, &file, 22);
        assert_eq!(String::from_utf8(buf).unwrap(), "line3-cccc\nline4-dddd\n");

        // Smaller than limit prints whole file.
        let mut buf = Vec::new();
        write_tail_from_line(&mut buf, &file, 1024);
        assert_eq!(String::from_utf8(buf).unwrap(), content);
    }

    #[cfg(unix)]
    #[test]
    fn wait_does_not_return_while_pid_is_alive_and_verdict_not_yet_written() {
        use serde_json::json;
        let logs = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let run_dir = logs.path().join("relay-1-0-0");
        std::fs::create_dir_all(&run_dir).unwrap();
        let output_log = run_dir.join("output.log");
        std::fs::write(&output_log, "starting...\n").unwrap();

        // Child process stays alive after run.json is already marked finished,
        // writes the verdict to output.log only when released by a signal file, then exits.
        let release = logs.path().join("release");
        let script = format!(
            "while [ ! -f '{}' ]; do sleep 0.05; done; echo 'VERDICT: Accepted.' >> '{}'",
            release.display(),
            output_log.display()
        );
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .spawn()
            .unwrap();
        let child_pid = child.id();

        std::fs::write(
            run_dir.join("run.json"),
            json!({
                "id": "relay-1-0-0",
                "started": relay_log::now(),
                "pid": child_pid,
                "finished": true,
                "accepted": true,
                "task": "race test",
                "branch": "relay/1-0-0",
                "worktree": "/no/such/wt",
                "stages": [],
            })
            .to_string(),
        )
        .unwrap();

        let stop = std::sync::Arc::new(StopFlag::new());
        let logs_path = logs.path().to_path_buf();
        let repo_path = repo.path().to_path_buf();
        let stop_clone = stop.clone();
        let waiter = std::thread::spawn(move || {
            let mut out = Vec::new();
            let code = wait_run_with(
                &mut out,
                &logs_path,
                &repo_path,
                Some("relay-1-0-0"),
                10,
                Duration::from_millis(50),
                Duration::from_secs(10),
                &stop_clone,
            );
            (code, String::from_utf8_lossy(&out).into_owned())
        });

        // Waiter must still be waiting while the process is alive without the verdict.
        std::thread::sleep(Duration::from_millis(250));
        assert!(
            !waiter.is_finished(),
            "relay-wait returned before pid exited"
        );

        // Now release the child so it writes the verdict and exits.
        std::fs::write(&release, "go").unwrap();
        let status = child.wait().unwrap();
        assert!(status.success());

        let (code, text) = waiter.join().unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("VERDICT: Accepted."),
            "verdict missing from output: {text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn wait_reports_missing_verdict_and_continue_line_with_detach() {
        use serde_json::json;
        let logs = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let run_dir = logs.path().join("relay-2-0-0");
        std::fs::create_dir_all(&run_dir).unwrap();
        // A pid that has already exited (spawn and wait a short command).
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        let _ = child.wait();
        std::fs::write(
            run_dir.join("run.json"),
            json!({
                "id": "relay-2-0-0",
                "started": relay_log::now(),
                "pid": dead_pid,
                "finished": false,
                "detached": true,
                "task": "died early",
                "branch": "relay/2-0-0",
                "worktree": "/no/such/wt",
                "stages": [],
            })
            .to_string(),
        )
        .unwrap();

        let stop = StopFlag::new();
        let mut out = Vec::new();
        let code = wait_run_with(
            &mut out,
            logs.path(),
            repo.path(),
            Some("relay-2-0-0"),
            5,
            Duration::from_millis(50),
            Duration::from_secs(1),
            &stop,
        );
        let text = String::from_utf8_lossy(&out);
        assert_eq!(code, 1, "{text}");
        assert!(
            text.contains("The relay process ended without a result."),
            "{text}"
        );
        assert!(
            text.contains("Continue:  pipishrimp relay --resume relay-2-0-0 --detach"),
            "{text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stop_reports_already_ended_and_stops_a_live_process() {
        use serde_json::json;
        let logs = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();

        // Already ended run.
        let done_dir = logs.path().join("relay-1-0-0");
        std::fs::create_dir_all(&done_dir).unwrap();
        std::fs::write(
            done_dir.join("run.json"),
            json!({
                "id": "relay-1-0-0",
                "started": relay_log::now(),
                "finished": true,
                "accepted": true,
                "task": "done",
                "branch": "relay/1-0-0",
                "worktree": "/tmp/wt1",
                "stages": [],
            })
            .to_string(),
        )
        .unwrap();
        let mut out = Vec::new();
        let code = stop_run_with(
            &mut out,
            logs.path(),
            repo.path(),
            Some("relay-1-0-0"),
            Duration::from_secs(2),
        );
        let text = String::from_utf8_lossy(&out);
        assert_eq!(code, 0, "{text}");
        assert_eq!(
            text.trim(),
            "relay-1-0-0 has already ended (accepted); nothing to stop."
        );

        // Live process is signalled with SIGTERM and reported stopped.
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exec sleep 60"])
            .spawn()
            .unwrap();
        let pid = child.id();
        let live_dir = logs.path().join("relay-2-0-0");
        std::fs::create_dir_all(&live_dir).unwrap();
        std::fs::write(
            live_dir.join("run.json"),
            json!({
                "id": "relay-2-0-0",
                "started": relay_log::now(),
                "pid": pid,
                "finished": false,
                "detached": true,
                "task": "sleeping",
                "branch": "relay/2-0-0",
                "worktree": "/tmp/wt2",
                "stages": [],
            })
            .to_string(),
        )
        .unwrap();
        // Reap the child on a thread so `kill(pid, 0)` sees it gone instead of zombie.
        let reaper = std::thread::spawn(move || child.wait());
        let mut out = Vec::new();
        let code = stop_run_with(
            &mut out,
            logs.path(),
            repo.path(),
            Some("relay-2-0-0"),
            Duration::from_secs(5),
        );
        let _ = reaper.join();
        let text = String::from_utf8_lossy(&out);
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("Stopped relay-2-0-0. Its work is kept on relay/2-0-0 (/tmp/wt2)."),
            "{text}"
        );
        assert!(
            text.contains("Continue:  pipishrimp relay --resume relay-2-0-0 --detach"),
            "{text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn wait_without_run_shows_recent_ended_only_and_stop_never_does() {
        use serde_json::json;
        let logs = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("git")
            .current_dir(repo.path())
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(status.success());

        let stop = StopFlag::new();
        let now = relay_log::now();
        let write_run = |id: &str, mut val: Value, output: &str| {
            let dir = logs.path().join(id);
            std::fs::create_dir_all(&dir).unwrap();
            val["id"] = json!(id);
            val["repo"] = json!(repo.path().display().to_string());
            std::fs::write(dir.join("run.json"), val.to_string()).unwrap();
            std::fs::write(dir.join("output.log"), output).unwrap();
        };

        // Recent finished run: relay-wait without a run prints header + exact relay-wait <id> output.
        write_run(
            "relay-1-0-0",
            json!({
                "started": now.saturating_sub(60),
                "finished": true,
                "accepted": true,
                "task": "recent",
                "branch": "relay/1-0-0",
                "worktree": "/no/such/wt",
                "stages": [],
            }),
            "VERDICT: Accepted.\n",
        );
        let mut explicit_out = Vec::new();
        let explicit_code = wait_run_with(
            &mut explicit_out,
            logs.path(),
            repo.path(),
            Some("relay-1-0-0"),
            5,
            Duration::from_millis(50),
            Duration::from_secs(1),
            &stop,
        );
        let mut auto_out = Vec::new();
        let auto_code = wait_run_with(
            &mut auto_out,
            logs.path(),
            repo.path(),
            None,
            5,
            Duration::from_millis(50),
            Duration::from_secs(1),
            &stop,
        );
        assert_eq!(auto_code, explicit_code);
        assert_eq!(
            String::from_utf8(auto_out).unwrap(),
            format!(
                "no relay is running here now; this is the newest one, relay-1-0-0:\n{}",
                String::from_utf8(explicit_out).unwrap()
            )
        );

        // relay-stop without a run still refuses (exit 2).
        let mut stop_out = Vec::new();
        assert_eq!(
            stop_run_with(
                &mut stop_out,
                logs.path(),
                repo.path(),
                None,
                Duration::from_secs(1)
            ),
            2
        );
        assert!(stop_out.is_empty());

        // Finished run older than 24 hours: exit 2 as before.
        write_run(
            "relay-1-0-0",
            json!({
                "started": now.saturating_sub(RECENT_RUN_SECS + 60),
                "finished": true,
                "accepted": true,
                "task": "old",
                "branch": "relay/1-0-0",
                "worktree": "/no/such/wt",
                "stages": [],
            }),
            "VERDICT: Accepted.\n",
        );
        let mut old_out = Vec::new();
        assert_eq!(
            wait_run_with(
                &mut old_out,
                logs.path(),
                repo.path(),
                None,
                5,
                Duration::from_millis(50),
                Duration::from_secs(1),
                &stop,
            ),
            2
        );
        assert!(old_out.is_empty());

        // Recent run whose state is unknown (no pid, not finished, not interrupted): exit 2.
        write_run(
            "relay-2-0-0",
            json!({
                "started": now.saturating_sub(30),
                "finished": false,
                "task": "unknown",
                "branch": "relay/2-0-0",
                "worktree": "/no/such/wt",
                "stages": [],
            }),
            "",
        );
        let mut unk_out = Vec::new();
        assert_eq!(
            wait_run_with(
                &mut unk_out,
                logs.path(),
                repo.path(),
                None,
                5,
                Duration::from_millis(50),
                Duration::from_secs(1),
                &stop,
            ),
            2
        );
        assert!(unk_out.is_empty());
    }

    #[test]
    fn stop_summary_distinguishes_commits_uncommitted_and_clean() {
        use serde_json::json;
        let repo = tempfile::tempdir().unwrap();
        let wt_parent = tempfile::tempdir().unwrap();
        let wt = wt_parent.path().join("wt");
        let git = |dir: &Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .current_dir(dir)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.com",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "{args:?}");
        };
        git(repo.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(repo.path().join("a.txt"), "base\n").unwrap();
        git(repo.path(), &["add", "a.txt"]);
        git(repo.path(), &["commit", "-q", "-m", "base"]);
        let base_out = std::process::Command::new("git")
            .current_dir(repo.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let base = String::from_utf8(base_out.stdout)
            .unwrap()
            .trim()
            .to_string();
        git(
            repo.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "relay/1-0-0",
                wt.to_str().unwrap(),
                "main",
            ],
        );
        let run = json!({
            "repo": repo.path().display().to_string(),
            "base": base,
            "branch": "relay/1-0-0",
            "worktree": wt.display().to_string(),
        });
        assert_eq!(
            stop_summary("relay-1-0-0", &run),
            "Stopped relay-1-0-0. It had changed nothing yet."
        );

        std::fs::write(wt.join("wip.txt"), "dirty\n").unwrap();
        assert_eq!(
            stop_summary("relay-1-0-0", &run),
            format!(
                "Stopped relay-1-0-0. Its work is in the worktree {}, not committed yet; Continue takes it along.",
                wt.display()
            )
        );

        git(&wt, &["add", "wip.txt"]);
        git(&wt, &["commit", "-q", "-m", "saved"]);
        assert_eq!(
            stop_summary("relay-1-0-0", &run),
            format!(
                "Stopped relay-1-0-0. Its work is kept on relay/1-0-0 ({}).",
                wt.display()
            )
        );

        std::fs::write(wt.join("latest.txt"), "dirty again\n").unwrap();
        assert_eq!(
            stop_summary("relay-1-0-0", &run),
            format!(
                "Stopped relay-1-0-0. Earlier work is on relay/1-0-0; the latest changes are only in the worktree {}, not committed yet; Continue takes them along.",
                wt.display()
            )
        );
    }
}
