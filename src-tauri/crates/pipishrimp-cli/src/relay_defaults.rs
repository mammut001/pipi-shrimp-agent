//! Default chain picking and input guards for bare `pipishrimp relay` calls.

use crate::{relay, relay_log};
use pipishrimp_core::external::{clean_command, scan, Found};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, UNIX_EPOCH};

pub const FALLBACK_ORDER: &[&str] = &["agy", "cursor-agent", "grok", "codex", "claude"];
pub const SOURCE_HERE: &str = "your last run here";
pub const SOURCE_OTHER: &str = "your last run in another repository";
pub const SOURCE_INSTALLED: &str = "installed";
pub const NO_TASK_MSG: &str =
    "no task given. Type: pipishrimp relay \"<task>\"   or: pipishrimp relay - < task.md";
pub const NESTED_MSG: &str =
    "you are already working inside a relay run. Do the task yourself in this directory.";
pub const CODEX_NOT_SIGNED_IN_NOTE: &str =
    "note: codex is installed but not signed in, so it comes last (sign in with: codex login)";
pub const AGY_NOT_SIGNED_IN_NOTE: &str =
    "note: agy is not signed in, so it goes last (sign in by starting agy once)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickedAgent {
    pub spec: String,
    pub source: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CodexUnusable {
    NotSignedIn,
    NoAnswer,
    FailedLastRun,
    BadConfig(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LoginCheck {
    SignedIn,
    NotSignedIn,
    NoAnswer,
    BadConfig(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CodexStatus {
    SignedIn,
    Unusable(CodexUnusable),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgyStatus {
    SignedIn,
    NotSignedIn,
    NoAnswer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexRecent {
    None,
    Normal,
    SignInFailed { ended_at: Option<i64> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickedChain {
    pub agents: Vec<PickedAgent>,
    pub agy_note: Option<String>,
    pub codex_note: Option<String>,
}

impl PickedChain {
    pub fn agy_note(&self) -> Option<&str> {
        self.agy_note.as_deref()
    }

    pub fn codex_note(&self) -> Option<&str> {
        self.codex_note.as_deref()
    }
}

fn format_agy_note(in_chain: bool, only_agent: bool) -> String {
    let place = if only_agent {
        ""
    } else if in_chain {
        ", so it goes last"
    } else {
        ", so it is left out"
    };
    format!("note: agy is not signed in{place} (sign in by starting agy once)")
}

fn format_codex_note(
    unusable: &CodexUnusable,
    in_chain: bool,
    only_agent: bool,
    has_api_key: bool,
) -> String {
    let reason = match unusable {
        CodexUnusable::NotSignedIn => "is installed but not signed in",
        CodexUnusable::NoAnswer => "did not answer \"codex login status\"",
        CodexUnusable::FailedLastRun => "could not sign in at its last run",
        CodexUnusable::BadConfig(_) => "cannot load its settings",
    };
    let place = if only_agent {
        ""
    } else if in_chain {
        ", so it comes last"
    } else {
        ", so it is left out"
    };
    let remedy = match unusable {
        CodexUnusable::NoAnswer => String::new(),
        CodexUnusable::BadConfig(detail) => format!(" ({detail})"),
        CodexUnusable::NotSignedIn | CodexUnusable::FailedLastRun => {
            if has_api_key {
                " (correct or unset CODEX_API_KEY)".to_string()
            } else {
                " (sign in with: codex login)".to_string()
            }
        }
    };
    format!("note: codex {reason}{place}{remedy}")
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

fn run_time(run: &Value) -> Option<i64> {
    run["ended"].as_i64().or_else(|| run["started"].as_i64())
}

fn within_last_day(run: &Value, now_secs: i64) -> bool {
    run_time(run).is_some_and(|t| now_secs.saturating_sub(t) < 24 * 3600)
}

/// For each agent binary, whether its newest recorded stage has `needs_sign_in: true`
/// and is less than 24 hours old (by the end of its run, else its start).
fn signed_out_agents(all: &[Value], now_secs: i64) -> HashSet<String> {
    newest_stage_says(all, |run, stage| {
        stage["needs_sign_in"].as_bool() == Some(true) && within_last_day(run, now_secs)
    })
}

fn stage_ended_normally(stage: &Value) -> bool {
    stage["exit"].as_i64() == Some(0)
        && stage["timed_out"].as_bool() != Some(true)
        && stage["stalled"].as_bool() != Some(true)
        && stage["ended_early"].as_bool() != Some(true)
        && stage["result_error"].as_bool() != Some(true)
        && stage["interrupted"].as_bool() != Some(true)
        && stage["needs_sign_in"].as_bool() != Some(true)
}

/// Inspect the newest relevant `codex` stage in runs of the last 24 hours.
/// When `has_api_key` is true, only sign-in failures marked `"codex_api_key": true` count;
/// otherwise only unmarked sign-in failures count.
fn codex_recent_stage(all: &[Value], now_secs: i64, has_api_key: bool) -> CodexRecent {
    for run in all {
        if !within_last_day(run, now_secs) {
            continue;
        }
        for stage in run["stages"].as_array().into_iter().flatten().rev() {
            if stage["agent"].as_str() != Some("codex") {
                continue;
            }
            if stage["needs_sign_in"].as_bool() == Some(true) {
                let with_api_key = stage["codex_api_key"].as_bool() == Some(true);
                if with_api_key == has_api_key {
                    return CodexRecent::SignInFailed {
                        ended_at: stage["ended_at"].as_i64().or_else(|| run_time(run)),
                    };
                }
                continue;
            }
            if stage_ended_normally(stage) {
                return CodexRecent::Normal;
            }
        }
    }
    CodexRecent::None
}

pub(crate) fn codex_api_key_set() -> bool {
    std::env::var_os("CODEX_API_KEY").is_some_and(|v| !v.is_empty())
}

fn codex_home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| crate::tui::cwd::home_dir().map(|h| h.join(".codex")))
}

/// True when `auth.json` in `codex_home` does not exist (credentials stored outside a file,
/// such as the keyring), or exists and its modification time (in whole Unix seconds) is
/// strictly after `ended_secs`. Never opens the file.
fn auth_modified_after_or_absent(codex_home: Option<&Path>, ended_secs: Option<i64>) -> bool {
    let Some(dir) = codex_home else {
        return false;
    };
    let meta = match std::fs::metadata(dir.join("auth.json")) {
        Ok(m) => m,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    let Some(ended) = ended_secs else {
        return false;
    };
    let Ok(mtime) = meta.modified() else {
        return false;
    };
    match mtime.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).ok().is_some_and(|t| t > ended),
        Err(_) => false,
    }
}

/// True when `config.toml` in `codex_home` sets a top-level `model_provider` to something other
/// than `"openai"`. Stops at the first `[table]` header.
fn codex_has_custom_provider(codex_home: Option<&Path>) -> bool {
    let Some(dir) = codex_home else {
        return false;
    };
    let Ok(text) = std::fs::read_to_string(dir.join("config.toml")) else {
        return false;
    };
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            return false;
        }
        let Some(rest) = line.strip_prefix("model_provider") else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let value = if let Some(after_q) = rest.strip_prefix('"') {
            after_q.split_once('"').map(|(v, _)| v)
        } else if let Some(after_q) = rest.strip_prefix('\'') {
            after_q.split_once('\'').map(|(v, _)| v)
        } else {
            None
        };
        if let Some(v) = value {
            return !v.trim().is_empty() && v != "openai";
        }
    }
    false
}

fn codex_status(
    has_api_key: bool,
    codex_home: Option<&Path>,
    all: &[Value],
    now_secs: i64,
    path: &Path,
    login_check: impl FnOnce(&Path) -> LoginCheck,
) -> CodexStatus {
    let recent = codex_recent_stage(all, now_secs, has_api_key);
    if has_api_key {
        return match recent {
            CodexRecent::SignInFailed { .. } => CodexStatus::Unusable(CodexUnusable::FailedLastRun),
            CodexRecent::None | CodexRecent::Normal => CodexStatus::SignedIn,
        };
    }
    if recent == CodexRecent::Normal {
        return CodexStatus::SignedIn;
    }
    if codex_has_custom_provider(codex_home) {
        if let LoginCheck::BadConfig(detail) = login_check(path) {
            return CodexStatus::Unusable(CodexUnusable::BadConfig(detail));
        }
        return match recent {
            CodexRecent::SignInFailed { .. } => CodexStatus::Unusable(CodexUnusable::FailedLastRun),
            CodexRecent::None | CodexRecent::Normal => CodexStatus::SignedIn,
        };
    }
    match login_check(path) {
        LoginCheck::BadConfig(detail) => CodexStatus::Unusable(CodexUnusable::BadConfig(detail)),
        LoginCheck::NotSignedIn => CodexStatus::Unusable(CodexUnusable::NotSignedIn),
        LoginCheck::NoAnswer => CodexStatus::Unusable(CodexUnusable::NoAnswer),
        LoginCheck::SignedIn => match recent {
            CodexRecent::SignInFailed { ended_at }
                if !auth_modified_after_or_absent(codex_home, ended_at) =>
            {
                CodexStatus::Unusable(CodexUnusable::FailedLastRun)
            }
            _ => CodexStatus::SignedIn,
        },
    }
}

fn agent_recent_stage_normal(all: &[Value], agent: &str, now_secs: i64) -> bool {
    for run in all {
        if !within_last_day(run, now_secs) {
            continue;
        }
        for stage in run["stages"].as_array().into_iter().flatten().rev() {
            if stage["agent"].as_str() != Some(agent) {
                continue;
            }
            return stage_ended_normally(stage);
        }
    }
    false
}

fn agy_status(
    all: &[Value],
    now_secs: i64,
    path: &Path,
    login_check: impl FnOnce(&Path) -> LoginCheck,
) -> AgyStatus {
    if agent_recent_stage_normal(all, "agy", now_secs) {
        return AgyStatus::SignedIn;
    }
    match login_check(path) {
        LoginCheck::SignedIn => AgyStatus::SignedIn,
        LoginCheck::NotSignedIn => AgyStatus::NotSignedIn,
        LoginCheck::NoAnswer | LoginCheck::BadConfig(_) => AgyStatus::NoAnswer,
    }
}

/// Sort key for candidate ordering: normal agents first (0), other set-aside agents and a
/// signed-out `agy` next (1), and a Codex known not to be signed in last (2).
fn candidate_rank(
    bin: &str,
    exhausted: &HashSet<String>,
    signed_out: &HashSet<String>,
    codex_state: Option<&CodexStatus>,
    agy_state: Option<AgyStatus>,
) -> u8 {
    if bin == "codex" {
        return match codex_state {
            Some(CodexStatus::Unusable(_)) => 2,
            Some(CodexStatus::SignedIn) => u8::from(exhausted.contains(bin)),
            None => u8::from(exhausted.contains(bin) || signed_out.contains(bin)),
        };
    }
    if bin == "agy" {
        return match agy_state {
            Some(AgyStatus::SignedIn) => u8::from(exhausted.contains(bin)),
            Some(AgyStatus::NotSignedIn) => 1,
            Some(AgyStatus::NoAnswer) | None => {
                u8::from(exhausted.contains(bin) || signed_out.contains(bin))
            }
        };
    }
    u8::from(exhausted.contains(bin) || signed_out.contains(bin))
}

fn rank_order(
    base: &[PickedAgent],
    exhausted: &HashSet<String>,
    signed_out: &HashSet<String>,
    codex_state: Option<&CodexStatus>,
    agy_state: Option<AgyStatus>,
) -> Vec<usize> {
    let mut order: Vec<usize> = (0..base.len()).collect();
    order.sort_by_key(|&i| {
        let bin = chain_binary(&base[i].spec);
        (
            candidate_rank(bin, exhausted, signed_out, codex_state, agy_state),
            i,
        )
    });
    order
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

/// The next installed agent in `pick_chain`'s order whose binary is not in `tried` and that is
/// neither recorded as out of usage (with a future `resets_at`) nor marked out of usage by
/// `is_exhausted`. Agents recently recorded as not signed in stay last, not left out; `codex` is
/// left out when it is not usable by the rules of `pick_chain`, and `agy` is left out when it is
/// known not to be signed in by the same rules.
pub fn next_agent(
    path_var: &OsStr,
    log_root: Option<&Path>,
    repo: &Path,
    tried: &[&str],
    is_exhausted: impl Fn(&str) -> bool,
    now_secs: i64,
) -> Option<PickedAgent> {
    let home = codex_home();
    next_agent_inner(
        path_var,
        log_root,
        repo,
        tried,
        is_exhausted,
        now_secs,
        codex_api_key_set(),
        home.as_deref(),
        |path| codex_signed_in_at(path, LOGIN_CHECK_TIMEOUT),
        |path| agy_signed_in_at(path, AGY_LOGIN_CHECK_TIMEOUT),
    )
}

#[allow(clippy::too_many_arguments)]
fn next_agent_inner(
    path_var: &OsStr,
    log_root: Option<&Path>,
    repo: &Path,
    tried: &[&str],
    is_exhausted: impl Fn(&str) -> bool,
    now_secs: i64,
    has_codex_api_key: bool,
    codex_home: Option<&Path>,
    mut codex_usable: impl FnMut(&Path) -> LoginCheck,
    mut agy_usable: impl FnMut(&Path) -> LoginCheck,
) -> Option<PickedAgent> {
    let found = scan(path_var);
    let all = log_root.map(relay_log::runs).unwrap_or_default();
    let exhausted = exhausted_agents(&all, now_secs);
    let signed_out = signed_out_agents(&all, now_secs);
    let mut candidates = candidates_in_order(&found, &all, repo);
    candidates.sort_by_key(|p| {
        candidate_rank(
            chain_binary(&p.spec),
            &exhausted,
            &signed_out,
            Some(&CodexStatus::SignedIn),
            None,
        )
    });
    let mut agy_state: Option<AgyStatus> = None;
    candidates.into_iter().find(|p| {
        let bin = chain_binary(&p.spec);
        if tried.contains(&bin) || exhausted.contains(bin) || is_exhausted(&p.spec) {
            return false;
        }
        if bin == "codex" {
            return found.iter().any(|f| {
                f.agent.binary == "codex"
                    && f.agent.unattended.is_some()
                    && codex_status(
                        has_codex_api_key,
                        codex_home,
                        &all,
                        now_secs,
                        &f.path,
                        &mut codex_usable,
                    ) == CodexStatus::SignedIn
            });
        }
        if bin == "agy" {
            return found.iter().any(|f| {
                f.agent.binary == "agy"
                    && f.agent.unattended.is_some()
                    && *agy_state
                        .get_or_insert_with(|| agy_status(&all, now_secs, &f.path, &mut agy_usable))
                        != AgyStatus::NotSignedIn
            });
        }
        true
    })
}

const LOGIN_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const AGY_LOGIN_CHECK_TIMEOUT: Duration = Duration::from_secs(8);
const LOGIN_CHECK_STDERR_LIMIT: u64 = 16 * 1024;
const BAD_CONFIG_CHARS: usize = 160;

fn bad_config_detail(stderr: &str) -> Option<String> {
    let clean = crate::relay::printable(stderr);
    let (line, after_mark) = clean.lines().find_map(|l| {
        l.split_once("Error loading config")
            .map(|(_, rest)| (l, rest))
    })?;
    let raw = after_mark.split_once(": ").map_or(line, |(_, rest)| rest);
    let detail = relay_log::one_line(raw, BAD_CONFIG_CHARS);
    if detail.is_empty() {
        Some(relay_log::one_line(line, BAD_CONFIG_CHARS))
    } else {
        Some(detail)
    }
}

/// Result of running `codex login status` within `limit`. Stdin is closed, stdout is discarded,
/// and stderr is read (up to a few KB) only after the program exits: exit 0 is `SignedIn`, a
/// non-zero exit whose stderr contains `Error loading config` is `BadConfig`, any other non-zero
/// exit is `NotSignedIn`, and a start failure, wait error, or time-out is `NoAnswer`.
fn codex_signed_in_at(path: &Path, limit: Duration) -> LoginCheck {
    let mut command = clean_command(path);
    command
        .args(["login", "status"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let Ok(mut child) = command.spawn() else {
        return LoginCheck::NoAnswer;
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return LoginCheck::SignedIn;
                }
                let mut err = Vec::new();
                if let Some(stderr) = child.stderr.take() {
                    use std::io::Read;
                    let _ = stderr.take(LOGIN_CHECK_STDERR_LIMIT).read_to_end(&mut err);
                }
                let text = String::from_utf8_lossy(&err);
                return match bad_config_detail(&text) {
                    Some(detail) => LoginCheck::BadConfig(detail),
                    None => LoginCheck::NotSignedIn,
                };
            }
            Ok(None) if start.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return LoginCheck::NoAnswer;
            }
        }
    }
}

/// Drain `reader` completely (so a full pipe never blocks the child) while checking ASCII
/// case-insensitively whether the stream contains `sign in`.
fn drain_mentions_sign_in(mut reader: impl std::io::Read) -> bool {
    const NEEDLE: &[u8] = b"sign in";
    const KEEP: usize = NEEDLE.len() - 1;
    let mut found = false;
    let mut buf = [0u8; 4096];
    let mut window = Vec::with_capacity(KEEP + buf.len());
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if found {
                    continue;
                }
                window.extend_from_slice(&buf[..n]);
                if window
                    .windows(NEEDLE.len())
                    .any(|w| w.eq_ignore_ascii_case(NEEDLE))
                {
                    found = true;
                    window.clear();
                } else if window.len() > KEEP {
                    let drop = window.len() - KEEP;
                    window.drain(..drop);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    found
}

fn kill_login_check_child(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(pgid) = libc::pid_t::try_from(child.id()) {
        if pgid > 0 {
            // SAFETY: negative pid targets only the process group created for this child.
            let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Result of running `agy models` within `limit`. Stdin is closed and stdout/stderr are drained
/// concurrently so a full pipe cannot block: exit 0 is `SignedIn`, a non-zero exit whose stdout
/// or stderr contains `sign in` (any case) is `NotSignedIn`, and everything else is `NoAnswer`.
fn agy_signed_in_at(path: &Path, limit: Duration) -> LoginCheck {
    let mut command = clean_command(path);
    command
        .arg("models")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let Ok(mut child) = command.spawn() else {
        return LoginCheck::NoAnswer;
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let tx_out = tx.clone();
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            let _ = tx_out.send(drain_mentions_sign_in(stdout));
        });
    } else {
        let _ = tx.send(false);
    }
    if let Some(stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            let _ = tx.send(drain_mentions_sign_in(stderr));
        });
    } else {
        let _ = tx.send(false);
    }
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return LoginCheck::SignedIn;
                }
                let mut found_sign_in = false;
                for _ in 0..2 {
                    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                        Ok(true) => {
                            found_sign_in = true;
                            break;
                        }
                        Ok(false) => {}
                        Err(_) => break,
                    }
                }
                return if found_sign_in {
                    LoginCheck::NotSignedIn
                } else {
                    LoginCheck::NoAnswer
                };
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                kill_login_check_child(&mut child);
                return LoginCheck::NoAnswer;
            }
        }
    }
}

/// Agents that can be started, in order of preference:
/// 1. newest qualifying run of this repository
/// 2. newest qualifying run in any repository in the same data directory
/// 3. installed agents with an unattended mode in `FALLBACK_ORDER`
///
/// Keeps the first entry per binary and drops entries not on PATH or refused by `resolve_chain`.
fn candidates_in_order(found: &[Found], all: &[Value], repo: &Path) -> Vec<PickedAgent> {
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
    candidates
}

/// Choose up to two agents when `--chain` is omitted:
/// 1. newest qualifying run of this repository
/// 2. newest qualifying run in any repository in the same data directory
/// 3. installed agents with an unattended mode in `FALLBACK_ORDER`
///
/// Keeps the first entry per binary, drops entries not on PATH or refused by `resolve_chain`,
/// moves agents whose newest stage is out of usage with a future `resets_at`, or failed less
/// than 24 hours ago because the agent was not signed in, to the end. If `codex` would be in
/// the first two were it signed in, checks whether it is signed in (`CODEX_API_KEY`, a recent
/// normal `codex` stage after the last sign-in failure, or `codex login status`): if signed in,
/// it keeps its normal place regardless of an older sign-in failure; if not, it moves behind
/// every other installed agent (including set-aside ones). Takes the first two.
pub fn pick_chain(
    path_var: &OsStr,
    log_root: Option<&Path>,
    repo: &Path,
    now_secs: i64,
) -> Result<Vec<PickedAgent>, String> {
    pick_chain_with_note(path_var, log_root, repo, now_secs).map(|picked| picked.agents)
}

/// Like [`pick_chain`], also returning notes when `codex` or `agy` could not be used.
pub fn pick_chain_with_note(
    path_var: &OsStr,
    log_root: Option<&Path>,
    repo: &Path,
    now_secs: i64,
) -> Result<PickedChain, String> {
    let home = codex_home();
    pick_chain_inner(
        path_var,
        log_root,
        repo,
        now_secs,
        codex_api_key_set(),
        home.as_deref(),
        |path| codex_signed_in_at(path, LOGIN_CHECK_TIMEOUT),
        |path| agy_signed_in_at(path, AGY_LOGIN_CHECK_TIMEOUT),
    )
}

/// Check that at least one agent is available for an automatic chain without asking `codex` or
/// `agy` about its login status. Used before detaching so each check runs at most once per run.
pub fn ensure_any_agent(
    path_var: &OsStr,
    log_root: Option<&Path>,
    repo: &Path,
    now_secs: i64,
) -> Result<(), String> {
    pick_chain_inner(
        path_var,
        log_root,
        repo,
        now_secs,
        false,
        None,
        |_| LoginCheck::SignedIn,
        |_| LoginCheck::SignedIn,
    )
    .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
fn pick_chain_inner(
    path_var: &OsStr,
    log_root: Option<&Path>,
    repo: &Path,
    now_secs: i64,
    has_codex_api_key: bool,
    codex_home: Option<&Path>,
    codex_usable: impl FnOnce(&Path) -> LoginCheck,
    agy_usable: impl FnOnce(&Path) -> LoginCheck,
) -> Result<PickedChain, String> {
    let found = scan(path_var);
    let all = log_root.map(relay_log::runs).unwrap_or_default();
    let base = candidates_in_order(&found, &all, repo);
    if base.is_empty() {
        return Err(format!(
            "none of the agents it can start is on PATH ({}). Install one, sign in to it, and run the same command again.",
            FALLBACK_ORDER.join(", ")
        ));
    }

    let exhausted = exhausted_agents(&all, now_secs);
    let signed_out = signed_out_agents(&all, now_secs);
    let mut agy_state: Option<AgyStatus> = None;
    let mut codex_state: Option<CodexStatus> = None;
    let mut agy_check = Some(agy_usable);
    let mut codex_check = Some(codex_usable);

    loop {
        // Unchecked agents are ranked as if signed in so a newer login overrides an older failure.
        let order = rank_order(
            &base,
            &exhausted,
            &signed_out,
            codex_state.as_ref().or(Some(&CodexStatus::SignedIn)),
            agy_state.or(Some(AgyStatus::SignedIn)),
        );
        let mut asked_any = false;
        if agy_state.is_none()
            && order
                .iter()
                .take(2)
                .any(|&i| chain_binary(&base[i].spec) == "agy")
        {
            if let Some(agy) = found
                .iter()
                .find(|f| f.agent.binary == "agy" && f.agent.unattended.is_some())
            {
                if let Some(check) = agy_check.take() {
                    agy_state = Some(agy_status(&all, now_secs, &agy.path, check));
                    asked_any = true;
                }
            }
        }
        if codex_state.is_none()
            && order
                .iter()
                .take(2)
                .any(|&i| chain_binary(&base[i].spec) == "codex")
        {
            if let Some(codex) = found
                .iter()
                .find(|f| f.agent.binary == "codex" && f.agent.unattended.is_some())
            {
                if let Some(check) = codex_check.take() {
                    codex_state = Some(codex_status(
                        has_codex_api_key,
                        codex_home,
                        &all,
                        now_secs,
                        &codex.path,
                        check,
                    ));
                    asked_any = true;
                }
            }
        }
        if !asked_any {
            break;
        }
    }

    let final_order = rank_order(
        &base,
        &exhausted,
        &signed_out,
        codex_state.as_ref(),
        agy_state,
    );
    let mut slots: Vec<Option<PickedAgent>> = base.into_iter().map(Some).collect();
    let candidates: Vec<PickedAgent> = final_order
        .into_iter()
        .take(2)
        .filter_map(|i| slots[i].take())
        .collect();
    let agy_note = (agy_state == Some(AgyStatus::NotSignedIn)).then(|| {
        let in_chain = candidates.iter().any(|p| chain_binary(&p.spec) == "agy");
        let only_agent = in_chain && candidates.len() == 1;
        format_agy_note(in_chain, only_agent)
    });
    let codex_note = match codex_state {
        Some(CodexStatus::Unusable(ref unusable)) => {
            let in_chain = candidates.iter().any(|p| chain_binary(&p.spec) == "codex");
            let only_agent = in_chain && candidates.len() == 1;
            Some(format_codex_note(
                unusable,
                in_chain,
                only_agent,
                has_codex_api_key,
            ))
        }
        _ => None,
    };
    Ok(PickedChain {
        agents: candidates,
        agy_note,
        codex_note,
    })
}

/// For `--resume` without `--chain` of a run with `chain_from: "picked"`: when `agy` is in
/// `chain` together with another agent, ask whether `agy` is signed in (unless its newest
/// recorded stage in the last 24 h ended normally). When it is known not to be signed in, move
/// all `agy` entries to the end (keeping relative order and models after `:`) and return the note.
pub fn reorder_resumed_chain(
    chain: &mut Vec<String>,
    path_var: &OsStr,
    log_root: Option<&Path>,
    now_secs: i64,
) -> Option<String> {
    let found = scan(path_var);
    let agy_path = found
        .iter()
        .find(|f| f.agent.binary == "agy" && f.agent.unattended.is_some())
        .map(|f| f.path.as_path());
    let all = log_root.map(relay_log::runs).unwrap_or_default();
    reorder_resumed_chain_inner(chain, &all, now_secs, agy_path, |path| {
        agy_signed_in_at(path, AGY_LOGIN_CHECK_TIMEOUT)
    })
}

fn reorder_resumed_chain_inner(
    chain: &mut Vec<String>,
    all: &[Value],
    now_secs: i64,
    agy_path: Option<&Path>,
    login_check: impl FnOnce(&Path) -> LoginCheck,
) -> Option<String> {
    let has_agy = chain.iter().any(|spec| chain_binary(spec) == "agy");
    let has_other = chain.iter().any(|spec| chain_binary(spec) != "agy");
    if !has_agy || !has_other {
        return None;
    }
    let path = agy_path?;
    if agy_status(all, now_secs, path, login_check) != AgyStatus::NotSignedIn {
        return None;
    }
    let mut others = Vec::with_capacity(chain.len());
    let mut agys = Vec::new();
    for spec in chain.drain(..) {
        if chain_binary(&spec) == "agy" {
            agys.push(spec);
        } else {
            others.push(spec);
        }
    }
    others.extend(agys);
    *chain = others;
    Some(format_agy_note(true, false))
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
        for name in ["cursor-agent", "grok", "claude"] {
            fake_agent(bin.path(), name);
        }
        let agy = bin.path().join("agy");
        std::fs::write(
            &agy,
            "#!/bin/sh\nif [ \"$1\" = models ]; then exit 1; fi\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();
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
            "none of the agents it can start is on PATH (agy, cursor-agent, grok, codex, claude). Install one, sign in to it, and run the same command again."
        );
        assert_eq!(
            ensure_any_agent(empty_bin.path().as_os_str(), None, repo.path(), 1000).unwrap_err(),
            err
        );
    }

    #[test]
    fn codex_login_status_moves_signed_out_codex_to_end_and_asks_only_when_needed() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let codex_dir = tempfile::tempdir().unwrap();
        let calls = rec.path().join("calls");
        let codex = bin.path().join("codex");
        std::fs::write(
            &codex,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = login ] && [ \"$2\" = status ]; then exit 1; fi\nexit 0\n",
                calls.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake_agent(bin.path(), "claude");
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());

        // `ensure_any_agent` does not ask codex about its login status.
        assert!(ensure_any_agent(bin.path().as_os_str(), None, repo.path(), 1000).is_ok());
        assert!(!calls.exists());

        // Signed-out codex moves behind claude and is asked once.
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            None,
            repo.path(),
            1000,
            false,
            Some(codex_dir.path()),
            |p| codex_signed_in_at(p, LOGIN_CHECK_TIMEOUT),
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["claude", "codex"]
        );
        assert_eq!(picked.codex_note(), Some(CODEX_NOT_SIGNED_IN_NOTE));
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "login status\n");

        // Signed-in codex stays ahead of claude and is asked once.
        std::fs::write(
            &codex,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = login ] && [ \"$2\" = status ]; then exit 0; fi\nexit 1\n",
                calls.display()
            ),
        )
        .unwrap();
        let _ = std::fs::remove_file(&calls);
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            None,
            repo.path(),
            1000,
            false,
            Some(codex_dir.path()),
            |p| codex_signed_in_at(p, LOGIN_CHECK_TIMEOUT),
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["codex", "claude"]
        );
        assert_eq!(picked.codex_note(), None);
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "login status\n");

        // Point 1: exit 0 after a recent sign-in failure counts only when auth.json was modified
        // after that stage ended (falling back to the run's end).
        std::fs::write(codex_dir.path().join("auth.json"), "{}").unwrap();
        let auth_mtime = i64::try_from(
            std::fs::metadata(codex_dir.path().join("auth.json"))
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        let now = auth_mtime + 20;

        let logs_newer_auth = tempfile::tempdir().unwrap();
        write_run(
            logs_newer_auth.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": auth_mtime - 20, "ended": auth_mtime - 10,
                "finished": true, "accepted": false, "chain_from": "picked",
                "repo": repo.path().display().to_string(),
                "chain": ["codex"],
                "stages": [{ "agent": "codex", "needs_sign_in": true }],
            }),
        );
        let _ = std::fs::remove_file(&calls);
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs_newer_auth.path()),
            repo.path(),
            now,
            false,
            Some(codex_dir.path()),
            |p| codex_signed_in_at(p, LOGIN_CHECK_TIMEOUT),
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["codex", "claude"]
        );
        assert_eq!(picked.codex_note(), None);
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "login status\n");

        // auth.json NOT modified after the failed run ended: exit 0 does not override the failure.
        let logs = tempfile::tempdir().unwrap();
        write_run(
            logs.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": auth_mtime - 10, "ended": auth_mtime,
                "finished": true, "accepted": false, "chain_from": "picked",
                "repo": repo.path().display().to_string(),
                "chain": ["codex"],
                "stages": [{ "agent": "codex", "needs_sign_in": true }],
            }),
        );
        let _ = std::fs::remove_file(&calls);
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs.path()),
            repo.path(),
            now,
            false,
            Some(codex_dir.path()),
            |p| codex_signed_in_at(p, LOGIN_CHECK_TIMEOUT),
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["claude", "codex"]
        );
        assert_eq!(
            picked.codex_note(),
            Some(
                "note: codex could not sign in at its last run, so it comes last (sign in with: codex login)"
            )
        );
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "login status\n");
        let next = next_agent_inner(
            bin.path().as_os_str(),
            Some(logs.path()),
            repo.path(),
            &[],
            |_| false,
            now,
            false,
            Some(codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| LoginCheck::SignedIn,
        );
        assert_eq!(next.as_ref().map(|p| p.spec.as_str()), Some("claude"));

        // Missing auth.json (e.g. keyring store): exit 0 after failure counts as signed in.
        let empty_codex_dir = tempfile::tempdir().unwrap();
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs_newer_auth.path()),
            repo.path(),
            now,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["codex", "claude"]
        );
        assert_eq!(picked.codex_note(), None);

        // Not-signed-in codex goes behind every other agent, including set-aside ones.
        std::fs::write(
            &codex,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = login ] && [ \"$2\" = status ]; then exit 1; fi\nexit 0\n",
                calls.display()
            ),
        )
        .unwrap();
        let logs_both_down = tempfile::tempdir().unwrap();
        write_run(
            logs_both_down.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 900, "ended": 950, "finished": true,
                "accepted": false, "chain_from": "picked",
                "repo": repo.path().display().to_string(),
                "chain": ["codex", "claude"],
                "stages": [
                    { "agent": "codex", "needs_sign_in": true },
                    { "agent": "claude", "needs_sign_in": true },
                ],
            }),
        );
        let _ = std::fs::remove_file(&calls);
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs_both_down.path()),
            repo.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |p| codex_signed_in_at(p, LOGIN_CHECK_TIMEOUT),
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["claude", "codex"]
        );
        assert_eq!(picked.codex_note(), Some(CODEX_NOT_SIGNED_IN_NOTE));
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "login status\n");

        // Left out: codex dropped behind a set-aside agent says "so it is left out".
        let bin3 = tempfile::tempdir().unwrap();
        for name in ["agy", "cursor-agent", "codex"] {
            fake_agent(bin3.path(), name);
        }
        let logs_agy_down = tempfile::tempdir().unwrap();
        write_run(
            logs_agy_down.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 900, "ended": 950, "finished": true,
                "accepted": false, "chain_from": "picked",
                "repo": repo.path().display().to_string(),
                "chain": ["agy"],
                "stages": [{ "agent": "agy", "needs_sign_in": true }],
            }),
        );
        let picked = pick_chain_inner(
            bin3.path().as_os_str(),
            Some(logs_agy_down.path()),
            repo.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::NotSignedIn,
            |_| LoginCheck::NoAnswer,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["cursor-agent", "agy"]
        );
        assert_eq!(
            picked.codex_note(),
            Some(
                "note: codex is installed but not signed in, so it is left out (sign in with: codex login)"
            )
        );

        // Only agent + NoAnswer: no place clause and no remedy.
        let bin_only = tempfile::tempdir().unwrap();
        fake_agent(bin_only.path(), "codex");
        let picked = pick_chain_inner(
            bin_only.path().as_os_str(),
            None,
            repo.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::NotSignedIn,
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked.codex_note(),
            Some("note: codex is installed but not signed in (sign in with: codex login)")
        );
        let picked = pick_chain_inner(
            bin_only.path().as_os_str(),
            None,
            repo.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::NoAnswer,
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked.codex_note(),
            Some("note: codex did not answer \"codex login status\"")
        );
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            None,
            repo.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::NoAnswer,
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked.codex_note(),
            Some("note: codex did not answer \"codex login status\", so it comes last")
        );

        // Point 2: CODEX_API_KEY skips the check and ignores unmarked sign-in failures.
        let mut asked = false;
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs.path()),
            repo.path(),
            now,
            true,
            Some(empty_codex_dir.path()),
            |_| {
                asked = true;
                LoginCheck::NotSignedIn
            },
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert!(!asked);
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["codex", "claude"]
        );
        assert_eq!(picked.codex_note(), None);

        // Point 2: a marked `codex_api_key: true` failure counts when CODEX_API_KEY is set now.
        let logs_api_key = tempfile::tempdir().unwrap();
        write_run(
            logs_api_key.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 900, "ended": 950, "finished": true,
                "accepted": false, "chain_from": "picked",
                "repo": repo.path().display().to_string(),
                "chain": ["codex"],
                "stages": [{ "agent": "codex", "needs_sign_in": true, "codex_api_key": true }],
            }),
        );
        let mut asked = false;
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs_api_key.path()),
            repo.path(),
            1000,
            true,
            Some(empty_codex_dir.path()),
            |_| {
                asked = true;
                LoginCheck::SignedIn
            },
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert!(!asked);
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["claude", "codex"]
        );
        assert_eq!(
            picked.codex_note(),
            Some(
                "note: codex could not sign in at its last run, so it comes last (correct or unset CODEX_API_KEY)"
            )
        );
        assert_eq!(
            next_agent_inner(
                bin.path().as_os_str(),
                Some(logs_api_key.path()),
                repo.path(),
                &[],
                |_| false,
                1000,
                true,
                Some(empty_codex_dir.path()),
                |_| LoginCheck::SignedIn,
                |_| LoginCheck::SignedIn,
            )
            .map(|p| p.spec)
            .as_deref(),
            Some("claude")
        );

        // With CODEX_API_KEY unset, a marked `codex_api_key: true` failure does not block login.
        let mut asked = false;
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs_api_key.path()),
            repo.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| {
                asked = true;
                LoginCheck::SignedIn
            },
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert!(asked);
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["codex", "claude"]
        );
        assert_eq!(picked.codex_note(), None);

        // A normal codex stage after a marked failure clears it even with CODEX_API_KEY set.
        write_run(
            logs_api_key.path(),
            "relay-2-0-0",
            json!({
                "id": "relay-2-0-0", "started": 960, "ended": 980, "finished": true,
                "accepted": true, "chain_from": "typed",
                "repo": repo.path().display().to_string(),
                "chain": ["codex"],
                "stages": [{ "agent": "codex", "exit": 0 }],
            }),
        );
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs_api_key.path()),
            repo.path(),
            1000,
            true,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::NotSignedIn,
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["codex", "claude"]
        );
        assert_eq!(picked.codex_note(), None);

        // Point 3: top-level model_provider other than openai still asks (to catch BadConfig),
        // but other answers keep codex signed in unless a recent sign-in failure says otherwise.
        let custom_provider = tempfile::tempdir().unwrap();
        std::fs::write(
            custom_provider.path().join("config.toml"),
            "# comment\nmodel_provider = \"openrouter\"\n[profiles.x]\nmodel = \"m\"\n",
        )
        .unwrap();
        let mut asked = false;
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            None,
            repo.path(),
            1000,
            false,
            Some(custom_provider.path()),
            |_| {
                asked = true;
                LoginCheck::NotSignedIn
            },
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert!(asked);
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["codex", "claude"]
        );
        assert_eq!(picked.codex_note(), None);

        let mut asked = false;
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs.path()),
            repo.path(),
            now,
            false,
            Some(custom_provider.path()),
            |_| {
                asked = true;
                LoginCheck::SignedIn
            },
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert!(asked);
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["claude", "codex"]
        );
        assert_eq!(
            picked.codex_note(),
            Some(
                "note: codex could not sign in at its last run, so it comes last (sign in with: codex login)"
            )
        );

        // `model_provider = "openai"` or one inside a [table] still asks.
        for cfg in [
            "model_provider = \"openai\"\n",
            "[profiles.alt]\nmodel_provider = \"openrouter\"\n",
            "# model_provider = \"openrouter\"\n",
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("config.toml"), cfg).unwrap();
            let mut asked = false;
            let _ = pick_chain_inner(
                bin.path().as_os_str(),
                None,
                repo.path(),
                1000,
                false,
                Some(dir.path()),
                |_| {
                    asked = true;
                    LoginCheck::NotSignedIn
                },
                |_| LoginCheck::SignedIn,
            )
            .unwrap();
            assert!(asked, "config must still ask: {cfg:?}");
        }

        // A normal codex stage (exit 0) within 24h after needs_sign_in skips the check.
        let logs_recovered = tempfile::tempdir().unwrap();
        write_run(
            logs_recovered.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 800, "ended": 850, "finished": true,
                "accepted": false, "chain_from": "picked",
                "repo": repo.path().display().to_string(),
                "chain": ["codex"],
                "stages": [{ "agent": "codex", "needs_sign_in": true }],
            }),
        );
        write_run(
            logs_recovered.path(),
            "relay-2-0-0",
            json!({
                "id": "relay-2-0-0", "started": 900, "ended": 950, "finished": true,
                "accepted": true, "chain_from": "typed",
                "repo": repo.path().display().to_string(),
                "chain": ["codex"],
                "stages": [{ "agent": "codex", "exit": 0, "result_error": false }],
            }),
        );
        write_run(
            logs_recovered.path(),
            "relay-3-0-0",
            json!({
                "id": "relay-3-0-0", "started": 960, "ended": 990, "finished": true,
                "accepted": false, "chain_from": "typed",
                "repo": repo.path().display().to_string(),
                "chain": ["codex"],
                "stages": [{ "agent": "codex", "exit": 1 }],
            }),
        );
        let mut asked = false;
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs_recovered.path()),
            repo.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| {
                asked = true;
                LoginCheck::NotSignedIn
            },
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert!(!asked);
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["codex", "claude"]
        );
        assert_eq!(picked.codex_note(), None);

        // A normal stage before needs_sign_in, with result_error, or >24h old still asks.
        let logs_reexpired = tempfile::tempdir().unwrap();
        write_run(
            logs_reexpired.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 800, "ended": 850, "finished": true,
                "accepted": true,
                "repo": repo.path().display().to_string(),
                "chain": ["codex"],
                "stages": [{ "agent": "codex", "exit": 0 }],
            }),
        );
        write_run(
            logs_reexpired.path(),
            "relay-2-0-0",
            json!({
                "id": "relay-2-0-0", "started": 900, "ended": 950, "finished": true,
                "accepted": false,
                "repo": repo.path().display().to_string(),
                "chain": ["codex"],
                "stages": [{ "agent": "codex", "needs_sign_in": true }],
            }),
        );
        let mut asked = false;
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs_reexpired.path()),
            repo.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| {
                asked = true;
                LoginCheck::NotSignedIn
            },
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert!(asked);
        assert_eq!(picked.codex_note(), Some(CODEX_NOT_SIGNED_IN_NOTE));

        let logs_bad_zero = tempfile::tempdir().unwrap();
        write_run(
            logs_bad_zero.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 900, "ended": 950, "finished": true,
                "accepted": false,
                "repo": repo.path().display().to_string(),
                "chain": ["codex"],
                "stages": [{ "agent": "codex", "exit": 0, "result_error": true }],
            }),
        );
        let mut asked = false;
        let _ = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs_bad_zero.path()),
            repo.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| {
                asked = true;
                LoginCheck::NotSignedIn
            },
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert!(asked);

        let mut asked = false;
        let _ = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs_recovered.path()),
            repo.path(),
            950 + 24 * 3600,
            false,
            Some(empty_codex_dir.path()),
            |_| {
                asked = true;
                LoginCheck::NotSignedIn
            },
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert!(asked);

        // next_agent names codex only when signed in by the same rules.
        let mut asked = 0usize;
        let next = next_agent_inner(
            bin.path().as_os_str(),
            None,
            repo.path(),
            &[],
            |_| false,
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| {
                asked += 1;
                LoginCheck::NotSignedIn
            },
            |_| LoginCheck::SignedIn,
        );
        assert_eq!(asked, 1);
        assert_eq!(next.as_ref().map(|p| p.spec.as_str()), Some("claude"));

        let mut asked = 0usize;
        let next = next_agent_inner(
            bin.path().as_os_str(),
            Some(logs_newer_auth.path()),
            repo.path(),
            &[],
            |_| false,
            now,
            false,
            Some(codex_dir.path()),
            |_| {
                asked += 1;
                LoginCheck::SignedIn
            },
            |_| LoginCheck::SignedIn,
        );
        assert_eq!(asked, 1);
        assert_eq!(next.as_ref().map(|p| p.spec.as_str()), Some("codex"));

        let mut asked = 0usize;
        let next = next_agent_inner(
            bin.path().as_os_str(),
            Some(logs.path()),
            repo.path(),
            &[],
            |_| false,
            now,
            true,
            Some(empty_codex_dir.path()),
            |_| {
                asked += 1;
                LoginCheck::NotSignedIn
            },
            |_| LoginCheck::SignedIn,
        );
        assert_eq!(asked, 0);
        assert_eq!(next.as_ref().map(|p| p.spec.as_str()), Some("codex"));

        let mut asked = 0usize;
        let next = next_agent_inner(
            bin.path().as_os_str(),
            Some(logs_recovered.path()),
            repo.path(),
            &[],
            |_| false,
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| {
                asked += 1;
                LoginCheck::NotSignedIn
            },
            |_| LoginCheck::SignedIn,
        );
        assert_eq!(asked, 0);
        assert_eq!(next.as_ref().map(|p| p.spec.as_str()), Some("codex"));

        // Not among the first two candidates: codex is not asked and no note is set.
        fake_agent(bin.path(), "agy");
        fake_agent(bin.path(), "cursor-agent");
        let _ = std::fs::remove_file(&calls);
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            None,
            repo.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |p| codex_signed_in_at(p, LOGIN_CHECK_TIMEOUT),
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["agy", "cursor-agent"]
        );
        assert_eq!(picked.codex_note(), None);
        assert!(!calls.exists());

        // Timed-out or missing program returns NoAnswer.
        let slow = rec.path().join("slow-codex");
        std::fs::write(&slow, "#!/bin/sh\nsleep 2\nexit 0\n").unwrap();
        std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            codex_signed_in_at(&slow, Duration::from_millis(80)),
            LoginCheck::NoAnswer
        );
        assert_eq!(
            codex_signed_in_at(&rec.path().join("missing-codex"), Duration::from_secs(1)),
            LoginCheck::NoAnswer
        );
    }

    #[test]
    fn codex_auth_compared_with_failed_stage_end_before_run_end() {
        let bin = tempfile::tempdir().unwrap();
        fake_agent(bin.path(), "codex");
        fake_agent(bin.path(), "claude");
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        let codex_dir = tempfile::tempdir().unwrap();
        std::fs::write(codex_dir.path().join("auth.json"), "{}").unwrap();
        let auth_mtime = i64::try_from(
            std::fs::metadata(codex_dir.path().join("auth.json"))
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        let now = auth_mtime + 30;

        // auth.json is older than the run's end, but newer than the failed codex stage's end.
        let logs = tempfile::tempdir().unwrap();
        write_run(
            logs.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": auth_mtime - 20, "ended": auth_mtime + 10,
                "finished": true, "accepted": true, "chain_from": "picked",
                "repo": repo.path().display().to_string(),
                "chain": ["codex", "claude"],
                "stages": [
                    { "agent": "codex", "needs_sign_in": true, "ended_at": auth_mtime - 10 },
                    { "agent": "claude", "exit": 0 },
                ],
            }),
        );
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs.path()),
            repo.path(),
            now,
            false,
            Some(codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["codex", "claude"]
        );
        assert_eq!(picked.codex_note(), None);
        assert_eq!(
            next_agent_inner(
                bin.path().as_os_str(),
                Some(logs.path()),
                repo.path(),
                &[],
                |_| false,
                now,
                false,
                Some(codex_dir.path()),
                |_| LoginCheck::SignedIn,
                |_| LoginCheck::SignedIn,
            )
            .map(|p| p.spec)
            .as_deref(),
            Some("codex")
        );

        // auth.json modified at the same second as the failed stage's end does not count.
        let logs_same = tempfile::tempdir().unwrap();
        write_run(
            logs_same.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": auth_mtime - 20, "ended": auth_mtime + 10,
                "finished": true, "accepted": true, "chain_from": "picked",
                "repo": repo.path().display().to_string(),
                "chain": ["codex", "claude"],
                "stages": [
                    { "agent": "codex", "needs_sign_in": true, "ended_at": auth_mtime },
                    { "agent": "claude", "exit": 0 },
                ],
            }),
        );
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs_same.path()),
            repo.path(),
            now,
            false,
            Some(codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["claude", "codex"]
        );
        assert_eq!(
            picked.codex_note(),
            Some(
                "note: codex could not sign in at its last run, so it comes last (sign in with: codex login)"
            )
        );
    }

    #[test]
    fn codex_login_status_counts_when_auth_json_is_absent() {
        let bin = tempfile::tempdir().unwrap();
        fake_agent(bin.path(), "codex");
        fake_agent(bin.path(), "claude");
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        let codex_dir = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        write_run(
            logs.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 900, "ended": 980, "finished": true,
                "accepted": false, "chain_from": "picked",
                "repo": repo.path().display().to_string(),
                "chain": ["codex"],
                "stages": [{ "agent": "codex", "needs_sign_in": true, "ended_at": 950 }],
            }),
        );

        // No auth.json (e.g. keyring store): SignedIn overrides the recent failure.
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs.path()),
            repo.path(),
            1000,
            false,
            Some(codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["codex", "claude"]
        );
        assert_eq!(picked.codex_note(), None);
        assert_eq!(
            next_agent_inner(
                bin.path().as_os_str(),
                Some(logs.path()),
                repo.path(),
                &[],
                |_| false,
                1000,
                false,
                Some(codex_dir.path()),
                |_| LoginCheck::SignedIn,
                |_| LoginCheck::SignedIn,
            )
            .map(|p| p.spec)
            .as_deref(),
            Some("codex")
        );

        // No auth.json and NotSignedIn: codex still moves last with the usual note.
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs.path()),
            repo.path(),
            1000,
            false,
            Some(codex_dir.path()),
            |_| LoginCheck::NotSignedIn,
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["claude", "codex"]
        );
        assert_eq!(picked.codex_note(), Some(CODEX_NOT_SIGNED_IN_NOTE));

        // Once auth.json exists, its mtime must still be strictly after the failed stage's end.
        std::fs::write(codex_dir.path().join("auth.json"), "{}").unwrap();
        let auth_mtime = i64::try_from(
            std::fs::metadata(codex_dir.path().join("auth.json"))
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        let logs_with_auth = tempfile::tempdir().unwrap();
        write_run(
            logs_with_auth.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": auth_mtime - 10, "ended": auth_mtime,
                "finished": true, "accepted": false, "chain_from": "picked",
                "repo": repo.path().display().to_string(),
                "chain": ["codex"],
                "stages": [{ "agent": "codex", "needs_sign_in": true, "ended_at": auth_mtime }],
            }),
        );
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs_with_auth.path()),
            repo.path(),
            auth_mtime + 20,
            false,
            Some(codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["claude", "codex"]
        );
        assert_eq!(
            picked.codex_note(),
            Some(
                "note: codex could not sign in at its last run, so it comes last (sign in with: codex login)"
            )
        );
    }

    #[test]
    fn codex_bad_config_moves_codex_last_with_and_without_custom_provider() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let calls = rec.path().join("calls");
        let calls_path = calls.display();
        let codex = bin.path().join("codex");
        let bad_cfg_line =
            r#"/home/me/.codex/config.toml:9:12: `wire_api = "chat"` is no longer supported."#;
        let bad_cfg_script = format!(
            "#!/bin/sh\n\
printf '%s\\n' \"$*\" >> '{calls_path}'\n\
if [ \"$1\" = login ] && [ \"$2\" = status ]; then\n\
cat >&2 <<'EOF'\n\
Error loading configuration: {bad_cfg_line}\n\
How to fix: set `wire_api = \"responses\"` in your provider config.\n\
EOF\n\
exit 1\n\
fi\n\
exit 0\n"
        );
        std::fs::write(&codex, bad_cfg_script).unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake_agent(bin.path(), "claude");
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        let expected_note =
            format!("note: codex cannot load its settings, so it comes last ({bad_cfg_line})");

        // Without a custom provider: BadConfig moves codex last with the config error note.
        let plain_dir = tempfile::tempdir().unwrap();
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            None,
            repo.path(),
            1000,
            false,
            Some(plain_dir.path()),
            |p| codex_signed_in_at(p, LOGIN_CHECK_TIMEOUT),
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["claude", "codex"]
        );
        assert_eq!(picked.codex_note(), Some(expected_note.as_str()));
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "login status\n");
        let next = next_agent_inner(
            bin.path().as_os_str(),
            None,
            repo.path(),
            &[],
            |_| false,
            1000,
            false,
            Some(plain_dir.path()),
            |p| codex_signed_in_at(p, LOGIN_CHECK_TIMEOUT),
            |_| LoginCheck::SignedIn,
        );
        assert_eq!(next.as_ref().map(|p| p.spec.as_str()), Some("claude"));

        // With a custom model_provider: codex is still asked and BadConfig still moves it last.
        let custom_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            custom_dir.path().join("config.toml"),
            "model_provider = \"openrouter\"\n",
        )
        .unwrap();
        let _ = std::fs::remove_file(&calls);
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            None,
            repo.path(),
            1000,
            false,
            Some(custom_dir.path()),
            |p| codex_signed_in_at(p, LOGIN_CHECK_TIMEOUT),
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["claude", "codex"]
        );
        assert_eq!(picked.codex_note(), Some(expected_note.as_str()));
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "login status\n");
        let next = next_agent_inner(
            bin.path().as_os_str(),
            None,
            repo.path(),
            &[],
            |_| false,
            1000,
            false,
            Some(custom_dir.path()),
            |p| codex_signed_in_at(p, LOGIN_CHECK_TIMEOUT),
            |_| LoginCheck::SignedIn,
        );
        assert_eq!(next.as_ref().map(|p| p.spec.as_str()), Some("claude"));

        // With CODEX_API_KEY or a recent normal run, codex is still not asked.
        let mut asked = false;
        let _ = pick_chain_inner(
            bin.path().as_os_str(),
            None,
            repo.path(),
            1000,
            true,
            Some(custom_dir.path()),
            |_| {
                asked = true;
                LoginCheck::BadConfig("broken".into())
            },
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert!(!asked);
        let logs_normal = tempfile::tempdir().unwrap();
        write_run(
            logs_normal.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 900, "ended": 950, "finished": true,
                "accepted": true, "chain_from": "typed",
                "repo": repo.path().display().to_string(),
                "chain": ["codex"],
                "stages": [{ "agent": "codex", "exit": 0 }],
            }),
        );
        let mut asked = false;
        let _ = pick_chain_inner(
            bin.path().as_os_str(),
            Some(logs_normal.path()),
            repo.path(),
            1000,
            false,
            Some(custom_dir.path()),
            |_| {
                asked = true;
                LoginCheck::BadConfig("broken".into())
            },
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert!(!asked);

        // With a custom model_provider and exit 1 without `Error loading config`: picked, no note.
        let plain_fail = format!(
            "#!/bin/sh\n\
printf '%s\\n' \"$*\" >> '{calls_path}'\n\
if [ \"$1\" = login ] && [ \"$2\" = status ]; then\n\
echo 'Not logged in' >&2\n\
exit 1\n\
fi\n\
exit 0\n"
        );
        std::fs::write(&codex, plain_fail).unwrap();
        let _ = std::fs::remove_file(&calls);
        let picked = pick_chain_inner(
            bin.path().as_os_str(),
            None,
            repo.path(),
            1000,
            false,
            Some(custom_dir.path()),
            |p| codex_signed_in_at(p, LOGIN_CHECK_TIMEOUT),
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["codex", "claude"]
        );
        assert_eq!(picked.codex_note(), None);
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "login status\n");

        // Left-out and only-agent variants of the BadConfig note.
        let detail = bad_cfg_line.to_string();
        assert_eq!(
            format_codex_note(
                &CodexUnusable::BadConfig(detail.clone()),
                false,
                false,
                false
            ),
            format!("note: codex cannot load its settings, so it is left out ({bad_cfg_line})")
        );
        assert_eq!(
            format_codex_note(&CodexUnusable::BadConfig(detail), true, true, false),
            format!("note: codex cannot load its settings ({bad_cfg_line})")
        );

        // Control chars/ANSI are cleaned and the reason is cut at 160 characters.
        let long_raw = format!(
            "Error loading configuration: \x1b[31m{}\x1b[0m\n",
            "x".repeat(200)
        );
        let cut = bad_config_detail(&long_raw).unwrap();
        assert_eq!(cut.chars().count(), BAD_CONFIG_CHARS);
        assert!(cut.ends_with("..."));

        // A program that prints Error loading config but does not exit in time stays NoAnswer.
        let slow_bad = rec.path().join("slow-bad-codex");
        std::fs::write(
            &slow_bad,
            "#!/bin/sh\necho 'Error loading configuration: bad' >&2\nsleep 2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&slow_bad, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            codex_signed_in_at(&slow_bad, Duration::from_millis(80)),
            LoginCheck::NoAnswer
        );
    }

    #[test]
    fn agy_signed_in_at_checks_models_exit_output_pipes_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        let agy = dir.path().join("agy");
        let write_script = |body: &str| {
            std::fs::write(&agy, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();
        };

        // Exit 0 with stdin closed: SignedIn, invoked with `models`.
        let _ = std::fs::remove_file(&calls);
        write_script(&format!(
            "printf '%s\\n' \"$*\" >> '{}'\nif [ -t 0 ]; then exit 2; fi\ncat > /dev/null\nexit 0",
            calls.display()
        ));
        assert_eq!(
            agy_signed_in_at(&agy, AGY_LOGIN_CHECK_TIMEOUT),
            LoginCheck::SignedIn
        );
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "models\n");

        // Exit 1 with `Please sign in` on stderr: NotSignedIn.
        write_script("echo 'Error: Please sign in to view available models.' >&2\nexit 1");
        assert_eq!(
            agy_signed_in_at(&agy, AGY_LOGIN_CHECK_TIMEOUT),
            LoginCheck::NotSignedIn
        );

        // Exit 1 with `SIGN IN` on stdout: NotSignedIn.
        write_script("echo 'Error: please SIGN IN first'\nexit 1");
        assert_eq!(
            agy_signed_in_at(&agy, AGY_LOGIN_CHECK_TIMEOUT),
            LoginCheck::NotSignedIn
        );

        // Large output (>100 KB) on stdout and stderr cannot block pipes.
        write_script(
            "dd if=/dev/zero bs=1024 count=128 2>/dev/null | tr '\\0' 'x'\n\
             dd if=/dev/zero bs=1024 count=128 2>/dev/null | tr '\\0' 'y' >&2\n\
             echo 'Error: Please sign in now.'\n\
             exit 1",
        );
        assert_eq!(
            agy_signed_in_at(&agy, AGY_LOGIN_CHECK_TIMEOUT),
            LoginCheck::NotSignedIn
        );

        // Large output without `sign in`: NoAnswer.
        write_script(
            "dd if=/dev/zero bs=1024 count=128 2>/dev/null | tr '\\0' 'x'\n\
             echo 'temporary outage' >&2\n\
             exit 1",
        );
        assert_eq!(
            agy_signed_in_at(&agy, AGY_LOGIN_CHECK_TIMEOUT),
            LoginCheck::NoAnswer
        );

        // Other exit error without `sign in`: NoAnswer.
        write_script("echo 'network unreachable' >&2\nexit 2");
        assert_eq!(
            agy_signed_in_at(&agy, AGY_LOGIN_CHECK_TIMEOUT),
            LoginCheck::NoAnswer
        );

        // Boundary split across 4096-byte read buffer.
        let mut split = vec![b'a'; 4092];
        split.extend_from_slice(b"SiGn In please");
        assert!(drain_mentions_sign_in(std::io::Cursor::new(split)));
        assert!(!drain_mentions_sign_in(std::io::Cursor::new(
            b"nothing about auth here".to_vec()
        )));

        // Timeout returns NoAnswer and kills the process group.
        let child_pid_file = dir.path().join("child.pid");
        let slow = dir.path().join("slow-agy");
        std::fs::write(
            &slow,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nwait\n",
                child_pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            agy_signed_in_at(&slow, Duration::from_millis(200)),
            LoginCheck::NoAnswer
        );
        if let Ok(text) = std::fs::read_to_string(&child_pid_file) {
            if let Ok(pid) = text.trim().parse::<libc::pid_t>() {
                std::thread::sleep(Duration::from_millis(50));
                let rc = unsafe { libc::kill(pid, 0) };
                assert_ne!(rc, 0, "grandchild pid {pid} should be gone");
            }
        }

        // Missing executable: NoAnswer.
        assert_eq!(
            agy_signed_in_at(&dir.path().join("missing-agy"), Duration::from_secs(1)),
            LoginCheck::NoAnswer
        );

        // ensure_any_agent never calls `agy models`.
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let bin_calls = rec.path().join("calls");
        let bin_agy = bin.path().join("agy");
        std::fs::write(
            &bin_agy,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 1\n",
                bin_calls.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin_agy, std::fs::Permissions::from_mode(0o755)).unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        assert!(ensure_any_agent(bin.path().as_os_str(), None, repo.path(), 1000).is_ok());
        assert!(!bin_calls.exists());
    }

    #[test]
    fn agy_pick_chain_ordering_recent_stage_notes_and_codex_interaction() {
        let repo_a = tempfile::tempdir().unwrap();
        let repo_b = tempfile::tempdir().unwrap();
        init_repo(repo_a.path());
        init_repo(repo_b.path());
        let empty_codex_dir = tempfile::tempdir().unwrap();

        // Only agent and NotSignedIn: note has no `, so it goes last`.
        let bin_only = tempfile::tempdir().unwrap();
        fake_agent(bin_only.path(), "agy");
        let mut asked = 0usize;
        let picked = pick_chain_inner(
            bin_only.path().as_os_str(),
            None,
            repo_a.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| {
                asked += 1;
                LoginCheck::NotSignedIn
            },
        )
        .unwrap();
        assert_eq!(asked, 1);
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["agy"]
        );
        assert_eq!(
            picked.agy_note(),
            Some("note: agy is not signed in (sign in by starting agy once)")
        );

        // SignedIn overrides an older needs_sign_in record (new login counts at once).
        let bin3 = tempfile::tempdir().unwrap();
        for name in ["agy", "cursor-agent", "grok"] {
            fake_agent(bin3.path(), name);
        }
        let logs_signed_out = tempfile::tempdir().unwrap();
        write_run(
            logs_signed_out.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 900, "ended": 950, "finished": true,
                "accepted": false, "chain_from": "picked",
                "repo": repo_a.path().display().to_string(),
                "chain": ["agy"],
                "stages": [{ "agent": "agy", "needs_sign_in": true }],
            }),
        );
        let picked = pick_chain_inner(
            bin3.path().as_os_str(),
            Some(logs_signed_out.path()),
            repo_a.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| LoginCheck::SignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["agy", "cursor-agent"]
        );
        assert_eq!(picked.agy_note(), None);

        // NotSignedIn with 2+ other working agents: agy falls out of chain with `left out`.
        let picked = pick_chain_inner(
            bin3.path().as_os_str(),
            None,
            repo_a.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| LoginCheck::NotSignedIn,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["cursor-agent", "grok"]
        );
        assert_eq!(
            picked.agy_note(),
            Some("note: agy is not signed in, so it is left out (sign in by starting agy once)")
        );

        // NoAnswer keeps the order by records with no agy note.
        let picked = pick_chain_inner(
            bin3.path().as_os_str(),
            Some(logs_signed_out.path()),
            repo_a.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| LoginCheck::NoAnswer,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["cursor-agent", "grok"]
        );
        assert_eq!(picked.agy_note(), None);

        // NoAnswer preserves tie-breaking order when another agent also has needs_sign_in.
        let logs_both_rec = tempfile::tempdir().unwrap();
        write_run(
            logs_both_rec.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 900, "ended": 950, "finished": true,
                "accepted": true, "chain_from": "typed",
                "repo": repo_a.path().display().to_string(),
                "chain": ["cursor-agent", "agy"],
                "stages": [
                    { "agent": "cursor-agent", "needs_sign_in": true },
                    { "agent": "agy", "needs_sign_in": true },
                ],
            }),
        );
        let picked = pick_chain_inner(
            bin3.path().as_os_str(),
            Some(logs_both_rec.path()),
            repo_a.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| LoginCheck::NoAnswer,
        )
        .unwrap();
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["grok", "cursor-agent"]
        );
        assert_eq!(picked.agy_note(), None);

        // NotSignedIn agy stays in chain ahead of unusable codex, and both notes appear.
        let bin_ac = tempfile::tempdir().unwrap();
        for name in ["agy", "cursor-agent", "codex"] {
            fake_agent(bin_ac.path(), name);
        }
        let mut agy_asked = 0usize;
        let mut codex_asked = 0usize;
        let picked = pick_chain_inner(
            bin_ac.path().as_os_str(),
            None,
            repo_a.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| {
                codex_asked += 1;
                LoginCheck::NotSignedIn
            },
            |_| {
                agy_asked += 1;
                LoginCheck::NotSignedIn
            },
        )
        .unwrap();
        assert_eq!(agy_asked, 1);
        assert_eq!(codex_asked, 1);
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["cursor-agent", "agy"]
        );
        assert_eq!(picked.agy_note(), Some(AGY_NOT_SIGNED_IN_NOTE));
        assert_eq!(
            picked.codex_note(),
            Some(
                "note: codex is installed but not signed in, so it is left out (sign in with: codex login)"
            )
        );

        // Newest agy stage in last 24h (another repo) ended normally -> counts as signed in
        // without asking.
        let logs_normal = tempfile::tempdir().unwrap();
        write_run(
            logs_normal.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 900, "ended": 950, "finished": true,
                "accepted": true, "chain_from": "typed",
                "repo": repo_b.path().display().to_string(),
                "chain": ["agy"],
                "stages": [{ "agent": "agy", "exit": 0 }],
            }),
        );
        let mut asked = 0usize;
        let picked = pick_chain_inner(
            bin3.path().as_os_str(),
            Some(logs_normal.path()),
            repo_a.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| {
                asked += 1;
                LoginCheck::NotSignedIn
            },
        )
        .unwrap();
        assert_eq!(asked, 0);
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["agy", "cursor-agent"]
        );
        assert_eq!(picked.agy_note(), None);

        // Normal stage older than 24h, followed by failed stage, or exit 0 with result_error
        // still asks.
        let mut asked = 0usize;
        let _ = pick_chain_inner(
            bin3.path().as_os_str(),
            Some(logs_normal.path()),
            repo_a.path(),
            950 + 24 * 3600,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| {
                asked += 1;
                LoginCheck::NotSignedIn
            },
        )
        .unwrap();
        assert_eq!(asked, 1);

        let logs_failed_after = tempfile::tempdir().unwrap();
        write_run(
            logs_failed_after.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 900, "ended": 950, "finished": true,
                "accepted": true, "chain_from": "typed",
                "repo": repo_b.path().display().to_string(),
                "chain": ["agy"],
                "stages": [
                    { "agent": "agy", "exit": 0 },
                    { "agent": "agy", "exit": 1 },
                ],
            }),
        );
        let mut asked = 0usize;
        let _ = pick_chain_inner(
            bin3.path().as_os_str(),
            Some(logs_failed_after.path()),
            repo_a.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| {
                asked += 1;
                LoginCheck::NotSignedIn
            },
        )
        .unwrap();
        assert_eq!(asked, 1);

        let logs_result_error = tempfile::tempdir().unwrap();
        write_run(
            logs_result_error.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 900, "ended": 950, "finished": true,
                "accepted": false, "chain_from": "typed",
                "repo": repo_b.path().display().to_string(),
                "chain": ["agy"],
                "stages": [{ "agent": "agy", "exit": 0, "result_error": true }],
            }),
        );
        let mut asked = 0usize;
        let _ = pick_chain_inner(
            bin3.path().as_os_str(),
            Some(logs_result_error.path()),
            repo_a.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| {
                asked += 1;
                LoginCheck::NotSignedIn
            },
        )
        .unwrap();
        assert_eq!(asked, 1);

        // Not among first two: agy is not asked and no note is set.
        let logs_other_first = tempfile::tempdir().unwrap();
        write_run(
            logs_other_first.path(),
            "relay-1-0-0",
            json!({
                "id": "relay-1-0-0", "started": 900, "ended": 950, "finished": true,
                "accepted": true, "chain_from": "typed",
                "repo": repo_a.path().display().to_string(),
                "chain": ["cursor-agent", "grok"],
                "stages": [],
            }),
        );
        let mut asked = 0usize;
        let picked = pick_chain_inner(
            bin3.path().as_os_str(),
            Some(logs_other_first.path()),
            repo_a.path(),
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| {
                asked += 1;
                LoginCheck::NotSignedIn
            },
        )
        .unwrap();
        assert_eq!(asked, 0);
        assert_eq!(
            picked
                .agents
                .iter()
                .map(|p| p.spec.as_str())
                .collect::<Vec<_>>(),
            vec!["cursor-agent", "grok"]
        );
        assert_eq!(picked.agy_note(), None);

        // next_agent skips agy when NotSignedIn, keeps it when NoAnswer or recent normal stage.
        let next = next_agent_inner(
            bin3.path().as_os_str(),
            None,
            repo_a.path(),
            &[],
            |_| false,
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| LoginCheck::NotSignedIn,
        );
        assert_eq!(next.as_ref().map(|p| p.spec.as_str()), Some("cursor-agent"));

        let next = next_agent_inner(
            bin_only.path().as_os_str(),
            None,
            repo_a.path(),
            &[],
            |_| false,
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| LoginCheck::NotSignedIn,
        );
        assert_eq!(next, None);

        let next = next_agent_inner(
            bin_only.path().as_os_str(),
            Some(logs_signed_out.path()),
            repo_a.path(),
            &[],
            |_| false,
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| LoginCheck::NoAnswer,
        );
        assert_eq!(next.as_ref().map(|p| p.spec.as_str()), Some("agy"));

        let mut asked = 0usize;
        let next = next_agent_inner(
            bin3.path().as_os_str(),
            Some(logs_normal.path()),
            repo_a.path(),
            &[],
            |_| false,
            1000,
            false,
            Some(empty_codex_dir.path()),
            |_| LoginCheck::SignedIn,
            |_| {
                asked += 1;
                LoginCheck::NotSignedIn
            },
        );
        assert_eq!(asked, 0);
        assert_eq!(next.as_ref().map(|p| p.spec.as_str()), Some("agy"));
    }

    #[test]
    fn agy_reorder_resumed_chain_preserves_models_and_skips_when_not_needed() {
        let dir = tempfile::tempdir().unwrap();
        let agy_path = dir.path().join("agy");
        std::fs::write(&agy_path, "#!/bin/sh\nexit 0\n").unwrap();

        // Moves agy entries (with models) to the end and returns the note.
        let mut chain = vec![
            "agy:gemini-helium-high".to_string(),
            "cursor-agent:sonnet".to_string(),
            "agy:claude-opus".to_string(),
            "claude:haiku".to_string(),
        ];
        let mut asked = 0usize;
        let note = reorder_resumed_chain_inner(&mut chain, &[], 1000, Some(&agy_path), |_| {
            asked += 1;
            LoginCheck::NotSignedIn
        });
        assert_eq!(asked, 1);
        assert_eq!(note.as_deref(), Some(AGY_NOT_SIGNED_IN_NOTE));
        assert_eq!(
            chain,
            vec![
                "cursor-agent:sonnet",
                "claude:haiku",
                "agy:gemini-helium-high",
                "agy:claude-opus",
            ]
        );

        // Only agy (single or multiple models) -> does not ask, unchanged, no note.
        for only in [
            vec!["agy".to_string()],
            vec!["agy:m1".to_string(), "agy:m2".to_string()],
        ] {
            let mut c = only.clone();
            let mut asked = 0usize;
            let note = reorder_resumed_chain_inner(&mut c, &[], 1000, Some(&agy_path), |_| {
                asked += 1;
                LoginCheck::NotSignedIn
            });
            assert_eq!(asked, 0);
            assert_eq!(note, None);
            assert_eq!(c, only);
        }

        // No agy in chain -> does not ask, unchanged, no note.
        let mut no_agy = vec!["cursor-agent".to_string(), "claude".to_string()];
        let mut asked = 0usize;
        let note = reorder_resumed_chain_inner(&mut no_agy, &[], 1000, Some(&agy_path), |_| {
            asked += 1;
            LoginCheck::NotSignedIn
        });
        assert_eq!(asked, 0);
        assert_eq!(note, None);

        // Recent normal agy stage -> does not ask, unchanged, no note.
        let normal = vec![json!({
            "id": "relay-1-0-0", "started": 900, "ended": 950, "finished": true,
            "stages": [{ "agent": "agy", "exit": 0 }],
        })];
        let mut chain = vec!["agy:m".to_string(), "claude".to_string()];
        let mut asked = 0usize;
        let note = reorder_resumed_chain_inner(&mut chain, &normal, 1000, Some(&agy_path), |_| {
            asked += 1;
            LoginCheck::NotSignedIn
        });
        assert_eq!(asked, 0);
        assert_eq!(note, None);
        assert_eq!(chain, vec!["agy:m", "claude"]);

        // SignedIn or NoAnswer -> unchanged, no note.
        for reply in [LoginCheck::SignedIn, LoginCheck::NoAnswer] {
            let mut chain = vec!["agy:m".to_string(), "claude".to_string()];
            let note = reorder_resumed_chain_inner(&mut chain, &[], 1000, Some(&agy_path), |_| {
                reply.clone()
            });
            assert_eq!(note, None);
            assert_eq!(chain, vec!["agy:m", "claude"]);
        }

        // Missing agy binary -> does not ask, unchanged, no note.
        let mut chain = vec!["agy:m".to_string(), "claude".to_string()];
        let mut asked = 0usize;
        let note = reorder_resumed_chain_inner(&mut chain, &[], 1000, None, |_| {
            asked += 1;
            LoginCheck::NotSignedIn
        });
        assert_eq!(asked, 0);
        assert_eq!(note, None);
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
