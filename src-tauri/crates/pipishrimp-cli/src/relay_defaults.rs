//! Default chain picking and input guards for bare `pipishrimp relay` calls.

use crate::{relay, relay_log};
use pipishrimp_core::external::{scan, Found};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

pub const FALLBACK_ORDER: &[&str] = &["agy", "cursor-agent", "grok", "claude"];
pub const SOURCE_HERE: &str = "your last run here";
pub const SOURCE_OTHER: &str = "your last run in another repository";
pub const SOURCE_INSTALLED: &str = "installed";
pub const NO_TASK_MSG: &str =
    "no task given. Type: pipishrimp relay \"<task>\"   or: pipishrimp relay - < task.md";
pub const NESTED_MSG: &str =
    "you are already working inside a relay run. Do the task yourself in this directory.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickedAgent {
    pub spec: String,
    pub source: &'static str,
}

fn chain_binary(spec: &str) -> &str {
    spec.split_once(':').map_or(spec, |(name, _)| name).trim()
}

fn qualifies(run: &Value) -> bool {
    let typed = run["chain_from"].as_str().is_none_or(|s| s == "typed");
    let finished = run["finished"].as_bool() == Some(true);
    let settled =
        run["accepted"].as_bool() == Some(true) || run["not_checked"].as_bool() == Some(true);
    let has_chain = run["chain"].as_array().is_some_and(|a| !a.is_empty());
    typed && finished && settled && has_chain
}

fn run_chain(run: &Value) -> Vec<String> {
    run["chain"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// For each agent binary, whether its newest recorded stage has `out_of_usage: true`
/// and a `resets_at` timestamp in the future.
fn exhausted_agents(all: &[Value], now_secs: i64) -> HashSet<String> {
    newest_stage_says(all, |_, stage| {
        stage["out_of_usage"].as_bool() == Some(true)
            && stage["resets_at"].as_i64().is_some_and(|t| t > now_secs)
    })
}

/// For each agent binary, whether its newest recorded stage has `needs_sign_in: true`
/// and is less than 24 hours old (by the end of its run, else its start).
fn signed_out_agents(all: &[Value], now_secs: i64) -> HashSet<String> {
    newest_stage_says(all, |run, stage| {
        stage["needs_sign_in"].as_bool() == Some(true)
            && run["ended"]
                .as_i64()
                .or_else(|| run["started"].as_i64())
                .is_some_and(|t| now_secs.saturating_sub(t) < 24 * 3600)
    })
}

/// The agents whose newest recorded stage (in `all`, newest run first) meets `says`.
fn newest_stage_says(all: &[Value], says: impl Fn(&Value, &Value) -> bool) -> HashSet<String> {
    let mut newest: HashMap<String, bool> = HashMap::new();
    for run in all {
        for stage in run["stages"].as_array().into_iter().flatten().rev() {
            let Some(agent) = stage["agent"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            newest
                .entry(agent.to_string())
                .or_insert_with(|| says(run, stage));
        }
    }
    newest
        .into_iter()
        .filter_map(|(agent, yes)| yes.then_some(agent))
        .collect()
}

/// Agents out of usage or not signed in, which `pick_chain` puts last.
fn set_aside_agents(all: &[Value], now_secs: i64) -> HashSet<String> {
    let mut out = exhausted_agents(all, now_secs);
    out.extend(signed_out_agents(all, now_secs));
    out
}

/// The next installed agent in `pick_chain`'s order whose binary is not in `tried` and that is
/// neither recorded as out of usage (with a future `resets_at`) nor marked out of usage by
/// `is_exhausted`. Agents recently recorded as not signed in stay last, not left out.
pub fn next_agent(
    path_var: &OsStr,
    log_root: Option<&Path>,
    repo: &Path,
    tried: &[&str],
    is_exhausted: impl Fn(&str) -> bool,
    now_secs: i64,
) -> Option<PickedAgent> {
    let found = scan(path_var);
    let all = log_root.map(relay_log::runs).unwrap_or_default();
    let exhausted = exhausted_agents(&all, now_secs);
    ordered_candidates(&found, &all, repo, now_secs)
        .into_iter()
        .find(|p| {
            let bin = chain_binary(&p.spec);
            !tried.contains(&bin) && !exhausted.contains(bin) && !is_exhausted(&p.spec)
        })
}

/// Ordered candidate agents for `pick_chain` and `next_agent`:
/// 1. newest qualifying run of this repository
/// 2. newest qualifying run in any repository in the same data directory
/// 3. installed agents with an unattended mode in `FALLBACK_ORDER`
///
/// Keeps the first entry per binary, drops entries not on PATH or refused by `resolve_chain`,
/// and moves agents whose newest stage is out of usage with a future `resets_at`, or failed
/// less than 24 hours ago because the agent was not signed in, to the end.
fn ordered_candidates(
    found: &[Found],
    all: &[Value],
    repo: &Path,
    now_secs: i64,
) -> Vec<PickedAgent> {
    let mut here = relay_log::Here::new(repo);

    let mut raw: Vec<PickedAgent> = Vec::new();
    if let Some(run) = all.iter().find(|r| here.owns(r) && qualifies(r)) {
        for spec in run_chain(run) {
            raw.push(PickedAgent {
                spec,
                source: SOURCE_HERE,
            });
        }
    }
    if let Some(run) = all.iter().find(|r| qualifies(r)) {
        for spec in run_chain(run) {
            raw.push(PickedAgent {
                spec,
                source: SOURCE_OTHER,
            });
        }
    }
    for &binary in FALLBACK_ORDER {
        if found
            .iter()
            .any(|f| f.agent.binary == binary && f.agent.unattended.is_some())
        {
            raw.push(PickedAgent {
                spec: binary.to_string(),
                source: SOURCE_INSTALLED,
            });
        }
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut candidates: Vec<PickedAgent> = Vec::new();
    for entry in raw {
        let bin = chain_binary(&entry.spec);
        if bin.is_empty() || seen.contains(bin) {
            continue;
        }
        let one = std::slice::from_ref(&entry.spec);
        if relay::resolve_chain(one, found).is_ok() {
            seen.insert(bin.to_string());
            candidates.push(entry);
        }
    }

    let set_aside = set_aside_agents(all, now_secs);
    candidates.sort_by_key(|p| set_aside.contains(chain_binary(&p.spec)));
    candidates
}

/// Choose up to two agents when `--chain` is omitted, using `ordered_candidates`.
pub fn pick_chain(
    path_var: &OsStr,
    log_root: Option<&Path>,
    repo: &Path,
    now_secs: i64,
) -> Result<Vec<PickedAgent>, String> {
    let found = scan(path_var);
    let all = log_root.map(relay_log::runs).unwrap_or_default();
    let mut candidates = ordered_candidates(&found, &all, repo, now_secs);
    if candidates.is_empty() {
        return Err(format!(
            "none of the agents it can start is on PATH ({}). Install one, sign in to it, and run the same command again.",
            FALLBACK_ORDER.join(", ")
        ));
    }
    candidates.truncate(2);
    Ok(candidates)
}

pub fn format_picked(picked: &[PickedAgent]) -> String {
    let list = picked
        .iter()
        .map(|p| format!("{} ({})", p.spec, p.source))
        .collect::<Vec<_>>()
        .join(", then ");
    format!("agents: {list}   change: --chain a,b")
}

/// True when running inside an agent or reviewer spawned by `pipishrimp relay`.
pub fn in_relay() -> bool {
    std::env::var_os("PIPISHRIMP_IN_RELAY").is_some_and(|v| !v.is_empty())
}

/// Guard a positional task argument on a bare call when it is ASCII only with no whitespace.
pub fn check_bare_task(task: &str, cwd: &Path) -> Result<(), String> {
    check_task_words(task, cwd, true)
}

/// Guard a follow-up text on `--resume <run> "<text>"`: same checks except allowing one word.
pub fn check_followup_task(task: &str, cwd: &Path) -> Result<(), String> {
    check_task_words(task, cwd, false)
}

fn check_task_words(task: &str, cwd: &Path, reject_one_word: bool) -> Result<(), String> {
    if task.is_empty() || !task.is_ascii() || task.chars().any(char::is_whitespace) {
        return Ok(());
    }
    if cwd.join(task).is_file() {
        return Err(format!(
            "\"{task}\" is a file name, not a task. Type: pipishrimp relay - < {task}"
        ));
    }
    match task {
        "status" => Err("did you mean: pipishrimp relay-status".to_string()),
        "wait" => Err("did you mean: pipishrimp relay-wait".to_string()),
        "stop" => Err("did you mean: pipishrimp relay-stop".to_string()),
        "log" => Err("did you mean: pipishrimp relay-log".to_string()),
        "clean" => Err("did you mean: pipishrimp relay-clean".to_string()),
        _ if reject_one_word => Err(format!(
            "\"{task}\" is one word. Say what to change and where."
        )),
        _ => Ok(()),
    }
}

/// Wait at most `timeout` for the first byte on `fd`, then read the rest to EOF.
/// Returns `Ok(None)` when no byte arrives in time or the input is empty/whitespace.
#[cfg(unix)]
pub fn read_fd_with_timeout(
    fd: std::os::unix::io::RawFd,
    timeout: Duration,
) -> std::io::Result<Option<String>> {
    use std::io::Read;
    use std::time::Instant;

    let deadline = Instant::now() + timeout;
    let ready = loop {
        let now = Instant::now();
        if now >= deadline {
            break false;
        }
        let remain_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .clamp(1, i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, remain_ms) };
        if rc > 0 {
            break (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0;
        }
        if rc == 0 {
            break false;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    };
    if !ready {
        return Ok(None);
    }
    // Read from a duplicated fd so callers never double-close `fd`.
    let dup = unsafe { libc::dup(fd) };
    if dup < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut file = unsafe { <std::fs::File as std::os::unix::io::FromRawFd>::from_raw_fd(dup) };
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    if text.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(text))
    }
}

#[cfg(unix)]
pub fn read_stdin_with_timeout(timeout: Duration) -> std::io::Result<Option<String>> {
    read_fd_with_timeout(libc::STDIN_FILENO, timeout)
}

#[cfg(not(unix))]
pub fn read_stdin_with_timeout(_timeout: Duration) -> std::io::Result<Option<String>> {
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
    if text.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(text))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    fn fake_agent(dir: &Path, name: &str) {
        let p = dir.join(name);
        std::fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn init_repo(dir: &Path) {
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .current_dir(dir)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "user.email", "t@t"]);
        std::fs::write(dir.join("a"), "1\n").unwrap();
        run(&["add", "a"]);
        run(&["commit", "-q", "-m", "init"]);
    }

    fn write_run(root: &Path, id: &str, v: Value) {
        let d = root.join(id);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("run.json"), serde_json::to_string(&v).unwrap()).unwrap();
    }

    #[test]
    fn picks_here_then_other_then_installed_and_ignores_picked_runs() {
        let bin = tempfile::tempdir().unwrap();
        for name in ["agy", "cursor-agent", "grok", "claude"] {
            fake_agent(bin.path(), name);
        }
        let repo_a = tempfile::tempdir().unwrap();
        let repo_b = tempfile::tempdir().unwrap();
        init_repo(repo_a.path());
        init_repo(repo_b.path());
        let logs = tempfile::tempdir().unwrap();

        // Older typed accepted run here with a model.
        write_run(
            logs.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 100, "finished": true, "accepted": true,
                "repo": repo_a.path().display().to_string(),
                "chain": ["agy:gemini-helium-high"],
                "stages": [],
            }),
        );
        // Newer picked run here must NOT feed (a) or (b).
        write_run(
            logs.path(),
            "relay-2-0-0",
            json!({
                "id": "relay-2-0-0", "started": 200, "finished": true, "not_checked": true,
                "chain_from": "picked",
                "repo": repo_a.path().display().to_string(),
                "chain": ["claude:bad-pick"],
                "stages": [],
            }),
        );
        // Newer typed not_checked run in another repo.
        write_run(
            logs.path(),
            "relay-3-0-0",
            json!({
                "id": "relay-3-0-0", "started": 300, "finished": true, "accepted": false,
                "not_checked": true, "chain_from": "typed",
                "repo": repo_b.path().display().to_string(),
                "chain": ["grok:grok-4.7"],
                "stages": [],
            }),
        );

        let picked = pick_chain(
            bin.path().as_os_str(),
            Some(logs.path()),
            repo_a.path(),
            1000,
        )
        .unwrap();
        assert_eq!(
            picked,
            vec![
                PickedAgent {
                    spec: "agy:gemini-helium-high".into(),
                    source: SOURCE_HERE,
                },
                PickedAgent {
                    spec: "grok:grok-4.7".into(),
                    source: SOURCE_OTHER,
                },
            ]
        );
        assert_eq!(
            format_picked(&picked),
            "agents: agy:gemini-helium-high (your last run here), then grok:grok-4.7 (your last run in another repository)   change: --chain a,b"
        );
    }

    #[test]
    fn exhausted_agent_with_future_reset_moves_to_end_before_cut() {
        let bin = tempfile::tempdir().unwrap();
        for name in ["agy", "cursor-agent", "grok"] {
            fake_agent(bin.path(), name);
        }
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        let logs = tempfile::tempdir().unwrap();
        write_run(
            logs.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 100, "finished": true, "accepted": false,
                "repo": repo.path().display().to_string(),
                "chain": ["agy"],
                "stages": [{ "agent": "agy", "out_of_usage": true, "resets_at": 2000 }],
            }),
        );
        let picked =
            pick_chain(bin.path().as_os_str(), Some(logs.path()), repo.path(), 1000).unwrap();
        assert_eq!(
            picked,
            vec![
                PickedAgent {
                    spec: "cursor-agent".into(),
                    source: SOURCE_INSTALLED,
                },
                PickedAgent {
                    spec: "grok".into(),
                    source: SOURCE_INSTALLED,
                },
            ]
        );
        // After reset time passes, agy is back at the front.
        let picked =
            pick_chain(bin.path().as_os_str(), Some(logs.path()), repo.path(), 2500).unwrap();
        assert_eq!(picked[0].spec, "agy");
    }

    #[test]
    fn agents_not_signed_in_move_to_end_for_a_day_and_next_agent_follows_pick_order() {
        let bin = tempfile::tempdir().unwrap();
        for name in ["agy", "cursor-agent", "grok", "claude"] {
            fake_agent(bin.path(), name);
        }
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        let logs = tempfile::tempdir().unwrap();
        write_run(
            logs.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 1000, "ended": 1100, "finished": true,
                "accepted": false, "chain_from": "picked",
                "repo": repo.path().display().to_string(),
                "chain": ["agy", "cursor-agent", "grok"],
                "stages": [
                    { "agent": "agy", "needs_sign_in": true },
                    { "agent": "cursor-agent", "needs_sign_in": true },
                    { "agent": "grok", "out_of_usage": true, "resets_at": 5000 },
                ],
            }),
        );
        let picked =
            pick_chain(bin.path().as_os_str(), Some(logs.path()), repo.path(), 2000).unwrap();
        assert_eq!(
            picked.iter().map(|p| p.spec.as_str()).collect::<Vec<_>>(),
            vec!["claude", "agy"]
        );
        // Recorded out-of-usage (grok) is left out; signed-out cursor-agent still comes last.
        assert_eq!(
            next_agent(
                bin.path().as_os_str(),
                Some(logs.path()),
                repo.path(),
                &["claude", "agy"],
                |_| false,
                2000,
            )
            .map(|p| p.spec),
            Some("cursor-agent".to_string())
        );
        // Once every non-exhausted agent is tried (or marked exhausted now), none is left.
        assert_eq!(
            next_agent(
                bin.path().as_os_str(),
                Some(logs.path()),
                repo.path(),
                &["claude", "agy", "cursor-agent"],
                |_| false,
                2000,
            ),
            None
        );
        assert_eq!(
            next_agent(
                bin.path().as_os_str(),
                Some(logs.path()),
                repo.path(),
                &["claude", "agy"],
                |s| s == "cursor-agent",
                2000,
            ),
            None
        );
        // A day later signed-out agents are back in the usual order.
        let picked = pick_chain(
            bin.path().as_os_str(),
            Some(logs.path()),
            repo.path(),
            1100 + 24 * 3600,
        )
        .unwrap();
        assert_eq!(
            picked.iter().map(|p| p.spec.as_str()).collect::<Vec<_>>(),
            vec!["agy", "cursor-agent"]
        );
    }

    #[test]
    fn next_agent_prefers_typed_runs_before_fallback_order() {
        let bin = tempfile::tempdir().unwrap();
        for name in ["agy", "cursor-agent", "grok", "claude"] {
            fake_agent(bin.path(), name);
        }
        let repo_a = tempfile::tempdir().unwrap();
        let repo_b = tempfile::tempdir().unwrap();
        init_repo(repo_a.path());
        init_repo(repo_b.path());
        let logs = tempfile::tempdir().unwrap();
        write_run(
            logs.path(),
            "relay-3-0-0",
            json!({
                "id": "relay-3-0-0", "started": 300, "finished": true, "accepted": true,
                "repo": repo_b.path().display().to_string(),
                "chain": ["grok:grok-4.7"],
                "stages": [],
            }),
        );
        write_run(
            logs.path(),
            "relay-2-0-0",
            json!({
                "id": "relay-2-0-0", "started": 200, "finished": true, "accepted": true,
                "repo": repo_a.path().display().to_string(),
                "chain": ["claude:sonnet"],
                "stages": [],
            }),
        );
        assert_eq!(
            next_agent(
                bin.path().as_os_str(),
                Some(logs.path()),
                repo_a.path(),
                &["agy", "cursor-agent"],
                |_| false,
                1000,
            ),
            Some(PickedAgent {
                spec: "claude:sonnet".into(),
                source: SOURCE_HERE,
            })
        );
        assert_eq!(
            next_agent(
                bin.path().as_os_str(),
                Some(logs.path()),
                repo_a.path(),
                &["agy", "cursor-agent", "claude"],
                |_| false,
                1000,
            ),
            Some(PickedAgent {
                spec: "grok:grok-4.7".into(),
                source: SOURCE_OTHER,
            })
        );
    }

    #[test]
    fn nothing_usable_errors_with_exact_guidance() {
        let empty_bin = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let err = pick_chain(empty_bin.path().as_os_str(), None, repo.path(), 1000).unwrap_err();
        assert_eq!(
            err,
            "none of the agents it can start is on PATH (agy, cursor-agent, grok, claude). Install one, sign in to it, and run the same command again."
        );
    }

    #[test]
    fn bare_task_guards_ascii_words_files_and_subcommands_but_allows_cjk() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("task.md"), "do it").unwrap();
        assert_eq!(
            check_bare_task("task.md", dir.path()).unwrap_err(),
            "\"task.md\" is a file name, not a task. Type: pipishrimp relay - < task.md"
        );
        assert_eq!(
            check_bare_task("status", dir.path()).unwrap_err(),
            "did you mean: pipishrimp relay-status"
        );
        assert_eq!(
            check_bare_task("wait", dir.path()).unwrap_err(),
            "did you mean: pipishrimp relay-wait"
        );
        assert_eq!(
            check_bare_task("stop", dir.path()).unwrap_err(),
            "did you mean: pipishrimp relay-stop"
        );
        assert_eq!(
            check_bare_task("log", dir.path()).unwrap_err(),
            "did you mean: pipishrimp relay-log"
        );
        assert_eq!(
            check_bare_task("clean", dir.path()).unwrap_err(),
            "did you mean: pipishrimp relay-clean"
        );
        assert_eq!(
            check_bare_task("fix", dir.path()).unwrap_err(),
            "\"fix\" is one word. Say what to change and where."
        );
        assert!(check_bare_task("修复测试", dir.path()).is_ok());
        assert!(check_bare_task("fix the bug", dir.path()).is_ok());
        assert!(check_followup_task("fix", dir.path()).is_ok());
        assert_eq!(
            check_followup_task("task.md", dir.path()).unwrap_err(),
            "\"task.md\" is a file name, not a task. Type: pipishrimp relay - < task.md"
        );
        assert_eq!(
            check_followup_task("status", dir.path()).unwrap_err(),
            "did you mean: pipishrimp relay-status"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_fd_with_timeout_handles_data_and_silent_pipe() {
        use std::io::Write;
        use std::os::unix::io::{FromRawFd, IntoRawFd};

        // Silent pipe returns None when timeout expires.
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let read_fd = fds[0];
        let write_file = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        let res = read_fd_with_timeout(read_fd, Duration::from_millis(40)).unwrap();
        assert_eq!(res, None);
        drop(write_file);
        unsafe { libc::close(read_fd) };

        // Pipe with content returns the content.
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let read_fd = fds[0];
        let mut write_file = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        write_file.write_all(b"add a version flag\n").unwrap();
        drop(write_file);
        let res = read_fd_with_timeout(read_fd, Duration::from_secs(1)).unwrap();
        assert_eq!(res.as_deref(), Some("add a version flag\n"));
        unsafe { libc::close(read_fd) };

        // Closed empty pipe returns None immediately.
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let read_fd = fds[0];
        let write_fd = unsafe { std::fs::File::from_raw_fd(fds[1]) }.into_raw_fd();
        unsafe { libc::close(write_fd) };
        let res = read_fd_with_timeout(read_fd, Duration::from_secs(1)).unwrap();
        assert_eq!(res, None);
        unsafe { libc::close(read_fd) };
    }
}
