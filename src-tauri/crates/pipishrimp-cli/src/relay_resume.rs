//! Resume logic for `pipishrimp relay --resume <RUN>`.
//!
//! A resumed run is always a brand-new run with its own id, branch, worktree and record. The old
//! run's branch, worktree (files and index) and record are only read.

use super::{
    limit_blocks, ExhaustedAgent, PreviousRun, RelayOptions, ResumeOptions, WaitClock,
    DEFAULT_ACCEPT_TIMEOUT_SECS, DEFAULT_IDLE_TIMEOUT_SECS, DEFAULT_REPAIR_ROUNDS,
    DEFAULT_REVIEW_ROUNDS, DEFAULT_STAGE_TIMEOUT_SECS, RESULT_GRACE,
};
use crate::relay_log;
use pipishrimp_core::external::{run_limited, sparse_flag, tail, Outcome};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub(crate) struct LastStageInfo {
    pub name: String,
    pub stdout: String,
    pub stderr: String,
    pub clean_finish: bool,
    pub out_of_usage: bool,
    pub how: Option<String>,
    pub changed: Option<String>,
    pub error_text: Option<String>,
    pub worked: bool,
}

pub(crate) struct ResumePlan {
    pub old_id: String,
    pub repo_dir: PathBuf,
    pub old_branch: String,
    pub old_tip: String,
    pub old_worktree: Option<PathBuf>,
    pub original_base: String,
    pub subdir_override: Option<String>,
    pub can_accept_without_agent_base: bool,
    pub has_stage: bool,
    pub last_stage: Option<LastStageInfo>,
    /// Last stage of `effective_old` when it was an empty interrupted stage, used when uncommitted
    /// edits from its worktree are carried over into this resume.
    pub carried_over_stage: Option<LastStageInfo>,
    pub exhausted: HashMap<String, ExhaustedAgent>,
    pub ended_out_of_usage: Option<(String, String, Option<i64>)>,
    pub out_of_usage_passed: bool,
    /// Whether the check passed on the untouched checkout, where the runs before found out.
    pub base_passes: Option<bool>,
    pub adopted_candidates: Vec<String>,
    /// The earlier run's logs were removed, so the previous agent's report is gone.
    pub report_gone: bool,
    /// A review's findings the old run had not seen accepted: the reviewer and the text.
    pub from_review: Option<(String, String)>,
    /// A run that already went on from this one and did not get there.
    pub continued_as: Option<String>,
    /// The run resumed from had no acceptance command (it ended NOT CHECKED).
    pub from_unchecked: bool,
    /// Branch of the user's checkout when the original run started.
    pub started_on: Option<String>,
    /// Base commit of the first run in the chain.
    pub origin_base: Option<String>,
    /// True when this run is a follow-up (either new text was supplied now, or inherited from an
    /// unfinished follow-up run).
    pub is_followup: bool,
    /// Commit an open follow-up started from when inherited by a plain resume. `None` for a fresh
    /// follow-up (which records its own start commit) and for non-follow-ups.
    pub followup_from: Option<String>,
    /// Open conflicts recorded in the old run's `open_conflicts` (falling back to
    /// `brought_in.conflicts` for older records).
    pub prior_open_conflicts: Vec<OpenConflict>,
}

const FOLLOWUP_HEADING: &str = "## Asked for after looking at the work so far";

fn append_followup(old_task: &str, followup: &str) -> String {
    format!(
        "{}\n\n{FOLLOWUP_HEADING}\n{}",
        old_task.trim_end_matches('\n'),
        followup.trim()
    )
}

/// Task text a follow-up run will record, for the start lock and same-task guard.
pub(crate) fn followup_guard_task(
    root: &Path,
    cwd: &Path,
    which: &str,
    followup: &str,
) -> Option<String> {
    let old = select_run(root, cwd, which).ok()?;
    let old_task = old["task"].as_str()?;
    Some(append_followup(old_task, followup))
}

impl ResumePlan {
    pub(crate) fn make_previous(&self, accept_passed: bool) -> PreviousRun {
        self.make_previous_with_carry(accept_passed, false)
    }

    pub(crate) fn make_previous_with_carry(
        &self,
        accept_passed: bool,
        carried_over: bool,
    ) -> PreviousRun {
        let picked = if carried_over {
            self.carried_over_stage
                .as_ref()
                .or(self.last_stage.as_ref())
        } else {
            self.last_stage.as_ref()
        };
        match picked {
            Some(last) => PreviousRun {
                name: last.name.clone(),
                outcome: Outcome {
                    exit: Some(if last.clean_finish { 0 } else { 1 }),
                    stdout: last.stdout.clone(),
                    stderr: last.stderr.clone(),
                    timed_out: false,
                    cancelled: false,
                    stalled: false,
                },
                no_claim: !last.clean_finish,
                out_of_usage: last.out_of_usage,
                accept_passed,
                how: last.how.clone(),
                changed: last.changed.clone(),
                error_text: last.error_text.clone(),
                worked: last.worked,
            },
            None => PreviousRun {
                name: format!("previous run {}", self.old_id),
                outcome: Outcome {
                    exit: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    timed_out: false,
                    cancelled: false,
                    stalled: false,
                },
                no_claim: true,
                out_of_usage: false,
                accept_passed,
                how: None,
                changed: None,
                error_text: None,
                worked: true,
            },
        }
    }
}

pub(crate) struct CarryOver {
    pub start_commit: String,
    pub carried_over: bool,
    pub notes: Vec<String>,
}

fn git_ok(dir: &Path, args: &[&str]) -> Option<String> {
    let mut c = Command::new("git");
    c.current_dir(dir).stdin(Stdio::null()).args(args);
    let o = run_limited(c, Duration::from_secs(60), None).ok()?;
    (o.exit == Some(0) && !o.timed_out && !o.stalled).then_some(o.stdout)
}

fn git_ok_no_optional_locks(dir: &Path, args: &[&str]) -> Option<String> {
    let mut c = Command::new("git");
    c.current_dir(dir)
        .stdin(Stdio::null())
        .arg("--no-optional-locks")
        .args(args);
    let o = run_limited(c, Duration::from_secs(60), None).ok()?;
    (o.exit == Some(0) && !o.timed_out && !o.stalled).then_some(o.stdout)
}

fn is_hex_sha(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn select_run(root: &Path, cwd: &Path, which: &str) -> Result<Value, String> {
    let mut all =
        relay_log::try_runs(root).map_err(|e| format!("cannot read {}: {e}", root.display()))?;
    if which == "last" {
        let mut here = relay_log::Here::new(cwd);
        if !here.in_git() {
            return Err("--resume last needs a git repository".to_string());
        }
        all.retain(|r| here.owns(r));
        if all.is_empty() {
            return Err("no relay run recorded for this repository".to_string());
        }
    }
    match relay_log::pick_run(&all, which) {
        relay_log::RunPick::One(r) => Ok(r.clone()),
        relay_log::RunPick::None => Err(format!("no run matches `{which}`")),
        relay_log::RunPick::Many => Err(format!("`{which}` matches more than one run")),
    }
}

fn check_resumable(old: &Value, has_followup: bool) -> Result<String, String> {
    let old_id = old["id"].as_str().unwrap_or("?").to_string();
    let finished = old["finished"].as_bool() == Some(true);
    let interrupted = relay_log::is_interrupted(old);
    if !finished && !interrupted {
        match relay_log::alive(old) {
            Some(true) => return Err(format!("{old_id} is still running")),
            None => {
                return Err(format!(
                    "{old_id} cannot be shown to have stopped (no process info)"
                ));
            }
            Some(false) => {}
        }
    }
    if finished && old["accepted"].as_bool() == Some(true) && !has_followup {
        let branch = old["branch"].as_str().unwrap_or("?");
        return Err(format!(
            "{old_id} was already accepted; merge it with: git merge --no-edit {branch}\nTo change it further: pipishrimp relay --resume {old_id} \"<what to change>\""
        ));
    }
    Ok(old_id)
}

fn recorded_common_dir(old: &Value) -> Option<PathBuf> {
    if let Some(g) = old["git_dir"].as_str().filter(|s| !s.is_empty()) {
        if let Ok(canon) = Path::new(g).canonicalize() {
            if canon.is_dir() {
                return Some(canon);
            }
        }
    }
    old["worktree"]
        .as_str()
        .filter(|s| !s.is_empty())
        .and_then(|w| relay_log::common_dir(Path::new(w)))
}

fn main_worktree_dir(dir: &Path) -> Option<PathBuf> {
    let text = git_ok(dir, &["worktree", "list", "--porcelain"])?;
    let mut current_path: Option<PathBuf> = None;
    let mut is_bare = false;
    for line in text.lines() {
        if line.is_empty() {
            if let Some(path) = current_path.take() {
                if !is_bare && path.is_dir() {
                    return Some(path);
                }
            }
            is_bare = false;
        } else if let Some(p) = line.strip_prefix("worktree ") {
            current_path = Some(PathBuf::from(p));
        } else if line == "bare" {
            is_bare = true;
        }
    }
    if let Some(path) = current_path {
        if !is_bare && path.is_dir() {
            return Some(path);
        }
    }
    None
}

fn recorded_subdir(old: &Value) -> Option<String> {
    old["subdir"]
        .as_str()
        .map(|s| s.trim_end_matches('/').to_string())
}

/// Returns `(start_dir, repo_dir, subdir_override)`.
fn locate_repo(
    old: &Value,
    cwd: &Path,
    old_id: &str,
) -> Result<(PathBuf, PathBuf, Option<String>), String> {
    let old_sub = recorded_subdir(old);
    let expected_common = recorded_common_dir(old);
    if let Some(repo_str) = old["repo"].as_str().filter(|s| !s.is_empty()) {
        let old_repo = PathBuf::from(repo_str);
        if old_repo.is_dir() {
            if let Some(actual) = relay_log::common_dir(&old_repo) {
                let matches = expected_common.as_ref().is_none_or(|exp| *exp == actual);
                if matches {
                    return Ok((old_repo.clone(), old_repo, old_sub));
                }
            }
        }
    }
    let Some(expected) = expected_common else {
        return Err(format!("repository for {old_id} cannot be found"));
    };
    if cwd.is_dir() && relay_log::common_dir(cwd).as_ref() == Some(&expected) {
        return Ok((cwd.to_path_buf(), cwd.to_path_buf(), old_sub));
    }
    let fallback = main_worktree_dir(&expected)
        .or_else(|| {
            old["worktree"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .filter(|p| p.is_dir() && relay_log::common_dir(p).as_ref() == Some(&expected))
        })
        .or_else(|| expected.is_dir().then_some(expected));
    match fallback {
        Some(path) => Ok((path.clone(), path, old_sub)),
        None => Err(format!("repository for {old_id} cannot be found")),
    }
}

fn merge_options(
    old: &Value,
    req: &ResumeOptions,
    start_dir: PathBuf,
) -> Result<RelayOptions, String> {
    let old_id = old["id"].as_str().unwrap_or(&req.run);
    let old_task = old["task"]
        .as_str()
        .ok_or_else(|| format!("{old_id} has no task recorded"))?;
    let task = match &req.followup {
        Some(text) => append_followup(old_task, text),
        None => old_task.to_string(),
    };
    let chain = req.chain.clone().unwrap_or_else(|| {
        old["chain"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    });
    let (accept, unchecked) = match &req.accept {
        Some(a) => (a.clone(), false),
        None if old["unchecked"].as_bool() == Some(true)
            || matches!(old.get("accept"), Some(Value::Null)) =>
        {
            (String::new(), true)
        }
        None => (
            old["accept"]
                .as_str()
                .ok_or_else(|| format!("{old_id} has no --accept command recorded"))?
                .to_string(),
            false,
        ),
    };
    let chain_from = if req.chain.is_some() {
        Some("typed".to_string())
    } else {
        old["chain_from"]
            .as_str()
            .filter(|s| *s == "picked")
            .map(str::to_string)
    };
    let accept_host = req.accept_host.clone().or_else(|| {
        old["accept_host"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    let accept_timeout = req.accept_timeout.unwrap_or_else(|| {
        Duration::from_secs(
            old["accept_timeout"]
                .as_u64()
                .filter(|&n| n >= 1)
                .unwrap_or(DEFAULT_ACCEPT_TIMEOUT_SECS),
        )
    });
    let stage_timeout = req.stage_timeout.unwrap_or_else(|| {
        Duration::from_secs(
            old["stage_timeout"]
                .as_u64()
                .filter(|&n| n >= 1)
                .unwrap_or(DEFAULT_STAGE_TIMEOUT_SECS),
        )
    });
    let repair = req.repair.unwrap_or_else(|| {
        old["repair"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(DEFAULT_REPAIR_ROUNDS)
    });
    let idle_timeout = match req.idle_timeout {
        Some(explicit) => explicit,
        None => match old.get("idle_timeout") {
            None => Some(Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS)),
            Some(v) if v.is_null() => None,
            Some(v) => v
                .as_u64()
                .and_then(|s| (s != 0).then_some(Duration::from_secs(s))),
        },
    };
    let link = req.link.clone().unwrap_or_else(|| {
        old["link"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    });
    let wait_for_limit = req
        .wait_for_limit
        .or_else(|| old["wait_for_limit"].as_u64().map(Duration::from_secs));
    let review = req
        .review
        .clone()
        .or_else(|| old["review"].as_str().map(str::to_string))
        .filter(|r| r != "none");
    if req.review_rounds.is_some() && review.is_none() {
        return Err("--review-rounds needs --review".to_string());
    }
    let review_rounds = req.review_rounds.unwrap_or_else(|| {
        old["review_rounds"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(DEFAULT_REVIEW_ROUNDS)
    });
    Ok(RelayOptions {
        task,
        chain,
        accept,
        unchecked,
        chain_from,
        picked_note: None,
        codex_note: None,
        agy_note: None,
        accept_host,
        accept_timeout,
        stage_timeout,
        repair,
        idle_timeout,
        result_grace: RESULT_GRACE,
        repo: start_dir,
        log_root: req.log_root.clone(),
        link,
        wait_for_limit,
        review,
        review_rounds,
        detached: req.detached,
    })
}

fn is_clean_normal_stage(stage: &Value) -> bool {
    let not_result_error = match stage.get("result_error").and_then(Value::as_bool) {
        Some(b) => !b,
        None => stage["how"].as_str() == Some("finished"),
    };
    stage["exit"].as_i64() == Some(0)
        && stage["timed_out"].as_bool() != Some(true)
        && stage["stalled"].as_bool() != Some(true)
        && stage["ended_early"].as_bool() != Some(true)
        && not_result_error
        && stage["how"].as_str() != Some("ended with an error result")
        && stage["out_of_usage"].as_bool() != Some(true)
        && stage["usage_limit"].is_null()
}

fn only_acceptance_unanswered(stage: &Value) -> bool {
    let settled_ok = !matches!(
        stage["settled"].as_str(),
        Some(s)
            if s.starts_with("UserBranch")
                || s.starts_with("Unrelated")
                || s.starts_with("CommitFailed")
                || s == "Skipped"
    );
    let host_unavailable = stage["accept_unavailable"]
        .as_str()
        .is_some_and(|s| !s.is_empty());
    let interrupted_during_accept = stage["interrupted"].as_bool() == Some(true)
        && (stage["how"]
            .as_str()
            .is_some_and(|h| h.ends_with("(acceptance interrupted)"))
            || stage["check_secs"].as_u64().is_some());
    settled_ok
        && stage["accepted"].as_bool() != Some(true)
        && stage["accept_timed_out"].as_bool() != Some(true)
        && (host_unavailable || interrupted_during_accept)
}

fn can_accept_without_agent_base(old: &Value, effective_old: &Value, accept: &str) -> bool {
    let same_accept = effective_old["accept"].as_str() == Some(accept);
    let no_preflight = old.get("preflight").is_none_or(Value::is_null)
        && effective_old.get("preflight").is_none_or(Value::is_null);
    let Some(last) = effective_old["stages"].as_array().and_then(|s| s.last()) else {
        return false;
    };
    let sent_back = [old, effective_old].into_iter().any(|run| {
        run["reviews"]
            .as_array()
            .and_then(|r| r.last())
            .is_some_and(|r| super::relay_review::review_is_pending(run, r))
    });
    // Accepted, and relay stopped during the review.
    let under_review = effective_old["accepted_commit"].is_string()
        && last["accepted"].as_bool() == Some(true)
        && !sent_back;
    same_accept
        && is_clean_normal_stage(last)
        && (under_review || (no_preflight && only_acceptance_unanswered(last)))
}

fn is_settled(run: &Value) -> bool {
    run["finished"].as_bool() == Some(true)
        && (run["accepted"].as_bool() == Some(true) || run["not_checked"].as_bool() == Some(true))
}

fn open_followup_from(run: &Value) -> Option<&str> {
    (!is_settled(run))
        .then(|| run["followup_from"].as_str())
        .flatten()
        .filter(|s| is_hex_sha(s))
}

/// Follow `resumed_from` while a resumed run has no stages of its own, reporting whether any
/// intermediate run carried over uncommitted changes or had an open follow-up.
fn effective_origin(root: &Path, old: &Value, old_id: &str) -> (Value, bool, Option<String>) {
    let mut cur = old.clone();
    let mut carried_between = false;
    let mut followup_between: Option<String> = None;
    let mut seen = HashSet::new();
    seen.insert(old_id.to_string());
    while cur["stages"].as_array().is_none_or(|s| s.is_empty()) {
        if cur["carried_over"].as_bool() == Some(true) {
            carried_between = true;
        }
        if followup_between.is_none() {
            followup_between = open_followup_from(&cur).map(str::to_string);
        }
        let Some(parent_id) = cur["resumed_from"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.contains('/') && *s != "." && *s != "..")
        else {
            break;
        };
        if !seen.insert(parent_id.to_string()) {
            break;
        }
        let Ok(text) = std::fs::read_to_string(root.join(parent_id).join("run.json")) else {
            break;
        };
        let Ok(parent) = serde_json::from_str::<Value>(&text) else {
            break;
        };
        cur = parent;
    }
    (cur, carried_between, followup_between)
}

/// First run's base commit in the `resumed_from` chain: `origin_base` when recorded, else the
/// `base` of the oldest readable run in the chain.
fn find_origin_base(root: &Path, old: &Value, old_id: &str) -> Option<String> {
    let mut cur = old.clone();
    let mut oldest_base: Option<String> = None;
    let mut seen = HashSet::new();
    seen.insert(old_id.to_string());
    loop {
        if let Some(ob) = cur["origin_base"]
            .as_str()
            .map(str::trim)
            .filter(|s| is_hex_sha(s))
        {
            return Some(ob.to_string());
        }
        if let Some(b) = cur["base"]
            .as_str()
            .map(str::trim)
            .filter(|s| is_hex_sha(s))
        {
            oldest_base = Some(b.to_string());
        }
        let Some(parent_id) = cur["resumed_from"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.contains('/') && *s != "." && *s != "..")
        else {
            break;
        };
        if !seen.insert(parent_id.to_string()) {
            break;
        }
        let Ok(text) = std::fs::read_to_string(root.join(parent_id).join("run.json")) else {
            break;
        };
        let Ok(parent) = serde_json::from_str::<Value>(&text) else {
            break;
        };
        cur = parent;
    }
    oldest_base
}

fn is_empty_interrupted_stage(stage: &Value) -> bool {
    stage["interrupted"].as_bool() == Some(true)
        && stage["files"].as_u64() == Some(0)
        && stage["tool_calls"].as_u64() == Some(0)
}

fn is_empty_blocked_stage(stage: &Value) -> bool {
    // One that used tools before its error did look at the task.
    let used_tools = stage["tool_calls"].as_u64().is_some_and(|n| n > 0)
        && stage["out_of_usage"].as_bool() != Some(true)
        && stage["needs_sign_in"].as_bool() != Some(true);
    (stage["could_not_work"].as_bool() == Some(true) && !used_tools)
        || (stage["files"].as_u64() == Some(0)
            && (stage["out_of_usage"].as_bool() == Some(true)
                || stage["needs_sign_in"].as_bool() == Some(true)
                || (stage["interrupted"].as_bool() == Some(true)
                    && stage["tool_calls"].as_u64() == Some(0))))
}

struct PrevStage {
    stage: Value,
    log_dir: PathBuf,
    carried_since: bool,
    pruned: bool,
    worked: bool,
}

fn last_stage_info(log_dir: &Path, s: &Value, carried_since: bool, worked: bool) -> LastStageInfo {
    let name = s["agent"].as_str().unwrap_or("previous agent").to_string();
    let (stdout, stderr) = read_old_stage_log(log_dir, s);
    let clean_finish = is_clean_normal_stage(s);
    let out_of_usage = s["out_of_usage"].as_bool() == Some(true);
    LastStageInfo {
        name,
        stdout,
        stderr,
        clean_finish,
        out_of_usage,
        how: s["how"]
            .as_str()
            .filter(|h| !clean_finish && *h != "finished")
            .map(str::to_string),
        changed: (!carried_since)
            .then(|| s["changed_paths"].as_str().map(str::to_string))
            .flatten(),
        error_text: s["error_text"].as_str().map(str::to_string),
        worked,
    }
}

/// Last stage that is not a could-not-work, out-of-usage, needs-sign-in, or empty interrupted
/// stage (unless uncommitted changes were carried over from it), walking back through
/// `resumed_from` while a run has only such stages (or none). When every stage found is of that
/// kind, falls back to the last stage of `effective_old`.
fn find_previous_stage(
    root: &Path,
    effective_old: &Value,
    effective_id: &str,
) -> Option<PrevStage> {
    let mut cur = effective_old.clone();
    let mut cur_id = effective_id.to_string();
    let mut carried_between = false;
    let mut seen = HashSet::new();
    seen.insert(cur_id.clone());
    loop {
        if let Some(stages) = cur["stages"].as_array() {
            if let Some(s) = stages.iter().rev().find(|s| {
                !is_empty_blocked_stage(s) || (carried_between && is_empty_interrupted_stage(s))
            }) {
                let pruned = cur["logs_pruned"].as_bool() == Some(true);
                return Some(PrevStage {
                    stage: s.clone(),
                    log_dir: root.join(&cur_id),
                    carried_since: carried_between,
                    pruned,
                    worked: true,
                });
            }
        }
        if cur["carried_over"].as_bool() == Some(true) {
            carried_between = true;
        }
        let Some(parent_id) = cur["resumed_from"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.contains('/') && *s != "." && *s != "..")
        else {
            break;
        };
        if !seen.insert(parent_id.to_string()) || seen.len() > 32 {
            break;
        }
        let Ok(text) = std::fs::read_to_string(root.join(parent_id).join("run.json")) else {
            break;
        };
        let Ok(parent) = serde_json::from_str::<Value>(&text) else {
            break;
        };
        cur_id = parent_id.to_string();
        cur = parent;
    }
    let last = effective_old["stages"].as_array().and_then(|s| s.last())?;
    let pruned = effective_old["logs_pruned"].as_bool() == Some(true);
    Some(PrevStage {
        stage: last.clone(),
        log_dir: root.join(effective_id),
        carried_since: false,
        pruned,
        worked: !is_empty_blocked_stage(last),
    })
}

/// Walk all stages in order like the live relay loop: set by an out-of-usage stage, cleared by a
/// clean finish. A resumed run starts from the `usage_guard` it recorded.
fn replay_out_of_usage(
    stages: &[Value],
    old_out_of_usage: Option<&Value>,
    guard: Option<&Value>,
) -> (Option<(String, String, Option<i64>)>, bool) {
    let guard = guard.filter(|v| v.is_object());
    let mut ended: Option<(String, String, Option<i64>)> = guard.map(|g| {
        (
            g["agent"].as_str().unwrap_or("?").to_string(),
            g["message"]
                .as_str()
                .unwrap_or("usage limit reached")
                .to_string(),
            g["resets_at"].as_i64(),
        )
    });
    let mut passed = guard.is_some_and(|g| g["passed"].as_bool() == Some(true));
    for s in stages {
        if s["out_of_usage"].as_bool() == Some(true) {
            let agent = s["agent"].as_str().unwrap_or("?").to_string();
            let message = s["usage_limit"]
                .as_str()
                .unwrap_or("usage limit reached")
                .to_string();
            let resets_at = s["resets_at"].as_i64();
            ended = Some((agent, message, resets_at));
            passed = s["accepted"].as_bool() == Some(true);
        } else if is_clean_normal_stage(s) {
            ended = None;
            passed = false;
        }
    }
    if let Some((agent, message, resets_at)) = &mut ended {
        if let Some(meta) = old_out_of_usage.filter(|v| v.is_object()) {
            if *agent == "?" {
                if let Some(a) = meta["agent"].as_str() {
                    *agent = a.to_string();
                }
            }
            if *message == "usage limit reached" {
                if let Some(m) = meta["message"].as_str() {
                    *message = m.to_string();
                }
            }
            if resets_at.is_none() {
                *resets_at = meta["resets_at"].as_i64();
            }
        }
    }
    (ended, passed)
}

fn adopted_candidates(old: &Value, effective_old: &Value) -> Vec<String> {
    let source = if old.get("adopted").is_some_and(Value::is_array) {
        old["adopted"].as_array()
    } else {
        effective_old["adopted"].as_array()
    };
    let mut out = Vec::new();
    for v in source.into_iter().flatten() {
        if let Some(name) = v.as_str().filter(|s| !s.is_empty()) {
            if !out.iter().any(|existing: &String| existing == name) {
                out.push(name.to_string());
            }
        }
    }
    out
}

/// Keep only recorded agent branches that still exist and whose tip is an ancestor of
/// `start_commit`.
pub(crate) fn filter_adopted(
    repo_dir: &Path,
    start_commit: &str,
    candidates: &[String],
) -> Vec<String> {
    let mut out = Vec::new();
    for name in candidates {
        let branch_ref = format!("refs/heads/{name}");
        if git_ok(repo_dir, &["rev-parse", "--verify", "--quiet", &branch_ref]).is_none() {
            continue;
        }
        if git_ok(
            repo_dir,
            &["merge-base", "--is-ancestor", &branch_ref, start_commit],
        )
        .is_some()
        {
            out.push(name.clone());
        }
    }
    out
}

fn read_old_stage_log(old_log_dir: &Path, stage: &Value) -> (String, String) {
    let Some(name) = stage["agent_log"]
        .as_str()
        .filter(|s| !s.is_empty() && !s.contains('/') && *s != "." && *s != "..")
    else {
        return (String::new(), String::new());
    };
    let Ok(text) = std::fs::read_to_string(old_log_dir.join(name)) else {
        return (String::new(), String::new());
    };
    match text.split_once("\n--- stderr ---\n") {
        Some((out, err)) => (out.to_string(), err.to_string()),
        None => (text, String::new()),
    }
}

fn chain_binary_name(entry: &str) -> &str {
    match entry.split_once(':') {
        Some((name, _)) => name.trim(),
        None => entry.trim(),
    }
}

fn record_usage_messages(run: &Value, msgs: &mut HashMap<String, String>) {
    let mut record = |key: &str, msg: &str| {
        let msg = msg.trim();
        if !key.is_empty() && !msg.is_empty() {
            msgs.entry(key.to_string())
                .or_insert_with(|| msg.to_string());
        }
    };
    // Newest stage first so the latest recorded message wins.
    for s in run["stages"].as_array().into_iter().flatten().rev() {
        if s["out_of_usage"].as_bool() != Some(true) {
            continue;
        }
        let Some(msg) = s["usage_limit"].as_str().filter(|m| !m.trim().is_empty()) else {
            continue;
        };
        let Some(agent) = s["agent"].as_str().filter(|a| !a.is_empty()) else {
            continue;
        };
        if let Some(model) = s["model"].as_str().map(str::trim).filter(|m| !m.is_empty()) {
            record(&format!("{agent}:{model}"), msg);
        }
        record(agent, msg);
    }
    for field in ["out_of_usage", "usage_guard"] {
        if let Some(obj) = run.get(field).filter(|v| v.is_object()) {
            if let (Some(agent), Some(msg)) = (obj["agent"].as_str(), obj["message"].as_str()) {
                record(agent, msg);
            }
        }
    }
}

fn collect_usage_messages(
    root: &Path,
    old: &Value,
    effective_old: &Value,
) -> HashMap<String, String> {
    let mut msgs = HashMap::new();
    record_usage_messages(old, &mut msgs);
    if effective_old.get("id") != old.get("id") {
        record_usage_messages(effective_old, &mut msgs);
    }
    let mut seen = HashSet::new();
    if let Some(id) = old["id"].as_str() {
        seen.insert(id.to_string());
    }
    if let Some(id) = effective_old["id"].as_str() {
        seen.insert(id.to_string());
    }
    let mut next = effective_old["resumed_from"]
        .as_str()
        .filter(|s| !s.is_empty() && !s.contains('/') && *s != "." && *s != "..")
        .map(str::to_string);
    while let Some(parent_id) = next {
        if !seen.insert(parent_id.clone()) || seen.len() > 32 {
            break;
        }
        let Ok(text) = std::fs::read_to_string(root.join(&parent_id).join("run.json")) else {
            break;
        };
        let Ok(parent) = serde_json::from_str::<Value>(&text) else {
            break;
        };
        record_usage_messages(&parent, &mut msgs);
        next = parent["resumed_from"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.contains('/') && *s != "." && *s != "..")
            .map(str::to_string);
    }
    msgs
}

fn lookup_usage_message(msgs: &HashMap<String, String>, key: &str) -> Option<String> {
    if let Some(m) = msgs.get(key) {
        return Some(m.clone());
    }
    if let Some((binary, _)) = key.split_once(':') {
        return msgs.get(binary).cloned();
    }
    None
}

fn seed_exhausted(
    root: &Path,
    old: &Value,
    effective_old: &Value,
    chain: &[String],
    now: i64,
) -> HashMap<String, ExhaustedAgent> {
    let mut out = HashMap::new();
    let messages = collect_usage_messages(root, old, effective_old);
    let source = if old.get("exhausted").is_some_and(Value::is_object) {
        old["exhausted"].as_object()
    } else if effective_old.get("exhausted").is_some_and(Value::is_object) {
        effective_old["exhausted"].as_object()
    } else {
        None
    };
    if let Some(map) = source {
        for (binary, val) in map {
            let Some(resets_at) = val.as_i64().filter(|&t| t > now) else {
                continue;
            };
            // The key may name one model (`claude:opus`), as in the live run.
            let chain_index = chain.iter().position(|e| {
                let model = e.split_once(':').map(|(_, m)| m.trim());
                limit_blocks(binary, chain_binary_name(e), model)
            });
            out.insert(
                binary.to_string(),
                ExhaustedAgent {
                    chain_index,
                    resets_at: Some(resets_at),
                    message: lookup_usage_message(&messages, binary),
                },
            );
        }
        return out;
    }
    let mut last_by_agent: HashMap<&str, &Value> = HashMap::new();
    for s in effective_old["stages"].as_array().into_iter().flatten() {
        if let Some(agent) = s["agent"].as_str().filter(|a| !a.is_empty()) {
            last_by_agent.insert(agent, s);
        }
    }
    for (binary, stage) in last_by_agent {
        if stage["out_of_usage"].as_bool() != Some(true) {
            continue;
        }
        let Some(resets_at) = stage["resets_at"].as_i64().filter(|&t| t > now) else {
            continue;
        };
        let chain_index = chain.iter().position(|e| chain_binary_name(e) == binary);
        let message = stage["usage_limit"]
            .as_str()
            .filter(|m| !m.trim().is_empty())
            .map(str::to_string)
            .or_else(|| lookup_usage_message(&messages, binary));
        out.insert(
            binary.to_string(),
            ExhaustedAgent {
                chain_index,
                resets_at: Some(resets_at),
                message,
            },
        );
    }
    out
}

/// The answer of another command says nothing about this one, nor does one given with other
/// links or on another host.
fn same_check(old: &Value, opts: &RelayOptions) -> bool {
    let old_links: HashSet<&str> = old["link"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|n| n.trim_end_matches('/'))
        .collect();
    let links: HashSet<&str> = opts.link.iter().map(|n| n.trim_end_matches('/')).collect();
    old["accept"].as_str() == Some(opts.accept.as_str())
        && old_links == links
        && old["accept_host"].as_str().filter(|s| !s.is_empty()) == opts.accept_host.as_deref()
}

/// What a record without `base_passes` shows about the check on the base, when it got an answer.
/// The first check of a resumed run is not made on the untouched checkout, and a run stopped
/// before its first check answered has neither a note nor a stage.
fn base_answer(old: &Value) -> Option<bool> {
    if old.get("resumed_from").is_some() {
        return None;
    }
    match old["preflight"].as_str() {
        Some("passes") => Some(true),
        // A check that could not run or timed out gave no answer.
        Some(_) => None,
        None => old["stages"]
            .as_array()
            .is_some_and(|s| !s.is_empty())
            .then_some(false),
    }
}

pub(crate) fn prepare(
    req: &ResumeOptions,
    clock: &WaitClock<'_>,
) -> Result<(RelayOptions, ResumePlan), String> {
    let Some(root) = req.log_root.as_deref() else {
        return Err("no data directory available (set PIPI_SHRIMP_DATA_DIR)".to_string());
    };
    let req_is_followup = match &req.followup {
        Some(text) if text.trim().is_empty() => {
            return Err(
                "the task is empty (give a prompt, or `-` with the task on stdin)".to_string(),
            );
        }
        Some(_) => true,
        None => false,
    };
    let old = select_run(root, &req.cwd, &req.run)?;
    let old_id = check_resumable(&old, req_is_followup)?;
    let all = relay_log::runs(root);
    let mut continued_as = None;
    if let Some(next) = relay_log::continuation(&all, &old_id) {
        let id = next["id"].as_str().unwrap_or("?");
        match relay_log::result_word(next) {
            "accepted" | "accepted (!)" => {
                let branch = next["branch"].as_str().unwrap_or("?");
                return Err(format!(
                    "{old_id} was already continued as {id} (accepted); merge it with: git merge --no-edit {branch}\nTo change it further: pipishrimp relay --resume {id} \"<what to change>\""
                ));
            }
            "running" => {
                return Err(format!(
                    "{old_id} was already continued as {id} (running); follow it with: pipishrimp relay-status {id}"
                ));
            }
            _ => continued_as = Some(id.to_string()),
        }
    }
    if old["finished"].as_bool() != Some(true) {
        if let Some((pgid, what)) = relay_log::still_running(&root.join(&old_id)) {
            return Err(format!(
                "{old_id}: relay is gone but its {what} is still running and may still change files; stop it first: kill -- -{pgid}"
            ));
        }
    }
    let (start_dir, repo_dir, subdir_override) = locate_repo(&old, &req.cwd, &old_id)?;
    let Some(old_branch) = old["branch"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return Err(format!("branch for {old_id} is not recorded"));
    };
    let branch_ref = format!("refs/heads/{old_branch}");
    let Some(old_tip) = git_ok(
        &repo_dir,
        &["rev-parse", "--verify", "--quiet", &branch_ref],
    )
    .map(|s| s.trim().to_string())
    .filter(|s| is_hex_sha(s)) else {
        return Err(format!(
            "branch {old_branch} for {old_id} no longer exists (it was merged or removed); start a new relay with the whole task"
        ));
    };
    let Some(original_base) = old["base"]
        .as_str()
        .map(str::trim)
        .filter(|s| is_hex_sha(s))
        .map(str::to_string)
    else {
        return Err(format!("{old_id} has no base commit recorded"));
    };
    let opts = merge_options(&old, req, start_dir)?;
    let mut old_worktree = old["worktree"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut old_tip = old_tip;
    // A relay killed during a review: what differs from the accepted commit is the reviewer's.
    let in_review = std::fs::read_to_string(root.join(&old_id).join("live.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .is_some_and(|live| live["review"].is_u64());
    if let Some(commit) = old["accepted_commit"].as_str().filter(|_| in_review) {
        old_tip = commit.to_string();
        old_worktree = None;
    }
    let (effective_old, carried_between, followup_between) = effective_origin(root, &old, &old_id);
    let followup_from = if req_is_followup {
        None
    } else {
        open_followup_from(&old)
            .map(str::to_string)
            .or_else(|| (!is_settled(&old)).then_some(followup_between).flatten())
    };
    let is_followup = req_is_followup || followup_from.is_some();
    let effective_id = effective_old["id"].as_str().unwrap_or(&old_id);
    let stages = effective_old["stages"].as_array().map(Vec::as_slice);
    let has_stage = stages.is_some_and(|s| !s.is_empty());
    let prev_stage = find_previous_stage(root, &effective_old, effective_id);
    let report_gone = prev_stage.as_ref().is_some_and(|p| p.pruned);
    let last_stage =
        prev_stage.map(|p| last_stage_info(&p.log_dir, &p.stage, p.carried_since, p.worked));
    let carried_over_stage = stages
        .and_then(|ss| {
            ss.iter()
                .rev()
                .find(|s| !is_empty_blocked_stage(s) || is_empty_interrupted_stage(s))
        })
        .filter(|s| is_empty_interrupted_stage(s))
        .map(|s| last_stage_info(&root.join(effective_id), s, true, true));
    let (ended_out_of_usage, replayed_passed) = replay_out_of_usage(
        stages.unwrap_or(&[]),
        effective_old.get("out_of_usage"),
        effective_old.get("usage_guard"),
    );
    // A pass of another command says nothing about this one.
    let out_of_usage_passed = !opts.unchecked
        && replayed_passed
        && effective_old["accept"].as_str() == Some(opts.accept.as_str());
    let base_passes = (!opts.unchecked && same_check(&old, &opts))
        .then(|| old["base_passes"].as_bool().or_else(|| base_answer(&old)))
        .flatten();
    let exhausted = seed_exhausted(root, &old, &effective_old, &opts.chain, (clock.now_secs)());
    let can_accept = !is_followup
        && !opts.unchecked
        && !carried_between
        && can_accept_without_agent_base(&old, &effective_old, &opts.accept);
    let adopted = adopted_candidates(&old, &effective_old);
    let origin_base = find_origin_base(root, &old, &old_id);
    let plan = ResumePlan {
        old_id,
        repo_dir,
        old_branch,
        old_tip,
        old_worktree,
        original_base,
        subdir_override,
        can_accept_without_agent_base: can_accept,
        has_stage,
        last_stage,
        carried_over_stage,
        exhausted,
        ended_out_of_usage,
        out_of_usage_passed,
        base_passes,
        adopted_candidates: adopted,
        report_gone,
        from_review: super::relay_review::pending_findings(root, [&old, &effective_old]),
        continued_as,
        from_unchecked: old["unchecked"].as_bool() == Some(true)
            || old["from_unchecked"].as_bool() == Some(true)
            || matches!(old.get("accept"), Some(Value::Null)),
        is_followup,
        followup_from,
        started_on: old["started_on"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        origin_base,
        prior_open_conflicts: read_open_conflicts(&old),
    };
    Ok((opts, plan))
}

fn parse_porcelain_z(text: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut iter = text.split('\0');
    while let Some(entry) = iter.next() {
        let bytes = entry.as_bytes();
        if bytes.len() < 4 || bytes[2] != b' ' || !entry.is_char_boundary(3) {
            continue;
        }
        let xy = &entry[..2];
        let path = &entry[3..];
        if xy.starts_with('R') || xy.starts_with('C') || bytes[1] == b'R' || bytes[1] == b'C' {
            let _ = iter.next();
        }
        out.push((xy, path));
    }
    out
}

fn is_unmerged_xy(xy: &str) -> bool {
    matches!(xy, "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU")
}

fn tracked_gitlinks(dir: &Path) -> BTreeSet<String> {
    let Some(out) = git_ok_no_optional_locks(dir, &["ls-files", "--stage", "-z"]) else {
        return BTreeSet::new();
    };
    let mut links = BTreeSet::new();
    for entry in out.split('\0') {
        if let Some((meta, path)) = entry.split_once('\t') {
            if meta.starts_with("160000 ") && !path.is_empty() {
                links.insert(path.trim_end_matches('/').to_string());
            }
        }
    }
    links
}

fn staged_new_gitlinks(dir: &Path, tmp_index: &Path, old_tip: &str) -> BTreeSet<String> {
    let mut c = Command::new("git");
    c.current_dir(dir)
        .stdin(Stdio::null())
        .arg("--no-optional-locks")
        .env("GIT_INDEX_FILE", tmp_index)
        .args([
            "diff",
            "--cached",
            "--raw",
            "--no-renames",
            "--ignore-submodules=none",
            "-z",
            old_tip,
        ]);
    let Ok(o) = run_limited(c, Duration::from_secs(60), None) else {
        return BTreeSet::new();
    };
    if o.exit != Some(0) || o.timed_out || o.stalled {
        return BTreeSet::new();
    }
    parse_new_gitlinks(&o.stdout)
}

/// Gitlinks added or changed between `base` and `tip` that are repositories in `dir`.
fn committed_gitlinks(dir: &Path, base: &str, tip: &str) -> BTreeSet<String> {
    let args = [
        "diff",
        "--raw",
        "--no-renames",
        "--ignore-submodules=none",
        "-z",
        base,
        tip,
    ];
    let mut links = git_ok_no_optional_locks(dir, &args)
        .map(|out| parse_new_gitlinks(&out))
        .unwrap_or_default();
    links.retain(|path| dir.join(path).join(".git").exists());
    links
}

/// Paths that are gitlinks on the new side of `git diff --raw --no-renames -z` output.
fn parse_new_gitlinks(raw: &str) -> BTreeSet<String> {
    let mut links = BTreeSet::new();
    let mut iter = raw.split('\0');
    while let Some(meta) = iter.next() {
        if !meta.starts_with(':') {
            continue;
        }
        let Some(path) = iter.next() else {
            break;
        };
        let fields: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        if fields.len() >= 5 && fields[1] == "160000" && !fields[4].starts_with('D') {
            links.insert(path.trim_end_matches('/').to_string());
        }
    }
    links
}

fn push_carry_notes(
    notes: &mut Vec<String>,
    old_wt: &Path,
    nested: &BTreeSet<String>,
    unmerged: &BTreeSet<String>,
) {
    for path in nested {
        notes.push(format!(
            "note: {path} is a submodule or nested repository in {}; its contents/edits cannot be carried over",
            old_wt.display()
        ));
    }
    if !unmerged.is_empty() {
        let names: Vec<&str> = unmerged.iter().map(String::as_str).collect();
        notes.push(format!(
            "note: old worktree {} had an unfinished merge; these files may hold conflict markers: {}",
            old_wt.display(),
            names.join(", ")
        ));
    }
}

/// Commit the old worktree's own files stand for, read from the second field of the last entry
/// in its `logs/HEAD` reflog. Returns `None` if there is no log, it cannot be read, or the entry
/// does not name a commit git knows.
fn worktree_head_commit(old_wt: &Path) -> Option<String> {
    let log_path = git_ok_no_optional_locks(
        old_wt,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "logs/HEAD",
        ],
    )?;
    let bytes = std::fs::read(log_path.trim()).ok()?;
    let last_line = bytes
        .split(|&b| b == b'\n')
        .rev()
        .find(|l| !l.iter().all(u8::is_ascii_whitespace))?;
    let sha_bytes = last_line
        .split(|&b| b.is_ascii_whitespace())
        .filter(|s| !s.is_empty())
        .nth(1)?;
    let sha = std::str::from_utf8(sha_bytes).ok()?;
    if !is_hex_sha(sha) {
        return None;
    }
    let full = git_ok_no_optional_locks(
        old_wt,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{sha}^{{commit}}"),
        ],
    )?;
    let full = full.trim();
    is_hex_sha(full).then(|| full.to_string())
}

fn diff_tree_files(dir: &Path, from: &str, to: &str) -> Vec<String> {
    git_ok_no_optional_locks(
        dir,
        &[
            "-c",
            "core.quotepath=false",
            "diff-tree",
            "-r",
            "--name-only",
            "-z",
            from,
            to,
        ],
    )
    .map(|out| {
        out.split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default()
}

fn format_file_list(files: &[String]) -> String {
    let shown: Vec<&str> = files.iter().take(5).map(String::as_str).collect();
    let more = match files.len().saturating_sub(5) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    format!("{}{more}", shown.join(", "))
}

/// Snapshot uncommitted changes (staged, modified, deleted, untracked; not ignored) in the old
/// worktree as one commit on top of `plan.old_tip` without touching the old worktree's files,
/// index, branch, or running any git hooks.
pub(crate) fn carry_over_commit(plan: &ResumePlan) -> Result<CarryOver, String> {
    let Some(old_wt) = plan.old_worktree.as_deref().filter(|p| p.is_dir()) else {
        return Ok(CarryOver {
            start_commit: plan.old_tip.clone(),
            carried_over: false,
            notes: Vec::new(),
        });
    };
    let Some(head_raw) = git_ok_no_optional_locks(old_wt, &["rev-parse", "--abbrev-ref", "HEAD"])
    else {
        return Ok(CarryOver {
            start_commit: plan.old_tip.clone(),
            carried_over: false,
            notes: vec![format!(
                "note: old worktree {} could not be read; its uncommitted changes were not carried over",
                old_wt.display()
            )],
        });
    };
    let head_ref = head_raw.trim();
    if head_ref != plan.old_branch {
        let is_detached = head_ref == "HEAD";
        let head_sha = if is_detached {
            git_ok_no_optional_locks(old_wt, &["rev-parse", "HEAD"])
                .map(|s| s.trim().to_string())
                .filter(|s| is_hex_sha(s))
        } else {
            None
        };
        let target = if is_detached {
            head_sha.as_deref().unwrap_or("HEAD")
        } else {
            head_ref
        };
        let count = git_ok_no_optional_locks(
            old_wt,
            &["rev-list", "--count", &format!("{}..HEAD", plan.old_tip)],
        )
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
        let status_opt = git_ok_no_optional_locks(
            old_wt,
            &[
                "status",
                "--porcelain",
                "--untracked-files=normal",
                "--ignore-submodules=none",
            ],
        );
        let mut notes = Vec::new();
        if count > 0 {
            let word = if count == 1 { "commit" } else { "commits" };
            let what = if is_detached {
                format!("detached commit {target}")
            } else {
                format!("branch {target}")
            };
            notes.push(format!(
                "note: old worktree {} has {what} checked out with {count} {word} not on {}; get them with: git merge --no-edit {target}",
                old_wt.display(),
                plan.old_branch
            ));
        }
        match status_opt {
            Some(s) if !s.trim().is_empty() => {
                let what = if is_detached {
                    format!("detached commit {target}")
                } else {
                    head_ref.to_string()
                };
                notes.push(format!(
                    "note: old worktree {} has {what} checked out instead of {}; its uncommitted changes were not carried over",
                    old_wt.display(),
                    plan.old_branch
                ));
            }
            None => {
                notes.push(format!(
                    "note: old worktree {} could not be checked for uncommitted changes",
                    old_wt.display()
                ));
            }
            Some(_) => {}
        }
        return Ok(CarryOver {
            start_commit: plan.old_tip.clone(),
            carried_over: false,
            notes,
        });
    }
    // An index that holds the branch's files is up to date, whatever its log says.
    let index_is_current = git_ok_no_optional_locks(
        old_wt,
        &["diff-index", "--cached", "--quiet", &plan.old_tip, "--"],
    )
    .is_some();
    let moved_from =
        worktree_head_commit(old_wt).filter(|c| !index_is_current && c != &plan.old_tip);
    let base_commit = moved_from.as_deref().unwrap_or(&plan.old_tip);
    let status_full = git_ok_no_optional_locks(
        old_wt,
        &[
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ],
    )
    .ok_or_else(|| {
        format!(
            "could not check status of old worktree {}",
            old_wt.display()
        )
    })?;
    // A nested repository an earlier stage committed leaves the worktree clean.
    let mut nested = committed_gitlinks(old_wt, &plan.original_base, &plan.old_tip);
    if status_full.is_empty() {
        let mut notes = Vec::new();
        push_carry_notes(&mut notes, old_wt, &nested, &BTreeSet::new());
        return Ok(CarryOver {
            start_commit: plan.old_tip.clone(),
            carried_over: false,
            notes,
        });
    }
    let gitlinks = tracked_gitlinks(old_wt);
    let mut unmerged = BTreeSet::new();
    for (xy, raw_path) in parse_porcelain_z(&status_full) {
        let clean = raw_path.trim_end_matches('/');
        if clean.is_empty() {
            continue;
        }
        if is_unmerged_xy(xy) {
            unmerged.insert(clean.to_string());
        }
        if (xy == "??" && old_wt.join(clean).join(".git").exists())
            || (gitlinks.contains(clean) && !xy.contains('D'))
        {
            nested.insert(clean.to_string());
        }
    }
    let status_carry = git_ok_no_optional_locks(
        old_wt,
        &[
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ],
    )
    .ok_or_else(|| {
        format!(
            "could not check status of old worktree {}",
            old_wt.display()
        )
    })?;
    let mut notes = Vec::new();
    if status_carry.is_empty() {
        push_carry_notes(&mut notes, old_wt, &nested, &unmerged);
        return Ok(CarryOver {
            start_commit: plan.old_tip.clone(),
            carried_over: false,
            notes,
        });
    }
    let real_index = git_ok_no_optional_locks(
        old_wt,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )
    .map(|s| PathBuf::from(s.trim()))
    .ok_or_else(|| {
        format!(
            "could not locate git index of old worktree {}",
            old_wt.display()
        )
    })?;
    let tmp = tempfile::tempdir()
        .map_err(|e| format!("could not create temp directory for carry-over index: {e}"))?;
    let tmp_index = tmp.path().join("index");
    if real_index.is_file() {
        std::fs::copy(&real_index, &tmp_index)
            .map_err(|e| format!("could not copy old worktree index: {e}"))?;
    } else {
        let mut rt = Command::new("git");
        rt.current_dir(old_wt)
            .stdin(Stdio::null())
            .env("GIT_INDEX_FILE", &tmp_index)
            .args(["-c", "core.hooksPath=/dev/null", "read-tree", base_commit]);
        let o = run_limited(rt, Duration::from_secs(60), None)
            .map_err(|e| format!("could not read old branch tree into temp index: {e}"))?;
        if o.exit != Some(0) {
            return Err(format!(
                "could not read old branch tree into temp index: {}",
                o.output().trim()
            ));
        }
    }
    let mut add = Command::new("git");
    add.current_dir(old_wt)
        .stdin(Stdio::null())
        .env("GIT_INDEX_FILE", &tmp_index)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "add",
            "-A",
            "--ignore-errors",
        ])
        .args(sparse_flag(old_wt));
    let o = run_limited(add, Duration::from_secs(300), None)
        .map_err(|e| format!("could not stage old worktree changes into temp index: {e}"))?;
    if o.timed_out || o.stalled {
        return Err(format!(
            "staging old worktree changes from {} timed out after 300s",
            old_wt.display()
        ));
    }
    if o.exit != Some(0) && moved_from.is_none() {
        let err = o.output();
        let detail = err.trim();
        let detail = if detail.is_empty() {
            format!("git add exited with {:?}", o.exit)
        } else {
            tail(detail, 400).replace('\n', "; ")
        };
        notes.push(format!(
            "note: some changes in old worktree {} could not be staged ({detail}); continuing with what was staged",
            old_wt.display()
        ));
    }
    nested.extend(staged_new_gitlinks(old_wt, &tmp_index, base_commit));
    push_carry_notes(&mut notes, old_wt, &nested, &unmerged);
    let mut wt_cmd = Command::new("git");
    wt_cmd
        .current_dir(old_wt)
        .stdin(Stdio::null())
        .env("GIT_INDEX_FILE", &tmp_index)
        .args(["-c", "core.hooksPath=/dev/null", "write-tree"]);
    let o = run_limited(wt_cmd, Duration::from_secs(60), None)
        .map_err(|e| format!("could not write carry-over tree: {e}"))?;
    if o.exit != Some(0) {
        return Err(format!(
            "could not write carry-over tree: {}",
            o.output().trim()
        ));
    }
    let tree_sha = o.stdout.trim().to_string();
    let base_tree = git_ok(old_wt, &["rev-parse", &format!("{base_commit}^{{tree}}")])
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if tree_sha.is_empty() || tree_sha == base_tree {
        return Ok(CarryOver {
            start_commit: plan.old_tip.clone(),
            carried_over: false,
            notes,
        });
    }
    if let Some(wt_commit) = moved_from.as_deref() {
        let files = diff_tree_files(old_wt, wt_commit, &tree_sha);
        let suffix = if files.is_empty() {
            String::new()
        } else {
            format!(": {}", format_file_list(&files))
        };
        notes.push(format!(
            "note: {} was moved outside its worktree; the uncommitted changes in {} were not carried over{suffix}",
            plan.old_branch,
            old_wt.display()
        ));
        return Ok(CarryOver {
            start_commit: plan.old_tip.clone(),
            carried_over: false,
            notes,
        });
    }
    let msg = format!("relay resume: uncommitted changes from {}", plan.old_id);
    let mut ct = Command::new("git");
    ct.current_dir(old_wt).stdin(Stdio::null()).args([
        "-c",
        "user.name=pipishrimp-relay",
        "-c",
        "user.email=relay@localhost",
        "-c",
        "commit.gpgsign=false",
        "-c",
        "core.hooksPath=/dev/null",
        "commit-tree",
        &tree_sha,
        "-p",
        &plan.old_tip,
        "-m",
        &msg,
    ]);
    let o = run_limited(ct, Duration::from_secs(60), None)
        .map_err(|e| format!("could not create carry-over commit: {e}"))?;
    if o.exit != Some(0) {
        return Err(format!(
            "could not create carry-over commit: {}",
            o.output().trim()
        ));
    }
    let commit_sha = o.stdout.trim().to_string();
    if !is_hex_sha(&commit_sha) {
        return Err(format!(
            "could not create carry-over commit: invalid sha `{commit_sha}`"
        ));
    }
    Ok(CarryOver {
        start_commit: commit_sha,
        carried_over: true,
        notes,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ConflictKind {
    Markers,
    BothChanged,
    DeletedThere,
    DeletedHere,
    Unplaced,
    BothRenamed,
}

impl ConflictKind {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            ConflictKind::Markers => "markers",
            ConflictKind::BothChanged => "both_changed",
            ConflictKind::DeletedThere => "deleted_there",
            ConflictKind::DeletedHere => "deleted_here",
            ConflictKind::Unplaced => "unplaced",
            ConflictKind::BothRenamed => "both_renamed",
        }
    }

    fn from_str(s: &str) -> Option<Self> {
        match s {
            "markers" => Some(ConflictKind::Markers),
            "both_changed" => Some(ConflictKind::BothChanged),
            "deleted_there" => Some(ConflictKind::DeletedThere),
            "deleted_here" => Some(ConflictKind::DeletedHere),
            "unplaced" => Some(ConflictKind::Unplaced),
            "both_renamed" => Some(ConflictKind::BothRenamed),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenConflict {
    pub path: String,
    pub kind: ConflictKind,
    pub branch: String,
    /// Object id the merge commit holds for `path`, or `None` when absent there.
    pub left: Option<String>,
    /// Marker lines (7+ `<` or `>`, followed by a space) that belong to the file itself.
    pub own_markers: usize,
    /// For `Unplaced`: true when the file came from the user's branch (stage 3).
    pub from_theirs: bool,
    /// For `Unplaced`: true once the file was recorded as missing on the relay branch.
    pub missing: bool,
    /// Merge commit that recorded this conflict, when known.
    pub merge: Option<String>,
    /// For `BothRenamed`: `[ours_name, theirs_name]`.
    pub names: Vec<String>,
}

pub(crate) fn open_conflicts_json(conflicts: &[OpenConflict]) -> Value {
    Value::Array(
        conflicts
            .iter()
            .map(|c| {
                let mut obj = serde_json::json!({
                    "path": c.path,
                    "kind": c.kind.as_str(),
                    "branch": c.branch,
                    "left": c.left,
                });
                if c.kind == ConflictKind::Markers {
                    obj["own_markers"] = serde_json::json!(c.own_markers);
                }
                if c.kind == ConflictKind::Unplaced && c.from_theirs {
                    obj["from_theirs"] = serde_json::json!(true);
                }
                if c.kind == ConflictKind::Unplaced && c.missing {
                    obj["missing"] = serde_json::json!(true);
                }
                if let Some(merge) = &c.merge {
                    obj["merge"] = serde_json::json!(merge);
                }
                if c.kind == ConflictKind::BothRenamed && !c.names.is_empty() {
                    obj["names"] = serde_json::json!(c.names);
                }
                obj
            })
            .collect(),
    )
}

fn read_open_conflicts(old: &Value) -> Vec<OpenConflict> {
    if let Some(arr) = old.get("open_conflicts").and_then(Value::as_array) {
        return arr
            .iter()
            .filter_map(|v| {
                let path = v["path"].as_str().filter(|s| !s.is_empty())?.to_string();
                let kind = ConflictKind::from_str(v["kind"].as_str()?)?;
                let branch = v["branch"].as_str().filter(|s| !s.is_empty())?.to_string();
                let left = match v.get("left") {
                    Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                    _ => None,
                };
                let own_markers = if kind == ConflictKind::Markers {
                    v["own_markers"]
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .unwrap_or(0)
                } else {
                    0
                };
                let from_theirs =
                    kind == ConflictKind::Unplaced && v["from_theirs"].as_bool() == Some(true);
                let missing =
                    kind == ConflictKind::Unplaced && v["missing"].as_bool() == Some(true);
                let merge = match v.get("merge") {
                    Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                    _ => None,
                };
                let names = if kind == ConflictKind::BothRenamed {
                    v["names"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                Some(OpenConflict {
                    path,
                    kind,
                    branch,
                    left,
                    own_markers,
                    from_theirs,
                    missing,
                    merge,
                    names,
                })
            })
            .collect();
    }
    // Older run records written before `open_conflicts` existed.
    let branch = old["brought_in"]["branch"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| old["started_on"].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("the user's branch");
    old["brought_in"]["conflicts"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|p| OpenConflict {
                    path: p.to_string(),
                    kind: ConflictKind::Markers,
                    branch: branch.to_string(),
                    left: None,
                    own_markers: 0,
                    from_theirs: false,
                    missing: false,
                    merge: None,
                    names: Vec::new(),
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone, Debug)]
pub(crate) struct BroughtIn {
    pub branch: String,
    pub commit: String,
    pub commits: u64,
    pub conflicts: Vec<String>,
    /// Conflicts left for the agent, classified with the object id recorded by the merge commit.
    pub open_conflicts: Vec<OpenConflict>,
    /// New `wt.start` (`T` for a fast-forward, or the merge commit SHA).
    pub start_commit: String,
    /// Files relay changed since `origin_base` that were reverted to `origin_base` when bringing
    /// in `branch` (fast-forward or merge).
    pub undone: Vec<String>,
}

pub(crate) enum BringInResult {
    /// Nothing to do (branch missing or its tip is already contained in `start_commit`).
    Nothing,
    /// Commits were brought in (fast-forward or merge, with or without conflicts).
    Done(BroughtIn),
    /// Could not bring in the commits; the worktree was restored to `start_commit`.
    Failed { branch: String, reason: String },
}

fn is_marker_line(line: &[u8]) -> bool {
    let Some(&ch @ (b'<' | b'>')) = line.first() else {
        return false;
    };
    let n = line.iter().take_while(|&&b| b == ch).count();
    n >= 7 && line.get(n) == Some(&b' ')
}

fn count_conflict_markers(bytes: &[u8]) -> usize {
    if bytes.contains(&0) {
        return 0;
    }
    bytes
        .split(|&b| b == b'\n')
        .filter(|line| is_marker_line(line))
        .count()
}

fn file_marker_count(dir: &Path, rel: &str) -> usize {
    let path = dir.join(rel);
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return 0;
    };
    if !meta.is_file() {
        return 0;
    }
    let Ok(bytes) = std::fs::read(&path) else {
        return 0;
    };
    count_conflict_markers(&bytes)
}

fn ref_marker_count(repo: &Path, rev: &str, rel: &str) -> usize {
    let spec = format!("{rev}:{rel}");
    let Some(out) = git_ok_no_optional_locks(repo, &["cat-file", "blob", &spec]) else {
        return 0;
    };
    count_conflict_markers(out.as_bytes())
}

fn oid_marker_count(repo: &Path, oid: &str) -> usize {
    let Some(out) = git_ok_no_optional_locks(repo, &["cat-file", "blob", oid]) else {
        return 0;
    };
    count_conflict_markers(out.as_bytes())
}

/// Marker lines the file `rel` had on the side `rev` before the merge. `oid` is what git recorded
/// for that side: usually that file, under this or its old name. When both sides renamed a file,
/// it is the merged text with the markers git has just written, which is not in `rev`.
fn own_marker_count(repo: &Path, rev: &str, rel: &str, oid: &str) -> usize {
    if tree_has_oid(repo, rev, oid) == Some(false) {
        return ref_marker_count(repo, rev, rel);
    }
    oid_marker_count(repo, oid)
}

fn tree_has_oid(repo: &Path, rev: &str, oid: &str) -> Option<bool> {
    let out = git_ok_no_optional_locks(
        repo,
        &["-c", "core.quotepath=false", "ls-tree", "-r", "-z", rev],
    )?;
    Some(out.split('\0').any(|entry| {
        entry
            .split_once('\t')
            .and_then(|(meta, _)| meta.split(' ').nth(2))
            == Some(oid)
    }))
}

/// Look up the object id of `rel` in `rev`.
/// Returns `Some(Some(oid))` if present, `Some(None)` if absent, or `None` if git failed.
pub(crate) fn path_oid_state(repo: &Path, rev: &str, rel: &str) -> Option<Option<String>> {
    let out = git_ok_no_optional_locks(
        repo,
        &[
            "-c",
            "core.quotepath=false",
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            rev,
            "--",
            rel,
        ],
    )?;
    let Some(entry) = out.split('\0').find(|s| !s.is_empty()) else {
        return Some(None);
    };
    let (meta, path) = entry.split_once('\t')?;
    if path != rel {
        return Some(None);
    }
    let mut parts = meta.split(' ');
    let _mode = parts.next()?;
    let _kind = parts.next()?;
    let oid = parts.next()?;
    Some(is_hex_sha(oid).then(|| oid.to_string()))
}

fn added_by_relay_commit(repo: &Path, merge: &str, rev: &str, path: &str) -> bool {
    let range = format!("{merge}..{rev}");
    git_ok_no_optional_locks(
        repo,
        &[
            "-c",
            "core.quotepath=false",
            "--literal-pathspecs",
            "log",
            "--first-parent",
            "--no-merges",
            "--no-renames",
            "--diff-filter=A",
            "--format=%H",
            &range,
            "--",
            path,
        ],
    )
    .is_some_and(|out| !out.trim().is_empty())
}

fn find_renamed_target(repo: &Path, from: &str, to: &str, target: &str) -> Option<String> {
    let out = git_ok_no_optional_locks(
        repo,
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "--name-status",
            "--find-renames=30%",
            "-z",
            from,
            to,
        ],
    )?;
    let mut iter = out.split('\0');
    while let Some(status) = iter.next() {
        if status.is_empty() {
            continue;
        }
        if status.starts_with('R') || status.starts_with('C') {
            let Some(old) = iter.next() else { break };
            let Some(new) = iter.next() else { break };
            if status.starts_with('R') && old == target {
                return Some(new.to_string());
            }
            continue;
        }
        let _ = iter.next();
    }
    None
}

/// True when `git diff --name-status --find-renames=30% -z <merge> <rev>` lists `target` as
/// deleted (`D`), or paired with a new path (`R`) that was not added by a commit of relay's own
/// after `merge` (for example, a similar file from the user's branch).
fn path_deleted_since(
    repo: &Path,
    merge: &str,
    rev: &str,
    target: &str,
    branch: &str,
    left: Option<&str>,
) -> bool {
    let Some(out) = git_ok_no_optional_locks(
        repo,
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "--name-status",
            "--find-renames=30%",
            "-z",
            merge,
            rev,
        ],
    ) else {
        return false;
    };
    let branch_ref = format!("refs/heads/{branch}");
    let mut iter = out.split('\0');
    while let Some(status) = iter.next() {
        if status.is_empty() {
            continue;
        }
        if status.starts_with('R') || status.starts_with('C') {
            let Some(old) = iter.next() else { break };
            let Some(new) = iter.next() else { break };
            if status.starts_with('R') && old == target {
                if !added_by_relay_commit(repo, merge, rev, new) {
                    return true;
                }
                let new_oid = path_oid_state(repo, rev, new).flatten();
                let same_blob = left.is_some() && new_oid.as_deref() == left;
                let blob_on_branch = new_oid
                    .as_deref()
                    .is_some_and(|oid| tree_has_oid(repo, &branch_ref, oid) == Some(true));
                return !same_blob && blob_on_branch;
            }
            continue;
        }
        let Some(path) = iter.next() else {
            break;
        };
        if status == "D" && path == target {
            return true;
        }
    }
    false
}

/// True when `conflict` is an `Unplaced` file from the user's branch that is missing on `rev`.
pub(crate) fn new_file_missing(repo: &Path, rev: &str, conflict: &OpenConflict) -> bool {
    if conflict.kind != ConflictKind::Unplaced || !conflict.from_theirs {
        return false;
    }
    if conflict.missing {
        let path_back = matches!(path_oid_state(repo, rev, &conflict.path), Some(Some(_)));
        let blob_back = conflict
            .left
            .as_deref()
            .is_some_and(|oid| tree_has_oid(repo, rev, oid) == Some(true));
        return !(path_back || blob_back);
    }
    if let Some(merge) = conflict.merge.as_deref() {
        return path_deleted_since(
            repo,
            merge,
            rev,
            &conflict.path,
            &conflict.branch,
            conflict.left.as_deref(),
        );
    }
    let Some(oid) = conflict.left.as_deref() else {
        return false;
    };
    path_oid_state(repo, rev, &conflict.path) == Some(None)
        && tree_has_oid(repo, rev, oid) == Some(false)
}

/// True when both names of a `BothRenamed` conflict are gone on `rev`.
pub(crate) fn both_renamed_missing(repo: &Path, rev: &str, conflict: &OpenConflict) -> bool {
    conflict.kind == ConflictKind::BothRenamed
        && conflict.names.len() == 2
        && conflict
            .names
            .iter()
            .all(|n| matches!(path_oid_state(repo, rev, n), Some(None)))
}

/// Update `names` for a `BothRenamed` conflict when a missing name was renamed again, and return
/// `Some(updated)` while both names remain present or both are gone.
pub(crate) fn refresh_both_renamed(
    repo: &Path,
    rev: &str,
    conflict: &OpenConflict,
) -> Option<OpenConflict> {
    if conflict.names.len() != 2 {
        return None;
    }
    let mut names = conflict.names.clone();
    let branch_ref = format!("refs/heads/{}", conflict.branch);
    let exists = |n: &str| !matches!(path_oid_state(repo, rev, n), Some(None));
    let merge = conflict.merge.as_deref();
    for i in 0..2 {
        if exists(&names[i]) {
            continue;
        }
        let other = names[1 - i].clone();
        let old_name = names[i].clone();
        let valid =
            |new: &String| new != &other && matches!(path_oid_state(repo, rev, new), Some(Some(_)));
        let found = merge
            .and_then(|m| find_renamed_target(repo, m, rev, &old_name))
            .filter(valid)
            .or_else(|| {
                let m = merge?;
                let p2 = format!("{m}^2");
                find_renamed_target(repo, &p2, &branch_ref, &old_name)
                    .or_else(|| find_renamed_target(repo, m, &branch_ref, &old_name))
                    .filter(valid)
            });
        if let Some(new_name) = found {
            names[i] = new_name;
        }
    }
    let present = [exists(&names[0]), exists(&names[1])];
    if present == [true, true] || present == [false, false] {
        let mut updated = conflict.clone();
        updated.names = names;
        Some(updated)
    } else {
        None
    }
}

/// True when the user has settled `conflict` on their branch: it contains `relay_rev` (relay's
/// work was merged), or has the same file (or none) at that path. Equal files say nothing when
/// relay had deleted the file: the user's version was put back for the agent. For `Unplaced`
/// files the path is not compared (the user may have it under another path); one from the user's
/// branch is settled when that branch no longer holds its blob anywhere. Markers and `BothRenamed`
/// are never settled by path comparison.
pub(crate) fn settled_with_branch(repo: &Path, relay_rev: &str, conflict: &OpenConflict) -> bool {
    if conflict.kind == ConflictKind::Markers {
        return false;
    }
    let branch_ref = format!("refs/heads/{}", conflict.branch);
    if git_ok_no_optional_locks(
        repo,
        &["merge-base", "--is-ancestor", relay_rev, &branch_ref],
    )
    .is_some()
    {
        return true;
    }
    if conflict.kind == ConflictKind::Unplaced {
        if !conflict.from_theirs {
            return false;
        }
        let Some(oid) = conflict.left.as_deref() else {
            return false;
        };
        return tree_has_oid(repo, &branch_ref, oid) == Some(false);
    }
    if conflict.kind == ConflictKind::DeletedHere || conflict.kind == ConflictKind::BothRenamed {
        return false;
    }
    let Some(user_state) = path_oid_state(repo, &branch_ref, &conflict.path) else {
        return false;
    };
    let Some(relay_state) = path_oid_state(repo, relay_rev, &conflict.path) else {
        return false;
    };
    user_state == relay_state
}

pub(crate) fn conflict_still_open(repo: &Path, rev: &str, conflict: &OpenConflict) -> bool {
    match conflict.kind {
        ConflictKind::Markers => ref_marker_count(repo, rev, &conflict.path) > conflict.own_markers,
        ConflictKind::Unplaced if conflict.missing => false,
        ConflictKind::BothChanged
        | ConflictKind::DeletedThere
        | ConflictKind::DeletedHere
        | ConflictKind::Unplaced => match path_oid_state(repo, rev, &conflict.path) {
            Some(current) => current == conflict.left,
            None => true,
        },
        ConflictKind::BothRenamed => refresh_both_renamed(repo, rev, conflict).is_some(),
    }
}

pub(crate) fn filter_open_conflicts(
    repo: &Path,
    rev: &str,
    conflicts: &[OpenConflict],
) -> Vec<OpenConflict> {
    conflicts
        .iter()
        .filter_map(|c| {
            if c.kind == ConflictKind::BothRenamed {
                refresh_both_renamed(repo, rev, c)
            } else {
                conflict_still_open(repo, rev, c).then(|| c.clone())
            }
        })
        .collect()
}

/// Like [`filter_open_conflicts`], but also keeps missing `Unplaced` files from the user's
/// branch (marking them `missing`) so their caution survives resumes until settled.
pub(crate) fn keep_open_conflicts(
    repo: &Path,
    rev: &str,
    conflicts: &[OpenConflict],
) -> Vec<OpenConflict> {
    conflicts
        .iter()
        .filter_map(|c| {
            if c.kind == ConflictKind::BothRenamed {
                refresh_both_renamed(repo, rev, c)
            } else if conflict_still_open(repo, rev, c) {
                Some(c.clone())
            } else if new_file_missing(repo, rev, c) {
                let mut c = c.clone();
                c.missing = true;
                Some(c)
            } else {
                None
            }
        })
        .collect()
}

fn git_merge_cmd(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.current_dir(dir)
        .stdin(Stdio::null())
        .env("GIT_EDITOR", "true")
        .env("GIT_SEQUENCE_EDITOR", "true")
        .args([
            "-c",
            "user.name=pipishrimp-relay",
            "-c",
            "user.email=relay@localhost",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.editor=true",
            "-c",
            "core.quotepath=false",
            "-c",
            "merge.autoStash=false",
            "-c",
            "merge.verifySignatures=false",
            "-c",
            "rerere.enabled=false",
        ]);
    c
}

fn failure_reason(o: &Outcome, secs: u64) -> String {
    if o.timed_out || o.stalled {
        return format!("timed out after {secs}s");
    }
    let out = o.output();
    let trimmed = out.trim();
    if trimmed.is_empty() {
        format!("git exited with {:?}", o.exit)
    } else {
        tail(trimmed, 300).replace('\n', "; ")
    }
}

fn unmerged_paths(wt_path: &Path) -> Option<Vec<String>> {
    let out = git_ok_no_optional_locks(
        wt_path,
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "--name-only",
            "--diff-filter=U",
            "-z",
        ],
    )?;
    let set: BTreeSet<String> = out
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    Some(set.into_iter().collect())
}

/// Object id recorded for each stage of an unmerged path.
#[derive(Clone, Debug, Default)]
struct UnmergedSides {
    base: Option<String>,
    ours: Option<String>,
    theirs: Option<String>,
}

/// The unmerged paths (with stage 1/2/3 object ids), and whether one of them is a submodule.
fn unmerged_info(wt_path: &Path) -> Option<(BTreeMap<String, UnmergedSides>, bool)> {
    let out = git_ok_no_optional_locks(
        wt_path,
        &["-c", "core.quotepath=false", "ls-files", "--unmerged", "-z"],
    )?;
    let mut stages: BTreeMap<String, UnmergedSides> = BTreeMap::new();
    let mut has_gitlink = false;
    for entry in out.split('\0') {
        if entry.is_empty() {
            continue;
        }
        if entry.starts_with("160000 ") {
            has_gitlink = true;
        }
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        let mut parts = meta.split_whitespace();
        let _mode = parts.next();
        let oid = parts.next().filter(|s| is_hex_sha(s)).map(str::to_string);
        let stage = parts.next();
        let sides = stages.entry(path.to_string()).or_default();
        match stage {
            Some("1") => sides.base = oid,
            Some("2") => sides.ours = oid,
            Some("3") => sides.theirs = oid,
            _ => {}
        }
    }
    Some((stages, has_gitlink))
}

/// Detect rename/rename conflicts from `ls-files --unmerged`: `orig` (stage 1 only),
/// `ours_name` (stage 2 only), `theirs_name` (stage 3 only), with the same blob in stages 2 and 3.
fn find_both_renamed(
    stages: &BTreeMap<String, UnmergedSides>,
) -> (Vec<(String, String, String)>, HashSet<String>) {
    let mut base_only: Vec<(&str, &str)> = Vec::new();
    let mut ours_only: Vec<(&str, &str)> = Vec::new();
    let mut theirs_only: Vec<(&str, &str)> = Vec::new();
    for (path, s) in stages {
        match (s.base.as_deref(), s.ours.as_deref(), s.theirs.as_deref()) {
            (Some(b), None, None) => base_only.push((path.as_str(), b)),
            (None, Some(o), None) => ours_only.push((path.as_str(), o)),
            (None, None, Some(t)) => theirs_only.push((path.as_str(), t)),
            _ => {}
        }
    }
    if base_only.is_empty() {
        return (Vec::new(), HashSet::new());
    }
    let mut used_base = HashSet::new();
    let mut used_ours = HashSet::new();
    let mut used_theirs = HashSet::new();
    let mut out = Vec::new();
    let mut renamed_names = HashSet::new();
    // Unmodified rename/rename: all three stages carry the same blob.
    for (bi, &(orig, boid)) in base_only.iter().enumerate() {
        let Some(oi) = ours_only
            .iter()
            .enumerate()
            .find(|(i, &(_, ooid))| !used_ours.contains(i) && ooid == boid)
            .map(|(i, _)| i)
        else {
            continue;
        };
        let Some(ti) = theirs_only
            .iter()
            .enumerate()
            .find(|(i, &(_, toid))| !used_theirs.contains(i) && toid == boid)
            .map(|(i, _)| i)
        else {
            continue;
        };
        used_base.insert(bi);
        used_ours.insert(oi);
        used_theirs.insert(ti);
        let ours_name = ours_only[oi].0.to_string();
        let theirs_name = theirs_only[ti].0.to_string();
        renamed_names.insert(ours_name.clone());
        renamed_names.insert(theirs_name.clone());
        out.push((orig.to_string(), ours_name, theirs_name));
    }
    // Edited rename/rename: stages 2 and 3 share the merged blob (which differs from stage 1).
    let mut remaining_pairs = Vec::new();
    for (oi, &(_, ooid)) in ours_only.iter().enumerate() {
        if used_ours.contains(&oi) {
            continue;
        }
        if let Some(ti) = theirs_only
            .iter()
            .enumerate()
            .find(|(i, &(_, toid))| !used_theirs.contains(i) && toid == ooid)
            .map(|(i, _)| i)
        {
            used_ours.insert(oi);
            used_theirs.insert(ti);
            remaining_pairs.push((oi, ti));
        }
    }
    let remaining_bases: Vec<usize> = (0..base_only.len())
        .filter(|i| !used_base.contains(i))
        .collect();
    if remaining_bases.len() == remaining_pairs.len() {
        for (bi, (oi, ti)) in remaining_bases.into_iter().zip(remaining_pairs) {
            let orig = base_only[bi].0.to_string();
            let ours_name = ours_only[oi].0.to_string();
            let theirs_name = theirs_only[ti].0.to_string();
            renamed_names.insert(ours_name.clone());
            renamed_names.insert(theirs_name.clone());
            out.push((orig, ours_name, theirs_name));
        }
    }
    (out, renamed_names)
}

fn classify_conflict(
    wt_path: &Path,
    path: &str,
    sides: &UnmergedSides,
    own_markers: usize,
) -> Option<ConflictKind> {
    if file_marker_count(wt_path, path) > own_markers {
        return Some(ConflictKind::Markers);
    }
    match (
        sides.base.is_some(),
        sides.ours.is_some(),
        sides.theirs.is_some(),
    ) {
        (_, true, true) => Some(ConflictKind::BothChanged),
        (true, true, false) => Some(ConflictKind::DeletedThere),
        (true, false, true) => Some(ConflictKind::DeletedHere),
        (false, true, false) | (false, false, true) => Some(ConflictKind::Unplaced),
        (_, false, false) => None,
    }
}

fn stage_merge_paths(wt_path: &Path, conflicts: &[String]) -> Result<(), String> {
    let mut add_u = git_merge_cmd(wt_path);
    add_u.args(["add", "-u"]).args(sparse_flag(wt_path));
    let ao = run_limited(add_u, Duration::from_secs(300), None)
        .map_err(|e| format!("could not stage merged files: {e}"))?;
    if ao.exit != Some(0) || ao.timed_out || ao.stalled {
        return Err(failure_reason(&ao, 300));
    }
    let mut existing: Vec<&str> = Vec::new();
    let mut missing: Vec<&str> = Vec::new();
    for p in conflicts {
        match std::fs::symlink_metadata(wt_path.join(p)) {
            Ok(meta) if !meta.is_dir() => existing.push(p.as_str()),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing.push(p.as_str()),
            Err(_) => {}
        }
    }
    for chunk in existing.chunks(100) {
        let mut add = git_merge_cmd(wt_path);
        add.args(["--literal-pathspecs", "add"])
            .args(sparse_flag(wt_path))
            .arg("--")
            .args(chunk);
        let o = run_limited(add, Duration::from_secs(300), None)
            .map_err(|e| format!("could not stage conflicted files: {e}"))?;
        if o.exit != Some(0) || o.timed_out || o.stalled {
            return Err(failure_reason(&o, 300));
        }
    }
    for chunk in missing.chunks(100) {
        let mut rm = git_merge_cmd(wt_path);
        rm.args([
            "--literal-pathspecs",
            "rm",
            "--cached",
            "--ignore-unmatch",
            "-f",
            "--",
        ])
        .args(chunk);
        let o = run_limited(rm, Duration::from_secs(300), None)
            .map_err(|e| format!("could not stage deleted conflicted files: {e}"))?;
        if o.exit != Some(0) || o.timed_out || o.stalled {
            return Err(failure_reason(&o, 300));
        }
    }
    Ok(())
}

fn abort_and_restore(wt_path: &Path, start_commit: &str) {
    let mut abort = git_merge_cmd(wt_path);
    abort.args(["merge", "--abort"]);
    let _ = run_limited(abort, Duration::from_secs(60), None);

    let merge_head =
        git_ok_no_optional_locks(wt_path, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"])
            .is_some();
    let head =
        git_ok_no_optional_locks(wt_path, &["rev-parse", "HEAD"]).map(|s| s.trim().to_string());
    let clean = git_ok_no_optional_locks(
        wt_path,
        &[
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ],
    )
    .is_some_and(|s| s.is_empty());

    if merge_head || head.as_deref() != Some(start_commit) || !clean {
        let mut reset = git_merge_cmd(wt_path);
        reset.args(["reset", "--hard", start_commit]);
        let _ = run_limited(reset, Duration::from_secs(60), None);
        let mut clean_cmd = git_merge_cmd(wt_path);
        clean_cmd.args(["clean", "-fd"]);
        let _ = run_limited(clean_cmd, Duration::from_secs(60), None);
    }
}

/// True when `refs/heads/<branch>` exists in `repo`.
pub(crate) fn branch_exists(repo: &Path, branch: &str) -> bool {
    let branch_ref = format!("refs/heads/{branch}");
    git_ok_no_optional_locks(repo, &["rev-parse", "--verify", "--quiet", &branch_ref]).is_some()
}

fn is_builtin_merge_attr(val: &str) -> bool {
    val.is_empty()
        || matches!(
            val,
            "unspecified" | "set" | "unset" | "text" | "binary" | "union"
        )
}

/// Detect clean-merge cases where the user's branch change did not land in `merge_sha`:
/// (a) a path with a custom `merge=<driver>` attribute where relay's blob won over the user's,
/// (b) a path deleted by a commit in `<mb>..<target>` that is absent on `target` but present in
///     `merge_sha` with relay's blob.
fn clean_merge_open_conflicts(
    wt_path: &Path,
    start_commit: &str,
    target: &str,
    merge_sha: &str,
    label: &str,
) -> Vec<OpenConflict> {
    let Some(mb) = git_ok_no_optional_locks(wt_path, &["merge-base", start_commit, target])
        .map(|s| s.trim().to_string())
        .filter(|s| is_hex_sha(s))
    else {
        return Vec::new();
    };
    let mut found: Vec<OpenConflict> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();

    if let Some(out) = git_ok_no_optional_locks(
        wt_path,
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "--no-renames",
            "--name-only",
            "-z",
            &mb,
            target,
        ],
    ) {
        let changed: Vec<&str> = out.split('\0').filter(|p| !p.is_empty()).collect();
        for chunk in changed.chunks(100) {
            let mut args = vec!["check-attr", "-z", "merge", "--"];
            args.extend_from_slice(chunk);
            let Some(attr_out) = git_ok_no_optional_locks(wt_path, &args) else {
                continue;
            };
            let mut parts = attr_out.split('\0');
            while let (Some(path), Some(_attr), Some(val)) =
                (parts.next(), parts.next(), parts.next())
            {
                if path.is_empty() || is_builtin_merge_attr(val) {
                    continue;
                }
                let relay_oid = path_oid_state(wt_path, start_commit, path);
                let user_oid = path_oid_state(wt_path, target, path);
                let merged_oid = path_oid_state(wt_path, merge_sha, path);
                if let (Some(Some(r)), Some(Some(u)), Some(Some(m))) =
                    (relay_oid, user_oid, merged_oid)
                {
                    if m == r && r != u && seen.insert(path.to_string()) {
                        found.push(OpenConflict {
                            path: path.to_string(),
                            kind: ConflictKind::BothChanged,
                            branch: label.to_string(),
                            left: Some(m),
                            own_markers: 0,
                            from_theirs: false,
                            missing: false,
                            merge: Some(merge_sha.to_string()),
                            names: Vec::new(),
                        });
                    }
                }
            }
        }
    }

    let range = format!("{mb}..{target}");
    if let Some(out) = git_ok_no_optional_locks(
        wt_path,
        &[
            "-c",
            "core.quotepath=false",
            "log",
            "--diff-filter=D",
            "--name-only",
            "--format=",
            "-z",
            &range,
        ],
    ) {
        let deleted: BTreeSet<&str> = out.split('\0').filter(|p| !p.is_empty()).collect();
        for path in deleted {
            if seen.contains(path) || path_oid_state(wt_path, target, path) != Some(None) {
                continue;
            }
            let relay_oid = path_oid_state(wt_path, start_commit, path);
            let merged_oid = path_oid_state(wt_path, merge_sha, path);
            if let (Some(Some(r)), Some(Some(m))) = (relay_oid, merged_oid) {
                if m == r && seen.insert(path.to_string()) {
                    found.push(OpenConflict {
                        path: path.to_string(),
                        kind: ConflictKind::DeletedThere,
                        branch: label.to_string(),
                        left: Some(m),
                        own_markers: 0,
                        from_theirs: false,
                        missing: false,
                        merge: Some(merge_sha.to_string()),
                        names: Vec::new(),
                    });
                }
            }
        }
    }

    found
}

/// A relay stage commit's changed paths and new blob ids (`None` for deletions).
struct RelayCommit {
    entries: Vec<(String, Option<String>)>,
}

fn non_zero_oid(oid: &str) -> Option<String> {
    (is_hex_sha(oid) && !oid.bytes().all(|b| b == b'0')).then(|| oid.to_string())
}

/// Parse `git ... --no-renames --raw --no-abbrev -z` output into `(path, new_blob)`.
/// Deleted entries have `None` as their blob id.
fn parse_raw_no_renames_z(out: &str) -> Vec<(String, Option<String>)> {
    let mut pairs = Vec::new();
    let mut iter = out.split('\0');
    while let Some(meta) = iter.next() {
        let Some(meta) = meta.trim_start_matches('\n').strip_prefix(':') else {
            continue;
        };
        let Some(path) = iter.next() else {
            break;
        };
        if path.is_empty() {
            continue;
        }
        let mut parts = meta.split_whitespace();
        let _old_mode = parts.next();
        let _new_mode = parts.next();
        let _old_oid = parts.next();
        let Some(new_oid) = parts.next() else {
            continue;
        };
        let Some(status) = parts.next() else {
            continue;
        };
        let new_blob = if status.starts_with('D') {
            None
        } else {
            non_zero_oid(new_oid)
        };
        pairs.push((path.to_string(), new_blob));
    }
    pairs
}

/// Non-merge commits in `origin_base..start_commit` whose subject starts with `relay stage `.
fn relay_stage_commits(wt_path: &Path, origin_base: &str, start_commit: &str) -> Vec<RelayCommit> {
    let range = format!("{origin_base}..{start_commit}");
    let Some(list) = git_ok_no_optional_locks(
        wt_path,
        &["log", "--no-merges", "--format=%H%x00%s", &range],
    ) else {
        return Vec::new();
    };
    let mut commits = Vec::new();
    for line in list.lines() {
        let Some((hash, subject)) = line.split_once('\0') else {
            continue;
        };
        let hash = hash.trim();
        if !is_hex_sha(hash) || !subject.starts_with("relay stage ") {
            continue;
        }
        let Some(raw) = git_ok_no_optional_locks(
            wt_path,
            &[
                "-c",
                "core.quotepath=false",
                "diff-tree",
                "--root",
                "--no-commit-id",
                "--no-renames",
                "--raw",
                "--no-abbrev",
                "-r",
                "-z",
                hash,
            ],
        ) else {
            continue;
        };
        let entries = parse_raw_no_renames_z(&raw);
        if !entries.is_empty() {
            commits.push(RelayCommit { entries });
        }
    }
    commits
}

/// All `(path, new_blob)` pairs introduced by any commit in `from..to` (merges expanded with `-m`).
fn collect_commit_pairs(wt_path: &Path, from: &str, to: &str) -> HashSet<(String, Option<String>)> {
    let range = format!("{from}..{to}");
    let Some(out) = git_ok_no_optional_locks(
        wt_path,
        &[
            "-c",
            "core.quotepath=false",
            "log",
            "-m",
            "--no-renames",
            "--raw",
            "--no-abbrev",
            "--format=",
            "-z",
            &range,
        ],
    ) else {
        return HashSet::new();
    };
    parse_raw_no_renames_z(&out).into_iter().collect()
}

/// Map `path -> oid` for all entries in `rev`'s tree.
fn tree_entries(repo: &Path, rev: &str) -> Option<HashMap<String, String>> {
    let out = git_ok_no_optional_locks(
        repo,
        &["-c", "core.quotepath=false", "ls-tree", "-r", "-z", rev],
    )?;
    let mut map = HashMap::new();
    for entry in out.split('\0') {
        if entry.is_empty() {
            continue;
        }
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        let mut parts = meta.split(' ');
        let _mode = parts.next();
        let _kind = parts.next();
        if let Some(oid) = parts.next().filter(|s| is_hex_sha(s)) {
            map.insert(path.to_string(), oid.to_string());
        }
    }
    Some(map)
}

/// For a clean merge with `target`, detect relay paths that the user had previously taken via a
/// squash/amend merge:
/// - `restore`: `(path, t_present)` where the user took `(path, S blob)` and then undid it;
///   set `path` to its state in `target` before committing the merge.
/// - `omitted`: paths where the user took another path of the same relay commit (matching `S`)
///   without taking this path; leave the merge tree as-is and report as `DeletedThere`.
fn squash_adjustments(
    wt_path: &Path,
    start_commit: &str,
    target: &str,
    relay_commits: &[RelayCommit],
) -> (Vec<(String, bool)>, Vec<String>) {
    if relay_commits.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let Some(mb) = git_ok_no_optional_locks(wt_path, &["merge-base", start_commit, target])
        .map(|s| s.trim().to_string())
        .filter(|s| is_hex_sha(s))
    else {
        return (Vec::new(), Vec::new());
    };
    let collected = collect_commit_pairs(wt_path, &mb, target);
    if collected.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut relay_paths: BTreeSet<String> = BTreeSet::new();
    for c in relay_commits {
        for (p, _) in &c.entries {
            relay_paths.insert(p.clone());
        }
    }
    let mut s_states: HashMap<String, Option<String>> = HashMap::new();
    for p in &relay_paths {
        if let Some(st) = path_oid_state(wt_path, start_commit, p) {
            s_states.insert(p.clone(), st);
        }
    }
    let mut restore = Vec::new();
    let mut omitted = Vec::new();
    for path in &relay_paths {
        let (Some(b_state), Some(s_state), Some(t_state)) = (
            path_oid_state(wt_path, &mb, path),
            s_states.get(path),
            path_oid_state(wt_path, target, path),
        ) else {
            continue;
        };
        if *s_state == b_state || t_state != b_state {
            continue;
        }
        if collected.contains(&(path.clone(), s_state.clone())) {
            restore.push((path.clone(), t_state.is_some()));
            continue;
        }
        let commit_partially_taken = relay_commits.iter().any(|c| {
            let has_this = c.entries.iter().any(|(ep, eb)| ep == path && eb == s_state);
            if !has_this {
                return false;
            }
            c.entries.iter().any(|(other_p, other_b)| {
                other_p != path
                    && s_states.get(other_p) == Some(other_b)
                    && collected.contains(&(other_p.clone(), other_b.clone()))
            })
        });
        if commit_partially_taken {
            omitted.push(path.clone());
        }
    }
    (restore, omitted)
}

/// Set `path` in both the index and the worktree to its state in `target`.
fn apply_target_state(
    wt_path: &Path,
    target: &str,
    path: &str,
    present: bool,
) -> Result<(), String> {
    let mut cmd = git_merge_cmd(wt_path);
    if present {
        cmd.args(["--literal-pathspecs", "checkout", target, "--", path]);
    } else {
        cmd.args([
            "--literal-pathspecs",
            "rm",
            "-f",
            "--ignore-unmatch",
            "--",
            path,
        ]);
    }
    let o = run_limited(cmd, Duration::from_secs(60), None)
        .map_err(|e| format!("could not align {path} with user branch: {e}"))?;
    if o.exit != Some(0) || o.timed_out || o.stalled {
        return Err(failure_reason(&o, 60));
    }
    Ok(())
}

/// Relay paths (from `relay_commits`) whose state in `start_commit` differs from `origin_base`
/// and whose state in `result_commit` equals `origin_base`. A file absent in `result_commit`
/// whose `start_commit` blob appears at another path in `target` that `origin_base` lacks was
/// moved by the user and is not reported as undone.
fn undone_files(
    wt_path: &Path,
    origin_base: &str,
    start_commit: &str,
    target: &str,
    result_commit: &str,
    relay_paths: &BTreeSet<String>,
) -> Vec<String> {
    if relay_paths.is_empty() {
        return Vec::new();
    }
    let mut trees: Option<(HashMap<String, String>, HashMap<String, String>)> = None;
    let mut undone = Vec::new();
    for path in relay_paths {
        let origin_state = path_oid_state(wt_path, origin_base, path);
        let relay_state = path_oid_state(wt_path, start_commit, path);
        let result_state = path_oid_state(wt_path, result_commit, path);
        let (Some(o), Some(r), Some(g)) = (origin_state, relay_state, result_state) else {
            continue;
        };
        if g != o || r == o {
            continue;
        }
        if let (None, Some(r_oid)) = (&g, r.as_deref()) {
            if trees.is_none() {
                if let (Some(o_tree), Some(t_tree)) = (
                    tree_entries(wt_path, origin_base),
                    tree_entries(wt_path, target),
                ) {
                    trees = Some((o_tree, t_tree));
                }
            }
            if let Some((o_tree, t_tree)) = &trees {
                let moved = t_tree
                    .iter()
                    .any(|(p, oid)| p != path && oid == r_oid && !o_tree.contains_key(p));
                if moved {
                    continue;
                }
            }
        }
        undone.push(path.clone());
    }
    undone
}

/// Bring commits that `refs/heads/<started_on>` has and `start_commit` lacks into the fresh
/// relay worktree only, leaving the user's checkout, index and branches untouched.
#[cfg(test)]
pub(crate) fn bring_in_branch(
    wt_path: &Path,
    start_commit: &str,
    started_on: &str,
) -> BringInResult {
    bring_in_branch_from(wt_path, start_commit, started_on, None)
}

/// Like [`bring_in_branch`], also checking `origin_base` for reverted relay work on a
/// fast-forward bring-in.
pub(crate) fn bring_in_branch_from(
    wt_path: &Path,
    start_commit: &str,
    started_on: &str,
    origin_base: Option<&str>,
) -> BringInResult {
    let branch_ref = format!("refs/heads/{started_on}");
    bring_in_target(wt_path, start_commit, &branch_ref, started_on, origin_base)
}

/// Bring commits from a detached commit SHA into the fresh relay worktree.
pub(crate) fn bring_in_commit(
    wt_path: &Path,
    start_commit: &str,
    commit: &str,
    label: &str,
    origin_base: Option<&str>,
) -> BringInResult {
    bring_in_target(wt_path, start_commit, commit, label, origin_base)
}

fn bring_in_target(
    wt_path: &Path,
    start_commit: &str,
    target_ref: &str,
    label: &str,
    origin_base: Option<&str>,
) -> BringInResult {
    let Some(target) = git_ok(wt_path, &["rev-parse", "--verify", "--quiet", target_ref])
        .map(|s| s.trim().to_string())
        .filter(|s| is_hex_sha(s))
    else {
        return BringInResult::Nothing;
    };
    if git_ok(
        wt_path,
        &["merge-base", "--is-ancestor", &target, start_commit],
    )
    .is_some()
    {
        return BringInResult::Nothing;
    }
    let commits = git_ok(
        wt_path,
        &["rev-list", "--count", &format!("{start_commit}..{target}")],
    )
    .and_then(|s| s.trim().parse::<u64>().ok())
    .unwrap_or(0);
    let relay_commits = origin_base
        .map(|ob| relay_stage_commits(wt_path, ob, start_commit))
        .unwrap_or_default();
    let relay_paths: BTreeSet<String> = relay_commits
        .iter()
        .flat_map(|c| c.entries.iter().map(|(p, _)| p.clone()))
        .collect();
    // When start_commit is contained in T, simply start from T.
    if git_ok(
        wt_path,
        &["merge-base", "--is-ancestor", start_commit, &target],
    )
    .is_some()
    {
        let mut reset = git_merge_cmd(wt_path);
        reset.args(["reset", "--hard", &target]);
        let o = match run_limited(reset, Duration::from_secs(60), None) {
            Ok(o) => o,
            Err(e) => {
                abort_and_restore(wt_path, start_commit);
                return BringInResult::Failed {
                    branch: label.to_string(),
                    reason: format!("could not update worktree: {e}"),
                };
            }
        };
        if o.exit != Some(0) || o.timed_out || o.stalled {
            let reason = failure_reason(&o, 60);
            abort_and_restore(wt_path, start_commit);
            return BringInResult::Failed {
                branch: label.to_string(),
                reason,
            };
        }
        let undone = origin_base
            .map(|ob| undone_files(wt_path, ob, start_commit, &target, &target, &relay_paths))
            .unwrap_or_default();
        return BringInResult::Done(BroughtIn {
            branch: label.to_string(),
            commit: target.clone(),
            commits,
            conflicts: Vec::new(),
            open_conflicts: Vec::new(),
            start_commit: target,
            undone,
        });
    }
    let mut merge = git_merge_cmd(wt_path);
    merge.args(["merge", "--no-commit", "--no-ff", "--no-edit", &target]);
    let o = match run_limited(merge, Duration::from_secs(120), None) {
        Ok(o) => o,
        Err(e) => {
            abort_and_restore(wt_path, start_commit);
            return BringInResult::Failed {
                branch: label.to_string(),
                reason: format!("could not run git merge: {e}"),
            };
        }
    };
    if o.timed_out || o.stalled {
        let reason = failure_reason(&o, 120);
        abort_and_restore(wt_path, start_commit);
        return BringInResult::Failed {
            branch: label.to_string(),
            reason,
        };
    }
    let (conflicts, classified) = if o.exit == Some(0) {
        (Vec::new(), Vec::new())
    } else {
        let has_merge_head =
            git_ok_no_optional_locks(wt_path, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"])
                .is_some();
        if !has_merge_head {
            let reason = failure_reason(&o, 120);
            abort_and_restore(wt_path, start_commit);
            return BringInResult::Failed {
                branch: label.to_string(),
                reason,
            };
        }
        let conflicts = unmerged_paths(wt_path).unwrap_or_default();
        if conflicts.is_empty() {
            let reason = failure_reason(&o, 120);
            abort_and_restore(wt_path, start_commit);
            return BringInResult::Failed {
                branch: label.to_string(),
                reason,
            };
        }
        let (stages, has_gitlink) = unmerged_info(wt_path).unwrap_or_default();
        if has_gitlink {
            abort_and_restore(wt_path, start_commit);
            return BringInResult::Failed {
                branch: label.to_string(),
                reason: "submodule conflict".to_string(),
            };
        }
        let (both_renamed, renamed_names) = find_both_renamed(&stages);
        let mut classified: Vec<(String, ConflictKind, usize, bool, Vec<String>)> = both_renamed
            .into_iter()
            .map(|(orig, ours_name, theirs_name)| {
                (
                    orig,
                    ConflictKind::BothRenamed,
                    0,
                    false,
                    vec![ours_name, theirs_name],
                )
            })
            .collect();
        classified.extend(conflicts.iter().filter_map(|p| {
            let sides = stages.get(p).cloned().unwrap_or_default();
            let own_markers = [
                (start_commit, sides.ours.as_deref()),
                (target.as_str(), sides.theirs.as_deref()),
            ]
            .into_iter()
            .filter_map(|(side, oid)| Some(own_marker_count(wt_path, side, p, oid?)))
            .max()
            .unwrap_or(0);
            let kind = classify_conflict(wt_path, p, &sides, own_markers)?;
            if renamed_names.contains(p) && kind != ConflictKind::Markers {
                return None;
            }
            let from_theirs =
                kind == ConflictKind::Unplaced && sides.theirs.is_some() && sides.ours.is_none();
            Some((p.clone(), kind, own_markers, from_theirs, Vec::new()))
        }));
        if let Err(reason) = stage_merge_paths(wt_path, &conflicts) {
            abort_and_restore(wt_path, start_commit);
            return BringInResult::Failed {
                branch: label.to_string(),
                reason,
            };
        }
        if unmerged_paths(wt_path).is_some_and(|v| !v.is_empty()) {
            abort_and_restore(wt_path, start_commit);
            return BringInResult::Failed {
                branch: label.to_string(),
                reason: "unmerged entries remained after staging".to_string(),
            };
        }
        (conflicts, classified)
    };
    let omitted_from_squash = if conflicts.is_empty() {
        let (restore, omitted) = squash_adjustments(wt_path, start_commit, &target, &relay_commits);
        for (path, present) in &restore {
            if let Err(reason) = apply_target_state(wt_path, &target, path, *present) {
                abort_and_restore(wt_path, start_commit);
                return BringInResult::Failed {
                    branch: label.to_string(),
                    reason,
                };
            }
        }
        omitted
    } else {
        Vec::new()
    };
    let msg = if conflicts.is_empty() {
        format!("relay: bring in {commits} new commit(s) of {label}")
    } else {
        format!("relay: bring in {commits} new commit(s) of {label} (conflicts left for agent)")
    };
    let mut commit = git_merge_cmd(wt_path);
    commit.args(["commit", "--no-edit", "--no-verify", "-m", &msg]);
    let co = match run_limited(commit, Duration::from_secs(60), None) {
        Ok(co) => co,
        Err(e) => {
            abort_and_restore(wt_path, start_commit);
            return BringInResult::Failed {
                branch: label.to_string(),
                reason: format!("could not commit merge: {e}"),
            };
        }
    };
    if co.exit != Some(0) || co.timed_out || co.stalled {
        let reason = failure_reason(&co, 60);
        abort_and_restore(wt_path, start_commit);
        return BringInResult::Failed {
            branch: label.to_string(),
            reason,
        };
    }
    let Some(merge_sha) = git_ok(wt_path, &["rev-parse", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|s| is_hex_sha(s))
    else {
        abort_and_restore(wt_path, start_commit);
        return BringInResult::Failed {
            branch: label.to_string(),
            reason: "could not read merge commit hash".to_string(),
        };
    };
    let mut open_conflicts: Vec<OpenConflict> = classified
        .into_iter()
        .map(|(path, kind, own_markers, from_theirs, names)| {
            let left = path_oid_state(wt_path, &merge_sha, &path).flatten();
            let own_markers = if kind == ConflictKind::Markers {
                own_markers
            } else {
                0
            };
            OpenConflict {
                path,
                kind,
                branch: label.to_string(),
                left,
                own_markers,
                from_theirs,
                missing: false,
                merge: Some(merge_sha.clone()),
                names,
            }
        })
        .collect();
    if conflicts.is_empty() {
        for path in omitted_from_squash {
            let left = path_oid_state(wt_path, &merge_sha, &path).flatten();
            open_conflicts.push(OpenConflict {
                path,
                kind: ConflictKind::DeletedThere,
                branch: label.to_string(),
                left,
                own_markers: 0,
                from_theirs: false,
                missing: false,
                merge: Some(merge_sha.clone()),
                names: Vec::new(),
            });
        }
        for c in clean_merge_open_conflicts(wt_path, start_commit, &target, &merge_sha, label) {
            if !open_conflicts
                .iter()
                .any(|existing| existing.path == c.path && existing.kind == c.kind)
            {
                open_conflicts.push(c);
            }
        }
    }
    let undone = origin_base
        .map(|ob| undone_files(wt_path, ob, start_commit, &target, &merge_sha, &relay_paths))
        .unwrap_or_default();
    BringInResult::Done(BroughtIn {
        branch: label.to_string(),
        commit: target,
        commits,
        conflicts,
        open_conflicts,
        start_commit: merge_sha,
        undone,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_detection_accepts_seven_or_more_angle_brackets_and_one_sided_conflicts() {
        assert_eq!(count_conflict_markers(b"<<<<<<< HEAD\n"), 1);
        assert_eq!(count_conflict_markers(b"<<<<<<<< HEAD\n"), 1);
        assert_eq!(count_conflict_markers(b">>>>>>>> main\n"), 1);
        assert_eq!(count_conflict_markers(b"<<<<<<<<<<< ours\n"), 1);
        assert_eq!(count_conflict_markers(b"<<<<<< HEAD\n"), 0);
        assert_eq!(count_conflict_markers(b"<<<<<<<HEAD\n"), 0);
        assert_eq!(count_conflict_markers(b"<<<<<<<\n"), 0);
        assert_eq!(count_conflict_markers(b"=======\n"), 0);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("one.txt");
        std::fs::write(&path, "<<<<<<<< ours\nx\n>>>>>>>> theirs\n").unwrap();
        let one_sided = UnmergedSides {
            base: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
            ours: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into()),
            theirs: None,
        };
        assert_eq!(
            classify_conflict(dir.path(), "one.txt", &one_sided, 0),
            Some(ConflictKind::Markers)
        );
        assert_eq!(
            classify_conflict(dir.path(), "one.txt", &one_sided, 2),
            Some(ConflictKind::DeletedThere)
        );
        let new_one_sided = UnmergedSides {
            base: None,
            ours: None,
            theirs: Some("cccccccccccccccccccccccccccccccccccccccc".into()),
        };
        assert_eq!(
            classify_conflict(dir.path(), "one.txt", &new_one_sided, 2),
            Some(ConflictKind::Unplaced)
        );
    }

    #[test]
    fn a_conflict_is_settled_by_a_merge_or_equal_files_but_not_by_a_version_put_back() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["checkout", "-qb", "relay/x"]);
        std::fs::write(repo.join("b.txt"), "relay\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "relay"]);

        let conflict = |kind: ConflictKind| OpenConflict {
            path: "a.txt".into(),
            kind,
            branch: "main".into(),
            left: None,
            own_markers: 0,
            from_theirs: false,
            missing: false,
            merge: None,
            names: Vec::new(),
        };
        // `a.txt` is the same on both branches, `main` does not have relay's commit.
        let settled = |kind| settled_with_branch(repo, "relay/x", &conflict(kind));
        assert!(settled(ConflictKind::BothChanged));
        assert!(!settled(ConflictKind::DeletedHere));
        assert!(!settled(ConflictKind::Markers));

        git(&["checkout", "-q", "main"]);
        git(&["merge", "-q", "--no-edit", "relay/x"]);
        assert!(settled(ConflictKind::DeletedHere));
        assert!(!settled(ConflictKind::Markers));
    }

    #[test]
    fn markers_git_wrote_into_a_file_both_sides_renamed_are_not_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git").current_dir(repo).args(args).output();
            let out = out.unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@example.com"]);
        let text = |word: &str| {
            let lines: Vec<String> = (1..=40)
                .map(|n| {
                    if n == 15 {
                        word.to_string()
                    } else {
                        n.to_string()
                    }
                })
                .collect();
            lines.join("\n") + "\n"
        };
        std::fs::write(repo.join("f.txt"), text("base")).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        for (branch, name, word) in [("main", "c.txt", "user"), ("relay/x", "b.txt", "relay")] {
            if branch != "main" {
                git(&["checkout", "-qb", branch, "main~1"]);
            }
            git(&["mv", "f.txt", name]);
            std::fs::write(repo.join(name), text(word)).unwrap();
            git(&["commit", "-qam", branch]);
        }
        let start = git(&["rev-parse", "HEAD"]);
        let BringInResult::Done(b) = bring_in_branch(repo, &start, "main") else {
            panic!("the branch was not brought in");
        };
        let marked = b.open_conflicts.iter().find(|c| c.path == "b.txt").unwrap();
        assert_eq!(marked.kind, ConflictKind::Markers);
        assert_eq!(marked.own_markers, 0);
        let renamed = b.open_conflicts.iter().find(|c| c.path == "f.txt").unwrap();
        assert_eq!(renamed.kind, ConflictKind::BothRenamed);
        assert_eq!(
            renamed.names,
            vec!["b.txt".to_string(), "c.txt".to_string()]
        );
    }

    #[test]
    fn unplaced_file_is_not_settled_by_path_equality_when_user_moved_it() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("moved.txt"), "user-new-content\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "main"]);
        let blob = git(&["rev-parse", "main:moved.txt"]);

        git(&["checkout", "-q", "--orphan", "relay/x"]);
        git(&["rm", "-rfq", "."]);
        std::fs::write(repo.join("other.txt"), "relay\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "relay"]);

        let unplaced = OpenConflict {
            path: "e/new.txt".into(),
            kind: ConflictKind::Unplaced,
            branch: "main".into(),
            left: Some(blob),
            own_markers: 0,
            from_theirs: true,
            missing: false,
            merge: None,
            names: Vec::new(),
        };
        // Neither branch has e/new.txt, but main still has the blob under moved.txt.
        assert!(!settled_with_branch(repo, "relay/x", &unplaced));

        // Removing the blob from main settles it.
        git(&["checkout", "-q", "main"]);
        git(&["rm", "-q", "moved.txt"]);
        git(&["commit", "-qm", "drop moved"]);
        assert!(settled_with_branch(repo, "relay/x", &unplaced));

        // Putting the blob back and merging relay/x also settles it.
        std::fs::write(repo.join("moved.txt"), "user-new-content\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "restore moved"]);
        assert!(!settled_with_branch(repo, "relay/x", &unplaced));
        git(&[
            "merge",
            "-q",
            "--allow-unrelated-histories",
            "--no-edit",
            "relay/x",
        ]);
        assert!(settled_with_branch(repo, "relay/x", &unplaced));
    }

    #[test]
    fn unmodified_rename_on_both_sides_is_both_renamed_without_unplaced_entries() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("orig.txt"), "same content\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["mv", "orig.txt", "B.txt"]);
        git(&["commit", "-qm", "main renames"]);
        git(&["checkout", "-qb", "relay/x", "main~1"]);
        git(&["mv", "orig.txt", "A.txt"]);
        git(&["commit", "-qm", "relay renames"]);

        let start = git(&["rev-parse", "HEAD"]);
        let BringInResult::Done(b) = bring_in_branch(repo, &start, "main") else {
            panic!("the branch was not brought in");
        };
        assert_eq!(b.open_conflicts.len(), 1, "{:?}", b.open_conflicts);
        let c = &b.open_conflicts[0];
        assert_eq!(c.kind, ConflictKind::BothRenamed);
        assert_eq!(c.path, "orig.txt");
        assert_eq!(c.names, vec!["A.txt".to_string(), "B.txt".to_string()]);
        assert_eq!(c.merge.as_deref(), Some(b.start_commit.as_str()));
        assert!(conflict_still_open(repo, &b.start_commit, c));

        // Removing one of the two names closes the conflict.
        git(&["rm", "-q", "B.txt"]);
        git(&["commit", "-qm", "keep A"]);
        let after = git(&["rev-parse", "HEAD"]);
        assert!(!conflict_still_open(repo, &after, c));
    }

    #[test]
    fn clean_merge_records_custom_driver_and_deleted_there_but_not_squash_merge() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };

        // 6a: custom merge=ours driver keeps relay's blob on a clean merge -> BothChanged.
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "merge.ours.driver", "true"]);
        std::fs::write(repo.join(".gitattributes"), "attr.txt merge=ours\n").unwrap();
        std::fs::write(repo.join("attr.txt"), "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);

        git(&["checkout", "-qb", "relay/x"]);
        std::fs::write(repo.join("attr.txt"), "relay\n").unwrap();
        std::fs::write(repo.join("keep.txt"), "relay-file\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "relay"]);
        let start = git(&["rev-parse", "HEAD"]);

        git(&["checkout", "-q", "main"]);
        std::fs::write(repo.join("attr.txt"), "user\n").unwrap();
        git(&["add", "attr.txt"]);
        git(&["commit", "-qm", "user edit attr"]);

        git(&["checkout", "-q", "relay/x"]);
        let BringInResult::Done(b) = bring_in_branch(repo, &start, "main") else {
            panic!("the branch was not brought in");
        };
        assert!(b.conflicts.is_empty(), "{:?}", b.conflicts);
        assert_eq!(b.open_conflicts.len(), 1, "{:?}", b.open_conflicts);
        assert_eq!(b.open_conflicts[0].path, "attr.txt");
        assert_eq!(b.open_conflicts[0].kind, ConflictKind::BothChanged);

        // Squash merge of relay's work + unrelated commit -> no warning.
        let dir2 = tempfile::tempdir().unwrap();
        let repo2 = dir2.path();
        let git2 = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo2)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git2(&["init", "-q", "-b", "main"]);
        git2(&["config", "merge.ours.driver", "true"]);
        std::fs::write(repo2.join(".gitattributes"), "attr.txt merge=ours\n").unwrap();
        std::fs::write(repo2.join("attr.txt"), "base\n").unwrap();
        git2(&["add", "."]);
        git2(&["commit", "-qm", "base"]);

        git2(&["checkout", "-qb", "relay/y"]);
        std::fs::write(repo2.join("attr.txt"), "relay\n").unwrap();
        std::fs::write(repo2.join("keep.txt"), "relay-file\n").unwrap();
        git2(&["add", "."]);
        git2(&["commit", "-qm", "relay"]);
        let start2 = git2(&["rev-parse", "HEAD"]);

        git2(&["checkout", "-q", "main"]);
        git2(&["merge", "-q", "--squash", "relay/y"]);
        git2(&["commit", "-qm", "squash relay"]);
        std::fs::write(repo2.join("other.txt"), "more\n").unwrap();
        git2(&["add", "other.txt"]);
        git2(&["commit", "-qm", "go on"]);

        git2(&["checkout", "-q", "relay/y"]);
        let BringInResult::Done(sq) = bring_in_branch(repo2, &start2, "main") else {
            panic!("the branch was not brought in");
        };
        assert!(sq.open_conflicts.is_empty(), "{:?}", sq.open_conflicts);

        // 6b: user later deletes relay's file on main -> DeletedThere.
        git2(&["reset", "-q", "--hard", &start2]);
        git2(&["checkout", "-q", "main"]);
        git2(&["rm", "-q", "keep.txt"]);
        git2(&["commit", "-qm", "drop keep"]);

        git2(&["checkout", "-q", "relay/y"]);
        let BringInResult::Done(del) = bring_in_branch(repo2, &start2, "main") else {
            panic!("the branch was not brought in");
        };
        assert!(del.conflicts.is_empty(), "{:?}", del.conflicts);
        assert_eq!(del.open_conflicts.len(), 1, "{:?}", del.open_conflicts);
        assert_eq!(del.open_conflicts[0].path, "keep.txt");
        assert_eq!(del.open_conflicts[0].kind, ConflictKind::DeletedThere);
    }

    #[test]
    fn fast_forward_bring_in_reports_files_reverted_on_user_branch_and_finds_origin_base() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("mod.txt"), "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let origin_base = git(&["rev-parse", "HEAD"]);

        git(&["checkout", "-qb", "relay/r"]);
        std::fs::write(repo.join("mod.txt"), "relay\n").unwrap();
        std::fs::write(repo.join("add.txt"), "new\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "relay stage 1: t"]);
        let start = git(&["rev-parse", "HEAD"]);

        git(&["checkout", "-q", "main"]);
        git(&["merge", "-q", "--no-ff", "--no-edit", "relay/r"]);
        git(&["revert", "-m", "1", "--no-edit", "HEAD"]);

        git(&["checkout", "-q", "relay/r"]);
        let BringInResult::Done(b) =
            bring_in_branch_from(repo, &start, "main", Some(origin_base.as_str()))
        else {
            panic!("the branch was not brought in");
        };
        assert_eq!(b.undone, vec!["add.txt".to_string(), "mod.txt".to_string()]);

        // find_origin_base walks to oldest readable run's base when origin_base is missing.
        let logs = tempfile::tempdir().unwrap();
        let write_run = |id: &str, v: Value| {
            let p = logs.path().join(id);
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("run.json"), v.to_string()).unwrap();
        };
        let r1_base = "1111111111111111111111111111111111111111";
        let r2_base = "2222222222222222222222222222222222222222";
        write_run("r1", serde_json::json!({ "id": "r1", "base": r1_base }));
        let r2 = serde_json::json!({ "id": "r2", "base": r2_base, "resumed_from": "r1" });
        write_run("r2", r2.clone());
        assert_eq!(
            find_origin_base(logs.path(), &r2, "r2").as_deref(),
            Some(r1_base)
        );
        let r2_with_ob = serde_json::json!({
            "id": "r2",
            "base": r2_base,
            "origin_base": "3333333333333333333333333333333333333333",
            "resumed_from": "r1"
        });
        assert_eq!(
            find_origin_base(logs.path(), &r2_with_ob, "r2").as_deref(),
            Some("3333333333333333333333333333333333333333")
        );
    }

    #[test]
    fn missing_unplaced_file_ignores_user_branch_rename_and_persists_until_restored_or_settled() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let content = |tag: &str| {
            (1..=20)
                .map(|n| {
                    if n > 15 {
                        format!("{tag}-{n}")
                    } else {
                        format!("shared-line-{n}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
                + "\n"
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(repo.join("e")).unwrap();
        std::fs::write(repo.join("e/keep.txt"), "keep\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);

        git(&["checkout", "-qb", "relay/x"]);
        std::fs::create_dir_all(repo.join("f")).unwrap();
        git(&["mv", "e/keep.txt", "f/keep.txt"]);
        git(&["commit", "-qm", "relay moves e to f"]);

        git(&["checkout", "-q", "main"]);
        let orig_body = content("orig");
        std::fs::write(repo.join("e/new.txt"), &orig_body).unwrap();
        git(&["add", "e/new.txt"]);
        git(&["commit", "-qm", "main adds e/new"]);

        git(&["checkout", "-q", "relay/x"]);
        let start = git(&["rev-parse", "HEAD"]);
        let BringInResult::Done(b) = bring_in_branch(repo, &start, "main") else {
            panic!("the branch was not brought in");
        };
        let unplaced = b
            .open_conflicts
            .iter()
            .find(|c| c.path == "f/new.txt")
            .unwrap();
        assert_eq!(unplaced.kind, ConflictKind::Unplaced);
        assert!(unplaced.from_theirs);

        // Relay removes f/new.txt, then main adds a similar file and relay merges it in.
        git(&["rm", "-q", "f/new.txt"]);
        git(&["commit", "-qm", "relay drops f/new"]);
        git(&["checkout", "-q", "main"]);
        std::fs::write(repo.join("similar.txt"), content("main")).unwrap();
        git(&["add", "similar.txt"]);
        git(&["commit", "-qm", "main adds similar"]);
        git(&["checkout", "-q", "relay/x"]);
        git(&["merge", "-q", "--no-edit", "main"]);
        let after_merge = git(&["rev-parse", "HEAD"]);

        assert!(new_file_missing(repo, &after_merge, unplaced));
        let kept = keep_open_conflicts(repo, &after_merge, std::slice::from_ref(unplaced));
        assert_eq!(kept.len(), 1);
        assert!(kept[0].missing);
        let json = open_conflicts_json(&kept);
        assert_eq!(json[0]["missing"], true);
        let round_trip = read_open_conflicts(&serde_json::json!({ "open_conflicts": json }));
        assert!(round_trip[0].missing);

        // A similar file added later on relay does not close a recorded missing entry.
        std::fs::write(repo.join("relay_similar.txt"), content("relay")).unwrap();
        git(&["add", "relay_similar.txt"]);
        git(&["commit", "-qm", "relay adds similar"]);
        let after_similar = git(&["rev-parse", "HEAD"]);
        assert!(new_file_missing(repo, &after_similar, &kept[0]));
        assert!(!conflict_still_open(repo, &after_similar, &kept[0]));

        // Restoring the path closes the recorded missing entry.
        std::fs::create_dir_all(repo.join("f")).unwrap();
        std::fs::write(repo.join("f/new.txt"), &orig_body).unwrap();
        git(&["add", "f/new.txt"]);
        git(&["commit", "-qm", "restore path"]);
        let after_path = git(&["rev-parse", "HEAD"]);
        assert!(!new_file_missing(repo, &after_path, &kept[0]));
        assert!(keep_open_conflicts(repo, &after_path, &kept).is_empty());

        // Restoring the blob under another path also closes it.
        git(&["mv", "f/new.txt", "restored_elsewhere.txt"]);
        git(&["commit", "-qm", "restore blob elsewhere"]);
        let after_blob = git(&["rev-parse", "HEAD"]);
        assert!(!new_file_missing(repo, &after_blob, &kept[0]));
    }

    #[test]
    fn both_renamed_stays_open_when_both_gone_and_tracks_further_rename() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let body = (1..=20)
            .map(|n| format!("line-{n}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("orig.txt"), body).unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        git(&["mv", "orig.txt", "B.txt"]);
        git(&["commit", "-qm", "main renames"]);
        git(&["checkout", "-qb", "relay/x", "main~1"]);
        git(&["mv", "orig.txt", "A.txt"]);
        git(&["commit", "-qm", "relay renames"]);

        let start = git(&["rev-parse", "HEAD"]);
        let BringInResult::Done(b) = bring_in_branch(repo, &start, "main") else {
            panic!("the branch was not brought in");
        };
        let c = &b.open_conflicts[0];
        assert_eq!(c.kind, ConflictKind::BothRenamed);

        // Both names deleted: stays open and reports both missing.
        git(&["rm", "-q", "A.txt", "B.txt"]);
        git(&["commit", "-qm", "drop both"]);
        let both_gone = git(&["rev-parse", "HEAD"]);
        assert!(conflict_still_open(repo, &both_gone, c));
        assert!(both_renamed_missing(repo, &both_gone, c));
        assert_eq!(
            filter_open_conflicts(repo, &both_gone, std::slice::from_ref(c)).len(),
            1
        );

        // One name renamed again: updates `names` and stays open with both present.
        git(&["reset", "-q", "--hard", &b.start_commit]);
        git(&["mv", "A.txt", "A2.txt"]);
        git(&["commit", "-qm", "rename A again"]);
        let renamed_again = git(&["rev-parse", "HEAD"]);
        let updated = filter_open_conflicts(repo, &renamed_again, std::slice::from_ref(c));
        assert_eq!(updated.len(), 1);
        assert_eq!(
            updated[0].names,
            vec!["A2.txt".to_string(), "B.txt".to_string()]
        );
        assert!(!both_renamed_missing(repo, &renamed_again, &updated[0]));
    }

    #[test]
    fn is_empty_blocked_stage_accepts_could_not_work_or_legacy_fields() {
        assert!(is_empty_blocked_stage(&serde_json::json!({
            "files": 0,
            "could_not_work": true,
        })));
        assert!(is_empty_blocked_stage(&serde_json::json!({
            "files": 0,
            "needs_sign_in": true,
        })));
        assert!(is_empty_blocked_stage(&serde_json::json!({
            "files": 0,
            "out_of_usage": true,
        })));
        assert!(is_empty_blocked_stage(&serde_json::json!({
            "files": 0,
            "tool_calls": 0,
            "interrupted": true,
        })));
        assert!(!is_empty_blocked_stage(&serde_json::json!({
            "files": 0,
            "tool_calls": 3,
            "could_not_work": true,
        })));
        assert!(is_empty_blocked_stage(&serde_json::json!({
            "files": 0,
            "tool_calls": 3,
            "could_not_work": true,
            "needs_sign_in": true,
        })));
        assert!(!is_empty_blocked_stage(&serde_json::json!({
            "files": 0,
            "tool_calls": 1,
            "interrupted": true,
        })));
        assert!(!is_empty_blocked_stage(&serde_json::json!({
            "files": 1,
            "tool_calls": 0,
            "interrupted": true,
        })));
        assert!(!is_empty_blocked_stage(&serde_json::json!({
            "files": 0,
            "interrupted": true,
        })));
        assert!(!is_empty_blocked_stage(&serde_json::json!({
            "files": 1,
            "out_of_usage": false,
        })));
    }

    #[test]
    fn find_previous_stage_skips_empty_interrupted_unless_carried_over() {
        let root = tempfile::tempdir().unwrap();
        let a_dir = root.path().join("run-a");
        let b_dir = root.path().join("run-b");
        let c_dir = root.path().join("run-c");
        std::fs::create_dir_all(&a_dir).unwrap();
        std::fs::create_dir_all(&b_dir).unwrap();
        std::fs::create_dir_all(&c_dir).unwrap();
        let a = serde_json::json!({
            "id": "run-a",
            "stages": [{
                "n": 1,
                "agent": "agy",
                "files": 1,
                "tool_calls": 2,
                "how": "finished",
            }],
        });
        let b = serde_json::json!({
            "id": "run-b",
            "resumed_from": "run-a",
            "stages": [{
                "n": 1,
                "agent": "claude",
                "files": 0,
                "tool_calls": 0,
                "interrupted": true,
                "how": "stopped (SIGTERM)",
            }],
        });
        std::fs::write(a_dir.join("run.json"), serde_json::to_vec(&a).unwrap()).unwrap();
        std::fs::write(b_dir.join("run.json"), serde_json::to_vec(&b).unwrap()).unwrap();

        // Without carry-over, empty interrupted stage is skipped back to `agy`.
        let found = find_previous_stage(root.path(), &b, "run-b").unwrap();
        assert_eq!(found.stage["agent"], "agy");
        assert_eq!(found.log_dir, a_dir);
        assert!(found.worked);
        assert!(!found.carried_since);

        // When a later run recorded `carried_over: true`, the interrupted stage is kept.
        let c = serde_json::json!({
            "id": "run-c",
            "resumed_from": "run-b",
            "carried_over": true,
            "stages": [],
        });
        std::fs::write(c_dir.join("run.json"), serde_json::to_vec(&c).unwrap()).unwrap();
        let found_carried = find_previous_stage(root.path(), &c, "run-c").unwrap();
        assert_eq!(found_carried.stage["agent"], "claude");
        assert_eq!(found_carried.log_dir, b_dir);
        assert!(found_carried.worked);
        assert!(found_carried.carried_since);
    }

    #[test]
    fn carry_over_does_not_undo_a_commit_added_to_the_relay_branch_outside_its_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let wt_tmp = tempfile::tempdir().unwrap();
        let wt_dir = wt_tmp.path().join("old-wt");
        let git = |cwd: &Path, args: &[&str]| {
            let out = Command::new("git")
                .current_dir(cwd)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let make_plan = |old_tip: &str, base: &str| ResumePlan {
            old_id: "relay-old".into(),
            repo_dir: repo.to_path_buf(),
            old_branch: "relay/x".into(),
            old_tip: old_tip.to_string(),
            old_worktree: Some(wt_dir.clone()),
            original_base: base.to_string(),
            subdir_override: None,
            can_accept_without_agent_base: false,
            has_stage: false,
            last_stage: None,
            carried_over_stage: None,
            exhausted: HashMap::new(),
            ended_out_of_usage: None,
            out_of_usage_passed: false,
            base_passes: None,
            adopted_candidates: Vec::new(),
            report_gone: false,
            from_review: None,
            continued_as: None,
            from_unchecked: false,
            started_on: None,
            origin_base: None,
            is_followup: false,
            followup_from: None,
            prior_open_conflicts: Vec::new(),
        };

        git(repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-qm", "base"]);
        let base = git(repo, &["rev-parse", "HEAD"]);

        let wt_str = wt_dir.to_string_lossy().into_owned();
        git(
            repo,
            &["worktree", "add", "-q", "-b", "relay/x", &wt_str, "main"],
        );
        std::fs::write(wt_dir.join("agent.txt"), "agent\n").unwrap();
        git(&wt_dir, &["add", "agent.txt"]);
        git(&wt_dir, &["commit", "-qm", "agent"]);
        let agent_tip = git(&wt_dir, &["rev-parse", "HEAD"]);

        // Branch not moved, one uncommitted file: carried over as before.
        std::fs::write(wt_dir.join("local.txt"), "local\n").unwrap();
        let carried = carry_over_commit(&make_plan(&agent_tip, &base)).unwrap();
        assert!(carried.carried_over);
        assert_ne!(carried.start_commit, agent_tip);
        assert!(carried.notes.is_empty(), "{:?}", carried.notes);
        assert_eq!(
            git(
                repo,
                &["show", &format!("{}:local.txt", carried.start_commit)]
            ),
            "local"
        );
        std::fs::remove_file(wt_dir.join("local.txt")).unwrap();

        // User adds a commit on relay/x from the main checkout and switches back.
        git(
            repo,
            &["checkout", "-q", "--ignore-other-worktrees", "relay/x"],
        );
        std::fs::write(repo.join("user.txt"), "from user\n").unwrap();
        git(repo, &["add", "user.txt"]);
        git(repo, &["commit", "-qm", "user commit"]);
        let user_tip = git(repo, &["rev-parse", "HEAD"]);
        git(repo, &["checkout", "-q", "main"]);

        // Moved outside, no local changes against the old worktree's commit.
        let clean = carry_over_commit(&make_plan(&user_tip, &base)).unwrap();
        assert!(!clean.carried_over);
        assert_eq!(clean.start_commit, user_tip);
        assert!(clean.notes.is_empty(), "{:?}", clean.notes);
        assert_eq!(
            git(repo, &["show", &format!("{}:user.txt", clean.start_commit)]),
            "from user"
        );

        // Moved outside, local uncommitted changes: not carried over, noted with up to 5 names.
        std::fs::write(wt_dir.join("dirty.txt"), "dirty\n").unwrap();
        let one = carry_over_commit(&make_plan(&user_tip, &base)).unwrap();
        assert!(!one.carried_over);
        assert_eq!(one.start_commit, user_tip);
        assert_eq!(
            one.notes,
            vec![format!(
                "note: relay/x was moved outside its worktree; the uncommitted changes in {} were not carried over: dirty.txt",
                wt_dir.display()
            )]
        );

        for name in ["f1.txt", "f2.txt", "f3.txt", "f4.txt", "f5.txt", "f6.txt"] {
            std::fs::write(wt_dir.join(name), "x\n").unwrap();
        }
        let many = carry_over_commit(&make_plan(&user_tip, &base)).unwrap();
        assert!(!many.carried_over);
        assert_eq!(many.start_commit, user_tip);
        assert_eq!(
            many.notes,
            vec![format!(
                "note: relay/x was moved outside its worktree; the uncommitted changes in {} were not carried over: dirty.txt, f1.txt, f2.txt, f3.txt, f4.txt and 2 more",
                wt_dir.display()
            )]
        );
    }

    #[test]
    fn undone_counts_only_relay_stage_commits() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("user.txt"), "base\n").unwrap();
        std::fs::write(repo.join("relay.txt"), "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let origin_base = git(&["rev-parse", "HEAD"]);

        git(&["checkout", "-qb", "relay/r"]);
        std::fs::write(repo.join("user.txt"), "user-change\n").unwrap();
        git(&["add", "user.txt"]);
        git(&["commit", "-qm", "user commit"]);
        std::fs::write(repo.join("relay.txt"), "relay-change\n").unwrap();
        git(&["add", "relay.txt"]);
        git(&["commit", "-qm", "relay stage 1: a"]);
        let start = git(&["rev-parse", "HEAD"]);

        git(&["checkout", "-q", "main"]);
        git(&["merge", "-q", "--no-ff", "--no-edit", "relay/r"]);
        std::fs::write(repo.join("user.txt"), "base\n").unwrap();
        std::fs::write(repo.join("relay.txt"), "base\n").unwrap();
        git(&["commit", "-qam", "revert both"]);

        git(&["checkout", "-q", "relay/r"]);
        let BringInResult::Done(b) =
            bring_in_branch_from(repo, &start, "main", Some(origin_base.as_str()))
        else {
            panic!("the branch was not brought in");
        };
        assert_eq!(b.undone, vec!["relay.txt".to_string()]);
    }

    #[test]
    fn real_merge_reports_undone_and_ignores_moved_file() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("mod.txt"), "base\n").unwrap();
        std::fs::write(repo.join("existing_dup.txt"), "dup-content\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let origin_base = git(&["rev-parse", "HEAD"]);

        git(&["checkout", "-qb", "relay/r"]);
        std::fs::write(repo.join("mod.txt"), "relay\n").unwrap();
        std::fs::write(repo.join("added.txt"), "new\n").unwrap();
        std::fs::write(repo.join("moved.txt"), "moved-content\n").unwrap();
        std::fs::write(repo.join("dup.txt"), "dup-content\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "relay stage 1: a"]);

        git(&["checkout", "-q", "main"]);
        git(&["merge", "-q", "--no-ff", "--no-edit", "relay/r"]);
        std::fs::write(repo.join("mod.txt"), "base\n").unwrap();
        git(&["rm", "-q", "added.txt"]);
        git(&["mv", "moved.txt", "relocated.txt"]);
        git(&["rm", "-q", "dup.txt"]);
        git(&["commit", "-qam", "undo and move"]);

        git(&["checkout", "-q", "relay/r"]);
        std::fs::write(repo.join("round2.txt"), "r2\n").unwrap();
        git(&["add", "round2.txt"]);
        git(&["commit", "-qm", "relay stage 2: b"]);
        let start = git(&["rev-parse", "HEAD"]);

        let BringInResult::Done(b) =
            bring_in_branch_from(repo, &start, "main", Some(origin_base.as_str()))
        else {
            panic!("the branch was not brought in");
        };
        assert_ne!(b.start_commit, b.commit);
        assert!(b.conflicts.is_empty(), "{:?}", b.conflicts);
        assert_eq!(
            b.undone,
            vec![
                "added.txt".to_string(),
                "dup.txt".to_string(),
                "mod.txt".to_string(),
            ]
        );
    }

    #[test]
    fn squash_merge_then_undo_follows_user_and_skips_moved_file() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("mod.txt"), "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let origin_base = git(&["rev-parse", "HEAD"]);

        git(&["checkout", "-qb", "relay/r"]);
        std::fs::write(repo.join("mod.txt"), "relay\n").unwrap();
        std::fs::write(repo.join("del.txt"), "del-me\n").unwrap();
        std::fs::write(repo.join("mv.txt"), "move-me\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "relay stage 1: a"]);
        let start = git(&["rev-parse", "HEAD"]);

        git(&["checkout", "-q", "main"]);
        git(&["merge", "-q", "--squash", "relay/r"]);
        git(&["commit", "-qm", "squash relay"]);
        std::fs::write(repo.join("mod.txt"), "base\n").unwrap();
        git(&["rm", "-q", "del.txt"]);
        git(&["mv", "mv.txt", "moved_mv.txt"]);
        git(&["commit", "-qam", "undo and move after squash"]);

        git(&["checkout", "-q", "relay/r"]);
        let BringInResult::Done(b) =
            bring_in_branch_from(repo, &start, "main", Some(origin_base.as_str()))
        else {
            panic!("the branch was not brought in");
        };
        assert!(b.conflicts.is_empty(), "{:?}", b.conflicts);
        assert!(b.open_conflicts.is_empty(), "{:?}", b.open_conflicts);
        assert_eq!(
            git(&["show", &format!("{}:mod.txt", b.start_commit)]),
            "base"
        );
        assert_eq!(path_oid_state(repo, &b.start_commit, "del.txt"), Some(None));
        assert_eq!(path_oid_state(repo, &b.start_commit, "mv.txt"), Some(None));
        assert_eq!(
            git(&["show", &format!("{}:moved_mv.txt", b.start_commit)]),
            "move-me"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("mod.txt")).unwrap(),
            "base\n"
        );
        assert!(!repo.join("del.txt").exists());
        assert!(!repo.join("mv.txt").exists());
        assert_eq!(b.undone, vec!["del.txt".to_string(), "mod.txt".to_string()]);
    }

    #[test]
    fn partial_squash_reports_omitted_file_and_ignores_untaken_second_round() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let origin_base = git(&["rev-parse", "HEAD"]);

        git(&["checkout", "-qb", "relay/r"]);
        std::fs::write(repo.join("taken.txt"), "t\n").unwrap();
        std::fs::write(repo.join("omitted.txt"), "o\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "relay stage 1: a"]);
        std::fs::write(repo.join("r2_a.txt"), "2a\n").unwrap();
        std::fs::write(repo.join("r2_b.txt"), "2b\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "relay stage 2: b"]);
        let start = git(&["rev-parse", "HEAD"]);

        git(&["checkout", "-q", "main"]);
        std::fs::write(repo.join("taken.txt"), "t\n").unwrap();
        git(&["add", "taken.txt"]);
        git(&["commit", "-qm", "take only one file of round 1"]);

        git(&["checkout", "-q", "relay/r"]);
        let BringInResult::Done(b) =
            bring_in_branch_from(repo, &start, "main", Some(origin_base.as_str()))
        else {
            panic!("the branch was not brought in");
        };
        assert!(b.conflicts.is_empty(), "{:?}", b.conflicts);
        assert!(b.undone.is_empty(), "{:?}", b.undone);
        assert_eq!(b.open_conflicts.len(), 1, "{:?}", b.open_conflicts);
        assert_eq!(b.open_conflicts[0].path, "omitted.txt");
        assert_eq!(b.open_conflicts[0].kind, ConflictKind::DeletedThere);
        assert_eq!(
            git(&["show", &format!("{}:omitted.txt", b.start_commit)]),
            "o"
        );
        assert_eq!(
            git(&["show", &format!("{}:r2_a.txt", b.start_commit)]),
            "2a"
        );
        assert_eq!(
            git(&["show", &format!("{}:r2_b.txt", b.start_commit)]),
            "2b"
        );
    }

    #[test]
    fn origin_base_gone_caution_handles_reword_and_dropped_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "base\n").unwrap();
        std::fs::write(repo.join("k.txt"), "keep-or-drop\n").unwrap();
        std::fs::write(repo.join("f.txt"), "1\n2\n3\n4\n5\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "mb"]);
        let mb = git(&["rev-parse", "HEAD"]);

        // Subtest A: message amended only -> no caution.
        std::fs::write(repo.join("a.txt"), "o\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-qm", "orig"]);
        let origin_base = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-qb", "relay/r"]);
        std::fs::write(repo.join("r.txt"), "relay\n").unwrap();
        git(&["add", "r.txt"]);
        git(&["commit", "-qm", "relay stage 1: a"]);
        git(&["checkout", "-q", "main"]);
        git(&["commit", "--amend", "-qm", "reworded"]);
        assert!(super::super::origin_base_gone_caution(
            repo,
            Some("main"),
            &origin_base,
            "relay/r",
            "relay/r",
        )
        .is_none());

        // Subtest B: dropped deletion -> merging deletes: k.txt.
        git(&["reset", "-q", "--hard", &mb]);
        git(&["rm", "-q", "k.txt"]);
        git(&["commit", "-qm", "delete k"]);
        let origin_del = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-qb", "relay/del"]);
        std::fs::write(repo.join("r2.txt"), "relay\n").unwrap();
        git(&["add", "r2.txt"]);
        git(&["commit", "-qm", "relay stage 1: del"]);
        git(&["checkout", "-q", "main"]);
        git(&["reset", "-q", "--hard", &mb]);
        std::fs::write(repo.join("other.txt"), "other\n").unwrap();
        git(&["add", "other.txt"]);
        git(&["commit", "-qm", "unrelated main"]);
        let (caution, _) = super::super::origin_base_gone_caution(
            repo,
            Some("main"),
            &origin_del,
            "relay/del",
            "relay/del",
        )
        .expect("expected caution for dropped deletion");
        assert!(caution.contains("merging deletes: k.txt"), "{caution}");
        assert!(!caution.contains("merging brings it back"), "{caution}");

        // Subtest C: two changed sides — kept O's added line vs dropped it.
        git(&["reset", "-q", "--hard", &mb]);
        std::fs::write(repo.join("f.txt"), "1\nO2\n3\n4\n5\n").unwrap();
        git(&["add", "f.txt"]);
        git(&["commit", "-qm", "origin edit f"]);
        let origin_f = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-qb", "relay/f"]);
        std::fs::write(repo.join("f.txt"), "1\nO2\n3\n4\nR5\n").unwrap();
        git(&["add", "f.txt"]);
        git(&["commit", "-qm", "relay stage 1: f"]);
        git(&["checkout", "-q", "main"]);
        git(&["reset", "-q", "--hard", &mb]);
        std::fs::write(repo.join("f.txt"), "1\nO2\n3\nU4\n5\n").unwrap();
        git(&["add", "f.txt"]);
        git(&["commit", "-qm", "main kept O2 and edited line 4"]);
        assert!(super::super::origin_base_gone_caution(
            repo,
            Some("main"),
            &origin_f,
            "relay/f",
            "relay/f",
        )
        .is_none());
        git(&["reset", "-q", "--hard", &mb]);
        std::fs::write(repo.join("f.txt"), "1\n2\n3\nU4\n5\n").unwrap();
        git(&["add", "f.txt"]);
        git(&["commit", "-qm", "main dropped O2 and edited line 4"]);
        let (caution_f, _) = super::super::origin_base_gone_caution(
            repo,
            Some("main"),
            &origin_f,
            "relay/f",
            "relay/f",
        )
        .expect("expected caution when O's added line comes back");
        assert!(
            caution_f.contains("merging brings it back: f.txt"),
            "{caution_f}"
        );

        // Subtest D: started_on renamed and amended falls back to current branch.
        git(&["branch", "-m", "main", "trunk"]);
        let (caution_renamed, _) = super::super::origin_base_gone_caution(
            repo,
            Some("main"),
            &origin_f,
            "relay/f",
            "relay/f",
        )
        .expect("expected caution for renamed branch");
        assert!(
            caution_renamed.starts_with("trunk no longer contains "),
            "{caution_renamed}"
        );
    }
}
