//! Records of `pipishrimp relay` runs, so a run can be looked at afterwards.
//!
//! One directory per run under the data directory (`relay-runs/<id>/`, the id being the relay branch
//! name with `/` turned into `-`): `run.json` (task, chain, acceptance command, base commit, branch,
//! worktree, and one entry per stage), `stageN.agent.log` (what the agent printed: stdout, then
//! stderr) and `stageN.accept.log` (what the acceptance command printed after that stage).
//!
//! The logs hold the user's task text and whatever the agents printed, so they stay on this machine
//! (owner-only permissions), each log keeps at most its last 1 MiB, and the newest [`KEEP_RUNS`]
//! runs are kept in full, as is any run that ended less than 2 days ago (it can
//! still be reviewed or resumed). An older run whose worktree is still on disk keeps only `run.json`
//! (`logs_pruned`) so `relay-clean` can still find it; once that directory is gone the record goes.
//! At most [`MAX_RUN_RECORDS`] records are kept. While a stage is running, `stageN.events.jsonl`
//! collects that agent's stdout as it arrives (thinking lines left out, the first 8 MiB) and
//! `live.json` says what it is doing. When the stage handle is dropped it writes `checking.json`
//! (when the agent stopped, and its last action) and then removes `live.json`, so a relay killed
//! while it commits or runs acceptance still has an end time. [`RunLog::stage`] and [`RunLog::finish`]
//! remove `checking.json`. A killed relay does not run that drop, so its `live.json` stays. Nothing
//! here ever makes a relay fail: a log that cannot be written is skipped.

use crate::relay::printable;
use crate::relay::relay_review;
use pipishrimp_core::external::{git, on_next_spawn, tail};
use serde_json::{json, Value};
use std::cell::OnceCell;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How many runs are kept in full. Older ones are trimmed when a new run starts.
pub const KEEP_RUNS: usize = 30;
/// Hard cap on run records. Past this the oldest go, except a relay that may still be running.
const MAX_RUN_RECORDS: usize = 500;
/// An unfinished run whose process cannot be checked is kept whole this long.
const UNKNOWN_ALIVE_KEEP_SECS: u64 = 2 * 86_400;
/// The most one log file keeps (its end).
const MAX_LOG_CHARS: usize = 1 << 20;
/// `stageN.events.jsonl` stops growing once it has reached this. One line that crosses the cap is
/// kept whole; nothing after it is appended.
const MAX_EVENT_BYTES: u64 = 8 << 20;

/// Where run records live: `$PIPI_SHRIMP_DATA_DIR/relay-runs`, else the user's data directory.
pub fn default_root() -> Option<PathBuf> {
    match std::env::var("PIPI_SHRIMP_DATA_DIR") {
        Ok(d) if !d.is_empty() => Some(PathBuf::from(d).join("relay-runs")),
        _ => Some(
            dirs::data_local_dir()?
                .join("pipishrimp")
                .join("relay-runs"),
        ),
    }
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub use pipishrimp_core::agent_stream::usage_limit_line;

pub(crate) fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(path)?.write_all(text.as_bytes())
}

pub(crate) fn make_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    Ok(())
}

fn capped(text: &str) -> String {
    if text.chars().count() <= MAX_LOG_CHARS {
        text.to_string()
    } else {
        format!(
            "[... earlier output cut, the last {MAX_LOG_CHARS} characters follow ...]\n{}",
            tail(text, MAX_LOG_CHARS)
        )
    }
}

/// One run being recorded.
pub struct RunLog {
    dir: PathBuf,
    run: Value,
    /// Why `run.json` is not up to date, when the last write of it failed.
    save_error: Option<String>,
}

impl RunLog {
    /// Start a record for run `id`. `meta` is an object that is merged into `run.json`. Returns
    /// `None` when the directory cannot be made. Runs beyond [`KEEP_RUNS`] are trimmed first
    /// (this run takes the last full slot).
    pub fn create(root: &Path, id: &str, meta: Value) -> Option<RunLog> {
        Self::try_create(root, id, meta).ok()
    }

    /// [`RunLog::create`], saying why the directory could not be made.
    pub fn try_create(root: &Path, id: &str, meta: Value) -> std::io::Result<RunLog> {
        make_private_dir(root)?;
        let protect = meta["resumed_from"].as_str().filter(|s| !s.is_empty());
        // The new record is not in the list yet. Reserving its slot keeps a finished backlog
        // within [`MAX_RUN_RECORDS`] after this call. A run that may still be going is kept anyway.
        prune_capped(
            root,
            KEEP_RUNS.saturating_sub(1),
            MAX_RUN_RECORDS.saturating_sub(1),
            protect,
        );
        let dir = root.join(id.replace('/', "-"));
        make_private_dir(&dir)?;
        let mut run = json!({
            "id": id.replace('/', "-"),
            "version": env!("CARGO_PKG_VERSION"),
            "started": now(),
            "finished": false,
            "accepted": Value::Null,
            "stages": [],
        });
        if let Some(obj) = run.as_object_mut() {
            if let Some(extra) = meta.as_object() {
                for (k, v) in extra {
                    obj.insert(k.clone(), v.clone());
                }
            }
            // Who is running this relay, so a later look can tell a live run from an abandoned one.
            obj.insert("pid".to_string(), json!(std::process::id()));
        }
        let mut log = RunLog {
            dir,
            run,
            save_error: None,
        };
        log.save();
        Ok(log)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn id(&self) -> Option<&str> {
        self.run["id"].as_str()
    }

    pub(crate) fn save_error(&self) -> Option<&str> {
        self.save_error.as_deref()
    }

    fn save(&mut self) {
        let Ok(text) = serde_json::to_string_pretty(&self.run) else {
            return;
        };
        let tmp = self.dir.join("run.json.tmp");
        self.save_error = write_private(&tmp, &text)
            .and_then(|()| std::fs::rename(&tmp, self.dir.join("run.json")))
            .err()
            .map(|e| e.to_string());
    }

    /// Record stage `n`: what the agent printed, what the acceptance command printed, and `info`
    /// (an object with the stage's own facts: agent, how it ended, seconds, files changed ...).
    pub fn stage(
        &mut self,
        n: usize,
        stdout: &str,
        stderr: &str,
        accept_output: &str,
        info: Value,
    ) {
        // The agent has stopped; `live.json` would still say it is working.
        self.clear_live();
        let agent_log = if stderr.is_empty() {
            capped(stdout)
        } else {
            capped(&format!("{stdout}\n--- stderr ---\n{stderr}"))
        };
        let (a, c) = (
            format!("stage{n}.agent.log"),
            format!("stage{n}.accept.log"),
        );
        let _ = write_private(&self.dir.join(&a), &agent_log);
        let _ = write_private(&self.dir.join(&c), &capped(accept_output));
        let mut entry = json!({ "n": n, "agent_log": a, "accept_log": c });
        if let (Some(obj), Some(extra)) = (entry.as_object_mut(), info.as_object()) {
            for (k, v) in extra {
                obj.insert(k.clone(), v.clone());
            }
        }
        if entry["ended_at"].as_i64().is_none() {
            entry["ended_at"] = json!(now());
        }
        if let Some(list) = self.run["stages"].as_array_mut() {
            list.push(entry);
        }
        self.save();
    }

    /// Record review `n`: the answer, and `entry`, whose `log` names the file it goes to.
    pub(crate) fn review(&mut self, n: usize, stdout: &str, stderr: &str, entry: Value) {
        self.clear_live();
        let log = if stderr.is_empty() {
            capped(stdout)
        } else {
            capped(&format!("{stdout}\n--- stderr ---\n{stderr}"))
        };
        let _ = write_private(&self.dir.join(format!("review{n}.log")), &log);
        if !self.run["reviews"].is_array() {
            self.run["reviews"] = json!([]);
        }
        if let Some(list) = self.run["reviews"].as_array_mut() {
            list.push(entry);
        }
        self.save();
    }

    /// Add one fact about the whole run to `run.json`.
    pub fn set(&mut self, key: &str, value: Value) {
        self.run[key] = value;
        self.save();
    }

    /// The lines this run added to `.git/info/exclude`.
    pub(crate) fn excluded(&self) -> Vec<&str> {
        let list = self.run["excluded"].as_array();
        list.into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    }

    /// Format the `Continue:` line for this run, matching [`continue_command`].
    pub(crate) fn continue_command(&self) -> Option<String> {
        continue_command(&self.run)
    }

    /// ` --accept-timeout <2x>` when the last stage's check stopped at its limit.
    pub(crate) fn accept_timeout_flag(&self) -> Option<String> {
        accept_timeout_flag(&self.run)
    }

    /// Twice the stage limit, when the last recorded stage was stopped at it.
    pub fn longer_stage_timeout(&self) -> Option<u64> {
        let last = self.run["stages"].as_array()?.last()?;
        if last["timed_out"].as_bool() != Some(true) {
            return None;
        }
        Some(self.run["stage_timeout"].as_u64()?.max(1).saturating_mul(2))
    }

    pub fn finish(&mut self, accepted: bool) {
        self.clear_live();
        self.run["finished"] = Value::Bool(true);
        self.run["accepted"] = Value::Bool(accepted);
        self.run["ended"] = json!(now());
        self.save();
    }

    /// Record that relay is waiting for a usage limit to reset until `until_unix`.
    pub fn set_waiting(&mut self, agent: &str, until_unix: i64, until_hhmm: &str) {
        self.clear_live();
        let body = json!({
            "agent": agent,
            "until": until_unix,
            "until_hhmm": until_hhmm,
        });
        if let Ok(text) = serde_json::to_string_pretty(&body) {
            let tmp = self.dir.join("waiting.json.tmp");
            if write_private(&tmp, &text).is_ok() {
                let _ = std::fs::rename(&tmp, self.dir.join("waiting.json"));
            }
        }
    }

    pub fn clear_waiting(&self) {
        let _ = std::fs::remove_file(self.dir.join("waiting.json"));
    }

    /// Record the next child started on this thread, the check command, in `checking.json`.
    pub(crate) fn watch_check_spawn(&self) {
        let path = self.dir.join("checking.json");
        on_next_spawn(move |pid| {
            if let Some((_, start)) = process_start(pid) {
                record_child(&path, pid, &start);
            }
        });
    }

    /// The check before the first stage is over: a `checking.json` it made says nothing now.
    pub(crate) fn end_preflight(&self) {
        if self.run["stages"].as_array().is_none_or(Vec::is_empty) {
            let _ = std::fs::remove_file(self.dir.join("checking.json"));
        }
    }

    fn clear_live(&self) {
        let _ = std::fs::remove_file(self.dir.join("live.json"));
        // The stage handle's drop wrote this for the commit and the acceptance command.
        let _ = std::fs::remove_file(self.dir.join("checking.json"));
        self.clear_waiting();
    }

    /// Call before stage `n` starts. Makes `live.json` and `stage<n>.events.jsonl` in the run's
    /// directory. The returned [`LiveStage`] owns its paths; it does not borrow this log.
    pub fn start_stage(&mut self, n: usize, agent: &str, model: Option<&str>) -> LiveStage {
        self.start_repair_stage(n, agent, model, None)
    }

    /// Like [`RunLog::start_stage`], optionally recording a repair round `(round, max)` in
    /// `live.json` so `relay-status` can display `repair 1/2`.
    pub fn start_repair_stage(
        &mut self,
        n: usize,
        agent: &str,
        model: Option<&str>,
        repair: Option<(usize, usize)>,
    ) -> LiveStage {
        self.clear_waiting();
        let started = now();
        let mut stage = LiveStage {
            events_path: self.dir.join(format!("stage{n}.events.jsonl")),
            live_path: self.dir.join("live.json"),
            stage: n,
            agent: agent.to_string(),
            model: model.map(str::to_string),
            repair,
            review: None,
            after_review: None,
            started,
            last_event: started,
            last_action: None,
            action_since: None,
            tool_calls: 0,
            event_bytes: 0,
            last_write: Instant::now(),
            doing: None,
            doing_changed: false,
            child: Rc::default(),
        };
        let _ = write_private(&stage.events_path, "");
        stage.write_live();
        stage
    }

    /// Like [`RunLog::start_stage`], for review `n` of the work of stage `stage`: its events go
    /// to `review<n>.events.jsonl`.
    pub(crate) fn start_review(
        &mut self,
        n: usize,
        stage: usize,
        agent: &str,
        model: Option<&str>,
    ) -> LiveStage {
        self.clear_live();
        let started = now();
        let mut live = LiveStage {
            events_path: self.dir.join(format!("review{n}.events.jsonl")),
            live_path: self.dir.join("live.json"),
            stage,
            agent: agent.to_string(),
            model: model.map(str::to_string),
            repair: None,
            review: Some(n),
            after_review: None,
            started,
            last_event: started,
            last_action: None,
            action_since: None,
            tool_calls: 0,
            event_bytes: 0,
            last_write: Instant::now(),
            doing: None,
            doing_changed: false,
            child: Rc::default(),
        };
        let _ = write_private(&live.events_path, "");
        live.write_live();
        live
    }
}

/// Stdout of the stage that is running now, plus `live.json` for `relay-status`.
pub struct LiveStage {
    events_path: PathBuf,
    live_path: PathBuf,
    stage: usize,
    agent: String,
    model: Option<String>,
    repair: Option<(usize, usize)>,
    /// The number of the review this is, when it is not a stage.
    review: Option<usize>,
    /// The review whose findings this stage works on.
    after_review: Option<usize>,
    started: u64,
    last_event: u64,
    last_action: Option<String>,
    /// Unix seconds when `last_action` last changed. None until the first action.
    action_since: Option<u64>,
    tool_calls: usize,
    event_bytes: u64,
    last_write: Instant,
    /// What `relay-status` says instead of `last_action`, and whether that was written yet.
    doing: Option<String>,
    doing_changed: bool,
    /// The agent's process group and its leader's start time, once it has started.
    child: Rc<OnceCell<(u32, String)>>,
}

impl LiveStage {
    pub(crate) fn after_review(&mut self, n: usize) {
        self.after_review = Some(n);
        self.write_live();
    }

    /// Record the next child started on this thread, the agent, in `live.json`.
    pub(crate) fn watch_next_spawn(&self) {
        let child = Rc::clone(&self.child);
        let path = self.live_path.clone();
        on_next_spawn(move |pid| {
            if let Some((_, start)) = process_start(pid) {
                record_child(&path, pid, &start);
                let _ = child.set((pid, start));
            }
        });
    }

    /// Set before [`LiveStage::line`], which writes it.
    pub fn doing(&mut self, doing: Option<String>) {
        if doing != self.doing {
            self.doing = doing;
            self.doing_changed = true;
        }
    }

    /// One raw stdout line of the agent, plus what it is doing now.
    ///
    /// `live.json` is rewritten at once when `last_action` changes, and otherwise at most once a
    /// second, so a busy agent does not rewrite the file on every token.
    pub fn line(&mut self, raw: &str, last_action: Option<&str>, tool_calls: usize) {
        // Thinking deltas are most of a run. They still count as activity.
        if !is_thinking_line(raw) {
            self.append_event(raw);
        }
        let action = last_action.map(str::to_string);
        let changed = action != self.last_action;
        if changed {
            // The "(started … ago)" next to an action is this moment, not the stage start.
            self.action_since = action.as_ref().map(|_| now());
        }
        self.last_action = action;
        self.tool_calls = tool_calls;
        self.last_event = now();
        let redo = std::mem::take(&mut self.doing_changed);
        if changed || redo || self.last_write.elapsed() >= Duration::from_secs(1) {
            self.write_live();
        }
    }

    fn append_event(&mut self, raw: &str) {
        if self.event_bytes >= MAX_EVENT_BYTES {
            return;
        }
        let newline = if raw.ends_with('\n') { "" } else { "\n" };
        let bytes = raw.len() as u64 + newline.len() as u64;
        if append_private(&self.events_path, raw.as_bytes(), newline.as_bytes()).is_ok() {
            self.event_bytes = self.event_bytes.saturating_add(bytes);
        }
    }

    fn write_live(&mut self) {
        let mut body = json!({
            "stage": self.stage,
            "agent": self.agent,
            "model": self.model,
            "started": self.started,
            "last_event": self.last_event,
            "last_action": self.last_action,
            "action_since": self.action_since,
            "tool_calls": self.tool_calls,
        });
        if let (Some((round, max)), Some(obj)) = (self.repair, body.as_object_mut()) {
            obj.insert("repair".to_string(), json!(round));
            obj.insert("repair_max".to_string(), json!(max));
        }
        if let Some(obj) = body.as_object_mut() {
            if let Some(doing) = &self.doing {
                obj.insert("doing".to_string(), json!(doing));
            }
            if let Some(n) = self.review {
                obj.insert("review".to_string(), json!(n));
            }
            if let Some(n) = self.after_review {
                obj.insert("after_review".to_string(), json!(n));
            }
        }
        if let (Some((pgid, start)), Some(obj)) = (self.child.get(), body.as_object_mut()) {
            obj.insert("pgid".to_string(), json!(pgid));
            obj.insert("pgid_start".to_string(), json!(start));
        }
        let Ok(text) = serde_json::to_string_pretty(&body) else {
            return;
        };
        let tmp = self.live_path.with_file_name("live.json.tmp");
        if write_private(&tmp, &text).is_ok() && std::fs::rename(&tmp, &self.live_path).is_ok() {
            self.last_write = Instant::now();
        }
    }
}

impl Drop for LiveStage {
    fn drop(&mut self) {
        // The agent has stopped. Relay still has to commit and run acceptance, which can take
        // minutes; leaving `live.json` would keep showing the agent's last action. Write the
        // end time first: a relay killed in that window does not reach `stage` or `finish`,
        // and status would otherwise keep growing elapsed from the clock. A killed relay does
        // not run Drop, so an interrupted run keeps `live.json`. That is wanted.
        // Nothing is checked after a review.
        if self.review.is_some() {
            let _ = std::fs::remove_file(&self.live_path);
            return;
        }
        let checking = self.live_path.with_file_name("checking.json");
        let mut body = json!({
            "stage": self.stage,
            "agent": self.agent,
            "model": self.model,
            "last_event": self.last_event,
            "last_action": self.last_action,
        });
        if let (Some((round, max)), Some(obj)) = (self.repair, body.as_object_mut()) {
            obj.insert("repair".to_string(), json!(round));
            obj.insert("repair_max".to_string(), json!(max));
        }
        if let (Some(n), Some(obj)) = (self.after_review, body.as_object_mut()) {
            obj.insert("after_review".to_string(), json!(n));
        }
        if let Ok(text) = serde_json::to_string_pretty(&body) {
            let _ = write_private(&checking, &text);
        }
        let _ = std::fs::remove_file(&self.live_path);
    }
}

/// A thinking delta. `type` is the first key on these streams, so this does not parse the line
/// and does not drop an assistant line that also carries a thinking block.
fn is_thinking_line(raw: &str) -> bool {
    let rest = raw.trim_start();
    let Some(rest) = rest.strip_prefix('{') else {
        return false;
    };
    let rest = rest.trim_start();
    let Some(rest) = rest.strip_prefix("\"type\"") else {
        return false;
    };
    let rest = rest.trim_start();
    let Some(rest) = rest.strip_prefix(':') else {
        return false;
    };
    rest.trim_start().starts_with("\"thinking\"")
}

fn append_private(path: &Path, a: &[u8], b: &[u8]) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts.open(path)?;
    file.write_all(a)?;
    file.write_all(b)
}

/// Like [`runs`], except errors other than `NotFound` are returned.
pub fn try_runs(root: &Path) -> std::io::Result<Vec<Value>> {
    let rd = match std::fs::read_dir(root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out: Vec<Value> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| std::fs::read_to_string(e.path().join("run.json")).ok())
        .filter_map(|t| serde_json::from_str(&t).ok())
        .collect();
    // Within one second the later id first, by its numbers (`-10` is after `-9`).
    out.sort_by_cached_key(|r| {
        let id: Vec<u64> = r["id"]
            .as_str()
            .unwrap_or("")
            .split('-')
            .filter_map(|p| p.parse().ok())
            .collect();
        std::cmp::Reverse((r["started"].as_u64().unwrap_or(0), id))
    });
    Ok(out)
}

/// The recorded runs, newest first, as their `run.json` contents.
pub fn runs(root: &Path) -> Vec<Value> {
    try_runs(root).unwrap_or_default()
}

fn worktree_exists(run: &Value) -> bool {
    run["worktree"]
        .as_str()
        .is_some_and(|path| !path.is_empty() && Path::new(path).is_dir())
}

/// Whether `run.json` records a graceful interrupt (`"interrupted": true`).
pub(crate) fn is_interrupted(run: &Value) -> bool {
    run["interrupted"].as_bool() == Some(true)
}

/// Still running, or unfinished and we cannot tell. A dead process (`alive` is `Some(false)`)
/// is as done as a finished run. Unknown liveness with the worktree still on disk is decided
/// from `run.json`'s modification time ([`run_json_fresh`]), not from `started`: a long run
/// keeps writing that file. With no worktree left, `started` is the only clock we have.
fn keep_record_whole(run: &Value) -> bool {
    if run["finished"].as_bool() == Some(true) || is_interrupted(run) {
        return false;
    }
    match alive(run) {
        Some(true) => true,
        Some(false) => false,
        None => {
            if worktree_exists(run) {
                false
            } else {
                let started = run["started"].as_u64().unwrap_or(0);
                now().saturating_sub(started) < UNKNOWN_ALIVE_KEEP_SECS
            }
        }
    }
}

/// `run.json` was modified within [`UNKNOWN_ALIVE_KEEP_SECS`]. Unreadable counts as fresh:
/// a file we cannot stat is not one we should strip.
fn run_json_fresh(dir: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(dir.join("run.json")) else {
        return true;
    };
    let Ok(modified) = meta.modified() else {
        return true;
    };
    match SystemTime::now().duration_since(modified) {
        Ok(age) => age.as_secs() < UNKNOWN_ALIVE_KEEP_SECS,
        Err(_) => true,
    }
}

/// Ended less than [`UNKNOWN_ALIVE_KEEP_SECS`] ago and not stripped yet: it may still be reviewed
/// or resumed. Without `ended`, the age of `run.json` counts.
fn recently_ended(run: &Value, dir: &Path) -> bool {
    if run["logs_pruned"].as_bool() == Some(true) {
        return false;
    }
    match run["ended"].as_u64() {
        Some(ended) => now().saturating_sub(ended) < UNKNOWN_ALIVE_KEEP_SECS,
        None => run_json_fresh(dir),
    }
}

/// Trim runs past the newest `keep`, up to [`MAX_RUN_RECORDS`]. Relay itself goes through `create`.
#[cfg(test)]
fn prune(root: &Path, keep: usize) {
    prune_capped(root, keep, MAX_RUN_RECORDS, None);
}

/// Trim runs past the newest `keep`, and drop finished records at index `cap` and beyond. `create` passes one less
/// than [`MAX_RUN_RECORDS`] because it is about to add a record. `protect` is never stripped or deleted.
///
/// Below `cap`, a run stays whole for two days after it ended, accepted or not.
///
/// A run whose worktree directory is still there keeps `run.json` (with `logs_pruned`) and loses
/// its logs, so `relay-clean` can still remove the worktree. That record is not deleted while the
/// worktree exists, except past `cap`. Once the directory is gone, the record goes. Already
/// stripped records are left alone apart from that check. A run that may still be going is kept
/// whole, even past `cap`. Only directories that hold a `run.json` are touched.
fn prune_capped(root: &Path, keep: usize, cap: usize, protect: Option<&str>) {
    for (i, old) in runs(root).iter().enumerate() {
        if i < keep {
            continue;
        }
        let Some(id) = old["id"].as_str().filter(|id| {
            // `/`, `.` and `..` would make `root.join` leave the runs directory.
            !id.is_empty() && !id.contains('/') && *id != "." && *id != ".."
        }) else {
            continue;
        };
        if protect == Some(id) {
            continue;
        }
        let dir = root.join(id);
        if !dir.is_dir() || !dir.join("run.json").is_file() {
            continue;
        }
        let wt = worktree_exists(old);
        // `started` can be days ago while relay is still writing `run.json`. The file's mtime
        // is the clock, and only while the worktree (the work itself) is still there.
        if old["finished"].as_bool() != Some(true)
            && !is_interrupted(old)
            && alive(old).is_none()
            && wt
            && run_json_fresh(&dir)
        {
            continue;
        }
        if keep_record_whole(old) {
            continue;
        }
        if i >= cap {
            // Hard cap, worktree or not. A run kept above is still going.
            let _ = std::fs::remove_dir_all(&dir);
            continue;
        }
        if recently_ended(old, &dir) {
            continue;
        }
        // Below the cap, never delete a record whose worktree directory still exists.
        if wt {
            if old["logs_pruned"].as_bool() != Some(true) {
                strip_logs(&dir, old);
            }
        } else {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// Delete every file in the run directory except `run.json`, then mark that file.
fn strip_logs(dir: &Path, run: &Value) {
    let mut paths = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            if entry.file_name() == OsStr::new("run.json") {
                continue;
            }
            paths.push(entry.path());
        }
    }
    for path in paths {
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
    let mut kept = run.clone();
    kept["logs_pruned"] = json!(true);
    let Ok(text) = serde_json::to_string_pretty(&kept) else {
        return;
    };
    let tmp = dir.join("run.json.tmp");
    if write_private(&tmp, &text).is_ok() {
        let _ = std::fs::rename(&tmp, dir.join("run.json"));
    }
}

/// Slack allowed between `run["started"]` and `ps -o etime=` for clock rounding.
#[cfg(any(unix, test))]
const PID_START_SLACK_SECS: u64 = 10;

/// Parse `ps -o etime=` output (`[[dd-]hh:]mm:ss`) into elapsed seconds.
#[cfg(any(unix, test))]
pub(crate) fn parse_ps_etime(text: &str) -> Option<u64> {
    let s = text.trim();
    if s.is_empty() || s.lines().count() != 1 {
        return None;
    }
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (Some(parse_digits(d)?), r),
        None => (None, s),
    };
    let mut parts = rest.split(':');
    let (hours, mins, secs) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(m), Some(sec), None, None) if days.is_none() => {
            (0, parse_digits(m)?, parse_digits(sec)?)
        }
        (Some(h), Some(m), Some(sec), None) => {
            (parse_digits(h)?, parse_digits(m)?, parse_digits(sec)?)
        }
        _ => return None,
    };
    if mins >= 60 || secs >= 60 || (days.is_some() && hours >= 24) {
        return None;
    }
    days.unwrap_or(0)
        .checked_mul(86_400)?
        .checked_add(hours.checked_mul(3_600)?)?
        .checked_add(mins.checked_mul(60)?)?
        .checked_add(secs)
}

#[cfg(any(unix, test))]
fn parse_digits(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

/// True when the process started more than [`PID_START_SLACK_SECS`] after `run["started"]`.
#[cfg(any(unix, test))]
fn is_reused_pid(proc_started: u64, run_started: u64) -> bool {
    proc_started > run_started.saturating_add(PID_START_SLACK_SECS)
}

#[cfg(unix)]
fn process_elapsed_secs(pid: libc::pid_t) -> Option<u64> {
    let out = std::process::Command::new("ps")
        .args(["-o", "etime=", "-p", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_ps_etime(&String::from_utf8_lossy(&out.stdout))
}

/// `Some(true)` when `run`'s pid is a live process, `Some(false)` when it is not, `None` when
/// there is no pid or this is not Unix. Unlike [`alive`], this ignores `run["interrupted"]` and
/// checks the process itself. `EPERM` counts as alive: the process exists, we may just not be
/// allowed to signal it.
pub(crate) fn pid_alive(run: &Value) -> Option<bool> {
    let pid = run["pid"].as_u64()?;
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return Some(false);
        };
        // `kill(0, 0)` checks this process group, not a process whose id is 0.
        if pid <= 0 {
            return Some(false);
        }
        // SAFETY: signal 0 does not deliver a signal; it only reports whether the pid exists.
        let rc = unsafe { libc::kill(pid, 0) };
        let exists = rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if !exists {
            return Some(false);
        }
        if let (Some(started), Some(elapsed)) = (run["started"].as_u64(), process_elapsed_secs(pid))
        {
            if is_reused_pid(now().saturating_sub(elapsed), started) {
                return Some(false);
            }
        }
        Some(true)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

/// `Some(true)` when `run`'s pid is a live process, `Some(false)` when it is not, `None` when
/// there is no pid or this is not Unix. `EPERM` counts as alive: the process exists, we may
/// just not be allowed to signal it.
pub(crate) fn alive(run: &Value) -> Option<bool> {
    if is_interrupted(run) {
        return Some(false);
    }
    pid_alive(run)
}

/// ` --accept-timeout <2x>` when the last stage with a check result stopped at its limit.
pub(crate) fn accept_timeout_flag(run: &Value) -> Option<String> {
    run["stages"]
        .as_array()
        .and_then(|stages| {
            stages.iter().rev().find(|s| {
                s["accept_timed_out"].as_bool() == Some(true)
                    || (s["interrupted"].as_bool() != Some(true)
                        && s["not_checked"].as_bool() != Some(true)
                        && s["could_not_work"].as_bool() != Some(true))
            })
        })
        .filter(|last| last["accept_timed_out"].as_bool() == Some(true))
        .and_then(|_| run["accept_timeout"].as_u64())
        .map(|secs| format!(" --accept-timeout {}", secs.max(1).saturating_mul(2)))
}

/// Format the `Continue:  pipishrimp relay --resume ...` line for `run`.
pub(crate) fn continue_command(run: &Value) -> Option<String> {
    let id = run["id"].as_str()?;
    let detach = if run["detached"].as_bool() == Some(true) {
        " --detach"
    } else {
        ""
    };
    let longer = run["stages"]
        .as_array()
        .and_then(|s| s.last())
        .filter(|last| last["timed_out"].as_bool() == Some(true))
        .and_then(|_| run["stage_timeout"].as_u64())
        .map(|secs| format!(" --stage-timeout {}", secs.max(1).saturating_mul(2)))
        .unwrap_or_default();
    let longer_accept = accept_timeout_flag(run).unwrap_or_default();
    Some(format!(
        "Continue:  pipishrimp relay --resume {id}{detach}{longer}{longer_accept}"
    ))
}

/// Whether process `pid` is a zombie, and when it started, as `ps` says it (in one time zone and
/// language, so two looks can be compared). `None` when it cannot be read.
#[cfg(unix)]
pub(crate) fn process_start(pid: u32) -> Option<(bool, String)> {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-o", "lstart=", "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .env("TZ", "UTC0")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut words = text.split_whitespace();
    let zombie = words.next()?.starts_with('Z');
    let start = words.collect::<Vec<_>>().join(" ");
    (out.status.success() && !start.is_empty()).then_some((zombie, start))
}

#[cfg(not(unix))]
pub(crate) fn process_start(_pid: u32) -> Option<(bool, String)> {
    None
}

/// Whether the process group has a member that is not a zombie.
#[cfg(unix)]
fn group_alive(pgid: u32) -> bool {
    let out = std::process::Command::new("ps")
        .args(["-A", "-o", "pgid=,stat="])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    out.is_ok_and(|out| {
        String::from_utf8_lossy(&out.stdout).lines().any(|line| {
            let mut words = line.split_whitespace();
            words.next().and_then(|w| w.parse().ok()) == Some(pgid)
                && words.next().is_some_and(|stat| !stat.starts_with('Z'))
        })
    })
}

#[cfg(not(unix))]
fn group_alive(_pgid: u32) -> bool {
    false
}

/// Add a child's process group to `live.json` or `checking.json`, keeping the file's time:
/// `relay-status` counts the check from it.
fn record_child(path: &Path, pgid: u32, start: &str) {
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let mut body = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    body["pgid"] = json!(pgid);
    body["pgid_start"] = json!(start);
    if write_private(path, &body.to_string()).is_ok() {
        if let Some(time) = modified {
            let file = std::fs::OpenOptions::new().write(true).open(path);
            let _ = file.and_then(|f| f.set_modified(time));
        }
    }
}

/// The process group of an agent or check of the run in `dir` that is still there, and which of
/// the two it is. Only meaningful once the run's relay is gone. A process id can be reused, so
/// the start time must be the recorded one.
pub(crate) fn still_running(dir: &Path) -> Option<(u32, &'static str)> {
    [("live.json", "agent"), ("checking.json", "check command")]
        .into_iter()
        .find_map(|(name, what)| {
            let text = std::fs::read_to_string(dir.join(name)).ok()?;
            let v: Value = serde_json::from_str(&text).ok()?;
            // `kill -- -1` would signal everything.
            let pgid = u32::try_from(v["pgid"].as_u64()?).ok().filter(|p| *p > 1)?;
            let recorded = v["pgid_start"].as_str();
            let running = match process_start(pgid) {
                Some((false, start)) => recorded == Some(start.as_str()),
                // What it started can outlive it, in its group.
                Some((true, start)) => recorded == Some(start.as_str()) && group_alive(pgid),
                None => group_alive(pgid),
            };
            running.then_some((pgid, what))
        })
}

/// A short age: `40s`, `12m`, `3h`, `2d`. Same steps as [`ago`].
pub(crate) fn compact_duration(secs: u64) -> String {
    match secs {
        0..=89 => format!("{secs}s"),
        90..=5399 => format!("{}m", secs / 60),
        5400..=129_599 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// Format a stage's agent and acceptance-check times for stage lines.
pub(crate) fn format_stage_times(agent_secs: u64, check_secs: Option<u64>) -> String {
    match check_secs {
        Some(check) => format!("agent {agent_secs}s, check {check}s"),
        None => format!("agent {agent_secs}s"),
    }
}

pub(crate) fn ago(secs: u64) -> String {
    format!("{} ago", compact_duration(now().saturating_sub(secs)))
}

pub(crate) fn one_line(s: &str, max: usize) -> String {
    // A task or an action copied from a stream must not move the cursor.
    let flat: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let one: String = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > max {
        format!(
            "{}...",
            one.chars().take(max.saturating_sub(3)).collect::<String>()
        )
    } else {
        one
    }
}

/// Last component of the repository recorded in `run.json`, safe to print. Empty when unknown.
pub(crate) fn repo_name(run: &Value) -> String {
    Path::new(run["repo"].as_str().unwrap_or(""))
        .file_name()
        .map(|n| one_line(&n.to_string_lossy(), usize::MAX))
        .unwrap_or_default()
}

/// The git common directory of `dir`, which all worktrees of one repository share.
pub(crate) fn common_dir(dir: &Path) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    let out = git(dir, &["rev-parse", "--git-common-dir"]);
    let line = out.lines().next().filter(|l| !l.is_empty())?;
    // Relative to `dir` in a main checkout. An error message is not a path and fails here.
    dir.join(line).canonicalize().ok()
}

/// Which runs belong to the repository of the current directory.
pub(crate) struct Here {
    common: Option<PathBuf>,
    /// By recorded repo, worktree and git directory, so git runs once for each.
    seen: HashMap<[String; 3], bool>,
}

impl Here {
    pub(crate) fn new(cwd: &Path) -> Here {
        Here {
            common: common_dir(cwd),
            seen: HashMap::new(),
        }
    }

    pub(crate) fn in_git(&self) -> bool {
        self.common.is_some()
    }

    pub(crate) fn owns(&mut self, run: &Value) -> bool {
        let Some(common) = &self.common else {
            return false;
        };
        let key =
            ["repo", "worktree", "git_dir"].map(|k| run[k].as_str().unwrap_or("").to_string());
        *self
            .seen
            .entry(key)
            .or_insert_with_key(|[repo, worktree, git_dir]| {
                // The directory relay was started from may be gone (a removed linked worktree).
                let recorded = if Path::new(repo).is_dir() {
                    common_dir(Path::new(repo))
                } else {
                    common_dir(Path::new(worktree))
                        .or_else(|| Path::new(git_dir).canonicalize().ok())
                };
                recorded.as_ref() == Some(common)
            })
    }
}

pub(crate) fn result_word(r: &Value) -> &'static str {
    match (r["finished"].as_bool(), r["accepted"].as_bool()) {
        (Some(true), Some(true)) if r["cautions"].as_array().is_some_and(|c| !c.is_empty()) => {
            "accepted (!)"
        }
        (Some(true), Some(true)) => "accepted",
        (Some(true), _) if r["not_checked"].as_bool() == Some(true) => "not checked",
        (Some(true), _) if r["out_of_usage"].is_object() => "out of usage",
        (Some(true), _) => "not accepted",
        _ if is_interrupted(r) => "interrupted",
        _ => match alive(r) {
            Some(true) => "running",
            Some(false) => "interrupted",
            None => "unfinished",
        },
    }
}

/// The run that went on from `id` with `--resume`, directly or through others: an accepted one,
/// else a running one, else the newest that names `id` itself. `all` is newest first.
pub(crate) fn continuation<'a>(all: &'a [Value], id: &str) -> Option<&'a Value> {
    let mut later: Vec<&Value> = Vec::new();
    let mut parents = vec![id];
    while let Some(parent) = parents.pop() {
        for r in all
            .iter()
            .filter(|r| r["resumed_from"].as_str() == Some(parent))
        {
            let Some(next) = r["id"].as_str() else {
                continue;
            };
            if next != id && !later.iter().any(|l| l["id"] == r["id"]) {
                later.push(r);
                parents.push(next);
            }
        }
    }
    let word = |wanted: &str| {
        later
            .iter()
            .find(|r| result_word(r).starts_with(wanted))
            .copied()
    };
    word("accepted")
        .or_else(|| word("running"))
        .or_else(|| all.iter().find(|r| r["resumed_from"].as_str() == Some(id)))
}

/// The id to show in place of the result of a run that did not get there and was continued.
pub(crate) fn continued_as<'a>(all: &'a [Value], run: &Value) -> Option<&'a str> {
    if matches!(result_word(run), "accepted" | "accepted (!)" | "running") {
        return None;
    }
    continuation(all, run["id"].as_str()?)?["id"].as_str()
}

/// [`result_word`], or where the run was continued.
fn shown_result(all: &[Value], run: &Value) -> String {
    match continued_as(all, run) {
        Some(id) => format!("continued as {}", one_line(id, 200)),
        None => result_word(run).to_string(),
    }
}

/// The record as `--json` prints it.
fn with_continuation(all: &[Value], run: &Value) -> Value {
    let mut out = run.clone();
    if let Some(id) = continued_as(all, run) {
        out["continued_as"] = json!(id);
    }
    out
}

/// One run by exact id, branch name, the id without `relay-`, a unique prefix of an id, or `last`
/// (the newest). An exact id wins when
/// it is also a prefix of another.
pub(crate) enum RunPick<'a> {
    One(&'a Value),
    None,
    Many,
}

pub(crate) fn pick_run<'a>(all: &'a [Value], which: &str) -> RunPick<'a> {
    // The branch name (`relay/<n>`) and the bare `<n>` name a run too.
    let named = match which.strip_prefix("relay/") {
        Some(n) => format!("relay-{n}"),
        None => which.to_string(),
    };
    let bare = format!("relay-{which}");
    let which = if all.iter().any(|r| r["id"].as_str() == Some(bare.as_str())) {
        bare.as_str()
    } else {
        named.as_str()
    };
    let picked: Vec<&Value> = if which == "last" {
        all.iter().take(1).collect()
    } else {
        all.iter()
            .filter(|r| r["id"].as_str() == Some(which))
            .collect::<Vec<_>>()
            .into_iter()
            .chain(all.iter().filter(|r| {
                r["id"]
                    .as_str()
                    .is_some_and(|i| i.starts_with(which) && i != which)
            }))
            .collect()
    };
    match picked.as_slice() {
        [one] => RunPick::One(one),
        [first, ..] if first["id"].as_str() == Some(which) => RunPick::One(first),
        [] => RunPick::None,
        _ => RunPick::Many,
    }
}

/// The reviews of the work of stage `after`, and the findings of the run's last one when it has
/// any: nothing has shown them repaired.
fn write_reviews<W: Write>(w: &mut W, dir: &Path, run: &Value, after: u64) {
    let Some(reviews) = run["reviews"].as_array() else {
        return;
    };
    for (i, review) in reviews.iter().enumerate() {
        if review["after_stage"].as_u64() != Some(after) {
            continue;
        }
        let _ = writeln!(w, "{}", relay_review::line(review));
        if i + 1 == reviews.len() && review["verdict"].as_str() == Some("changes") {
            let found = review["log"]
                .as_str()
                .and_then(|name| relay_review::logged_findings(&dir.join(name)));
            for line in relay_review::first_lines(&found.unwrap_or_default()) {
                let _ = writeln!(w, "{line}");
            }
        }
    }
}

/// `pipishrimp relay-log`: with no `which`, a list of recent runs; with a run id (or a unique
/// start of one, or `last`), that run's stages and the end of each failed stage's agent log.
/// `here` limits the list to the repository of `cwd`.
pub fn show<W: Write>(
    w: &mut W,
    root: &Path,
    cwd: &Path,
    which: Option<&str>,
    here: bool,
    json_out: bool,
) -> i32 {
    let mut all = match try_runs(root) {
        Ok(all) => all,
        Err(e) => {
            eprintln!("relay-log: cannot read {}: {e}", root.display());
            return 2;
        }
    };
    let Some(which) = which else {
        if here {
            let mut this = Here::new(cwd);
            if !this.in_git() {
                eprintln!("relay-log: --here needs a git repository");
                return 2;
            }
            all.retain(|r| this.owns(r));
        }
        // Records past the newest KEEP_RUNS still exist when their worktree does. The list
        // stays short; the count is what tells the user to run relay-clean.
        if json_out {
            let listed: Vec<Value> = all
                .iter()
                .take(KEEP_RUNS)
                .map(|r| with_continuation(&all, r))
                .collect();
            let _ = writeln!(w, "{}", Value::Array(listed));
            return 0;
        }
        if all.is_empty() && here {
            let _ = writeln!(w, "no relay runs recorded for this repository");
            return 0;
        }
        if all.is_empty() {
            let _ = writeln!(w, "no relay runs recorded yet ({})", root.display());
            return 0;
        }
        for r in all.iter().take(KEEP_RUNS) {
            let chain = r["chain"]
                .as_array()
                .map(|c| {
                    c.iter()
                        .filter_map(|x| x.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            let repo = repo_name(r);
            let _ = writeln!(
                w,
                "{}  {:>8}  {:<12} {:<22} {:<16} {}",
                r["id"].as_str().unwrap_or("?"),
                ago(r["started"].as_u64().unwrap_or(0)),
                shown_result(&all, r),
                one_line(&chain, usize::MAX),
                if repo.is_empty() { "-" } else { &repo },
                one_line(r["task"].as_str().unwrap_or(""), 50)
            );
        }
        let older: Vec<&str> = all
            .iter()
            .skip(KEEP_RUNS)
            .filter(|r| worktree_exists(r))
            .filter_map(|r| r["id"].as_str())
            .collect();
        // Only what `relay-clean` would take without options.
        let older_with_worktree = if older.is_empty() {
            0
        } else {
            crate::relay_clean::plan(root, crate::relay_clean::DEFAULT_DAYS)
                .iter()
                .filter(|p| p.remove_worktree.is_some() && older.contains(&p.id.as_str()))
                .count()
        };
        if older_with_worktree > 0 {
            let (runs_word, have) = if older_with_worktree == 1 {
                ("run", "has")
            } else {
                ("runs", "have")
            };
            let _ = writeln!(
                w,
                "{older_with_worktree} older {runs_word} still {have} a worktree. `pipishrimp relay-clean` removes them."
            );
        }
        return 0;
    };
    let r = match pick_run(&all, which) {
        RunPick::One(r) => r,
        RunPick::None => {
            let _ = writeln!(w, "relay-log: no run matches `{which}`");
            return 1;
        }
        RunPick::Many => {
            let _ = writeln!(w, "relay-log: `{which}` matches more than one run");
            return 1;
        }
    };
    if json_out {
        let _ = writeln!(w, "{}", with_continuation(&all, r));
        return 0;
    }
    let dir = root.join(r["id"].as_str().unwrap_or(""));
    let version = r["version"]
        .as_str()
        .map(|v| format!("  version {}", one_line(v, 40)))
        .unwrap_or_default();
    let _ = writeln!(
        w,
        "run      {}  ({}){version}",
        r["id"].as_str().unwrap_or("?"),
        shown_result(&all, r)
    );
    if let Some(from) = r["resumed_from"].as_str().filter(|s| !s.is_empty()) {
        let _ = writeln!(w, "resumed from {}", one_line(from, 200));
    }
    let _ = writeln!(
        w,
        "task     {}",
        one_line(r["task"].as_str().unwrap_or(""), 200)
    );
    let _ = writeln!(w, "accept   {}", r["accept"].as_str().unwrap_or("(none)"));
    if let Some(host) = r["accept_host"].as_str().filter(|s| !s.is_empty()) {
        let _ = writeln!(w, "check on {}", one_line(host, 200));
    }
    if let Some(err) = r["accept_error"].as_str().filter(|s| !s.is_empty()) {
        let _ = writeln!(
            w,
            "error    check could not run: {}",
            one_line(&printable(err), 200)
        );
    }
    let _ = writeln!(
        w,
        "branch   {}   base {}",
        r["branch"].as_str().unwrap_or("?"),
        r["base"].as_str().unwrap_or("?")
    );
    let _ = writeln!(w, "worktree {}", r["worktree"].as_str().unwrap_or("?"));
    if let Some(info) = r["out_of_usage"].as_object() {
        let agent = one_line(
            info.get("agent").and_then(Value::as_str).unwrap_or("?"),
            usize::MAX,
        );
        let msg = one_line(
            &printable(info.get("message").and_then(Value::as_str).unwrap_or("")),
            200,
        );
        let reset = info
            .get("resets_at")
            .and_then(Value::as_i64)
            .and_then(pipishrimp_core::agent_stream::format_local_datetime)
            .map(|t| format!(", resets {t}"))
            .unwrap_or_default();
        let _ = writeln!(w, "usage    {agent} ran out of usage ({msg}{reset})");
    }
    if let Some(info) = r["unproven"].as_object() {
        let word = |key: &str| one_line(info.get(key).and_then(Value::as_str).unwrap_or("?"), 200);
        let _ = writeln!(
            w,
            "check    not finished: {} {}; the check also passed before any agent ran",
            word("agent"),
            word("how")
        );
    }
    if let Some(list) = r["cautions"].as_array() {
        for c in list {
            if let Some(text) = c.as_str() {
                let _ = writeln!(w, "check    {text}");
            }
        }
    }
    write_reviews(w, &dir, r, 0);
    for s in r["stages"].as_array().into_iter().flatten() {
        let mut repair_note = s["after_review"]
            .as_u64()
            .map_or_else(String::new, |n| format!(" (after review {n})"));
        if let (Some(round), Some(max)) = (s["repair"].as_u64(), s["repair_max"].as_u64()) {
            repair_note.push_str(&format!(" (repair {round}/{max})"));
        }
        let verdict = if s["interrupted"].as_bool() == Some(true) {
            // The words relay printed: was the check itself cut off, or never started?
            let how = s["how"].as_str().unwrap_or("");
            if how.ends_with("(acceptance interrupted)") {
                "interrupted".to_string()
            } else {
                "skipped".to_string()
            }
        } else if s["not_checked"].as_bool() == Some(true) {
            "not checked".to_string()
        } else if s["unproven"].as_bool() == Some(true) {
            "PASSED, but it also passed before any agent ran".to_string()
        } else if s["accepted"].as_bool() == Some(true) {
            "PASSED".to_string()
        } else if s["passed_not_taken"].as_bool() == Some(true) {
            "PASSED, but the work is not on the relay branch".to_string()
        } else if let Some(why) = s["accept_unavailable"].as_str().filter(|s| !s.is_empty()) {
            format!("UNAVAILABLE ({})", one_line(&printable(why), 120))
        } else if let Some(why) = s["accept_error"].as_str().filter(|s| !s.is_empty()) {
            format!("could not run ({})", one_line(&printable(why), 120))
        } else if s["accept_timed_out"].as_bool() == Some(true) {
            "FAILED (stopped at the time limit; see --accept-timeout)".to_string()
        } else {
            "FAILED".to_string()
        };
        let times = match s["agent_secs"].as_u64() {
            Some(agent_secs) => format_stage_times(agent_secs, s["check_secs"].as_u64()),
            None => format!("{}s", s["secs"]),
        };
        let _ = writeln!(
            w,
            "stage {}  {:<13}{repair_note} {}, {times}, {} file(s) changed, acceptance: {verdict}{}",
            s["n"],
            one_line(s["agent"].as_str().unwrap_or("?"), usize::MAX),
            printable(s["how"].as_str().unwrap_or("?")),
            s["files"],
            s["usage_limit"]
                .as_str()
                .map(|l| {
                    if s["out_of_usage"].as_bool() == Some(true) {
                        format!("  (out of usage: \"{}\")", printable(l))
                    } else {
                        format!("  (looks like a usage limit: \"{}\")", printable(l))
                    }
                })
                .unwrap_or_default()
        );
        if let Some(reason) = s["reason"].as_str() {
            let _ = writeln!(
                w,
                "  note: {} said: {}",
                one_line(s["agent"].as_str().unwrap_or("?"), usize::MAX),
                one_line(&printable(reason), 200)
            );
        }
        if let Some(note) = s["settle_note"].as_str() {
            let _ = writeln!(w, "  {}", one_line(&printable(note), 400));
        }
        if s["accepted"].as_bool() != Some(true) {
            for key in ["agent_log", "accept_log"] {
                let Some(name) = s[key].as_str() else {
                    continue;
                };
                let Ok(text) = std::fs::read_to_string(dir.join(name)) else {
                    continue;
                };
                let text = printable(&text);
                let lines: Vec<&str> = text.lines().collect();
                let from = lines.len().saturating_sub(12);
                if !lines.is_empty() {
                    let _ = writeln!(w, "  -- end of {name}:");
                    for l in &lines[from..] {
                        let _ = writeln!(w, "  | {l}");
                    }
                }
            }
        }
        write_reviews(w, &dir, r, s["n"].as_u64().unwrap_or(0));
    }
    if r["logs_pruned"].as_bool() == Some(true) {
        let _ = writeln!(w, "logs     removed (older runs keep only run.json)");
    } else {
        let _ = writeln!(w, "logs     {}", dir.display());
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(task: &str) -> Value {
        json!({
            "task": task,
            "chain": ["agy"],
            "accept": "true",
            "branch": "relay/1-2-0",
            "base": "abc",
            "worktree": "/no/such/worktree",
        })
    }

    #[test]
    fn a_run_is_recorded_stage_by_stage_and_listed() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/1-2-0", meta("fix it")).unwrap();
        assert!(log.dir().ends_with("relay-1-2-0"));
        let before = now();
        log.stage(
            1,
            "all done",
            "boom",
            "grep failed",
            json!({"agent":"agy","how":"exit 1","secs":3,"files":0,"accepted":false}),
        );
        let after = now();
        log.stage(2, "", "", "", json!({"agent":"codex","ended_at":12345}));
        // a run that is still going is already on disk
        assert_eq!(runs(root.path()).len(), 1);
        log.finish(false);
        let agent = std::fs::read_to_string(log.dir().join("stage1.agent.log")).unwrap();
        assert!(
            agent.contains("all done")
                && agent.contains("--- stderr ---")
                && agent.contains("boom")
        );
        assert_eq!(
            std::fs::read_to_string(log.dir().join("stage1.accept.log")).unwrap(),
            "grep failed"
        );
        let r = &runs(root.path())[0];
        assert_eq!(r["finished"], true);
        assert_eq!(r["accepted"], false);
        assert_eq!(r["stages"][0]["agent"], "agy");
        let ended_at = r["stages"][0]["ended_at"].as_u64().unwrap();
        assert!((before..=after).contains(&ended_at));
        assert_eq!(r["stages"][1]["ended_at"], 12345);
        assert_eq!(r["task"], "fix it");
    }

    #[test]
    fn continue_command_adds_detach_only_when_detached() {
        let fg = json!({ "id": "relay-1-0-0", "stages": [] });
        assert_eq!(
            continue_command(&fg).as_deref(),
            Some("Continue:  pipishrimp relay --resume relay-1-0-0")
        );
        let det = json!({
            "id": "relay-2-0-0",
            "detached": true,
            "stage_timeout": 300,
            "stages": [{ "timed_out": true }],
        });
        assert_eq!(
            continue_command(&det).as_deref(),
            Some("Continue:  pipishrimp relay --resume relay-2-0-0 --detach --stage-timeout 600")
        );
    }

    #[test]
    fn continue_command_adds_accept_timeout_when_last_check_timed_out() {
        let run = json!({
            "id": "relay-3-0-0",
            "detached": true,
            "stage_timeout": 300,
            "accept_timeout": 120,
            "stages": [{ "timed_out": true, "accept_timed_out": true }],
        });
        assert_eq!(
            continue_command(&run).as_deref(),
            Some(
                "Continue:  pipishrimp relay --resume relay-3-0-0 --detach --stage-timeout 600 --accept-timeout 240"
            )
        );
        assert_eq!(
            accept_timeout_flag(&run).as_deref(),
            Some(" --accept-timeout 240")
        );

        let cleared = json!({
            "id": "relay-3-0-0",
            "accept_timeout": 120,
            "stages": [
                { "accept_timed_out": true },
                { "accept_timed_out": false },
            ],
        });
        assert_eq!(accept_timeout_flag(&cleared), None);
        assert_eq!(
            continue_command(&cleared).as_deref(),
            Some("Continue:  pipishrimp relay --resume relay-3-0-0")
        );

        for skipped in [
            json!({ "interrupted": true, "accept_timed_out": false }),
            json!({ "not_checked": true, "accept_timed_out": false }),
            json!({ "could_not_work": true, "accept_timed_out": false }),
        ] {
            let after_timeout = json!({
                "id": "relay-3-0-0",
                "accept_timeout": 120,
                "stages": [
                    { "accept_timed_out": true },
                    skipped,
                ],
            });
            assert_eq!(
                accept_timeout_flag(&after_timeout).as_deref(),
                Some(" --accept-timeout 240"),
                "{after_timeout}"
            );
            assert_eq!(
                continue_command(&after_timeout).as_deref(),
                Some("Continue:  pipishrimp relay --resume relay-3-0-0 --accept-timeout 240")
            );
        }

        let cleared_then_interrupted = json!({
            "id": "relay-3-0-0",
            "accept_timeout": 120,
            "stages": [
                { "accept_timed_out": true },
                { "accept_timed_out": false },
                { "interrupted": true, "accept_timed_out": false },
            ],
        });
        assert_eq!(accept_timeout_flag(&cleared_then_interrupted), None);

        let only_skipped = json!({
            "id": "relay-3-0-0",
            "accept_timeout": 120,
            "stages": [
                { "interrupted": true, "accept_timed_out": false },
            ],
        });
        assert_eq!(accept_timeout_flag(&only_skipped), None);

        let could_not_work_timed_out = json!({
            "id": "relay-3-0-0",
            "accept_timeout": 120,
            "stages": [
                { "accept_timed_out": false },
                { "could_not_work": true, "accept_timed_out": true },
            ],
        });
        assert_eq!(
            accept_timeout_flag(&could_not_work_timed_out).as_deref(),
            Some(" --accept-timeout 240")
        );
    }

    #[cfg(unix)]
    #[test]
    fn logs_are_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/9-9-0", meta("t")).unwrap();
        log.stage(1, "x", "", "y", json!({}));
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(log.dir()), 0o700);
        assert_eq!(mode(&log.dir().join("run.json")), 0o600);
        assert_eq!(mode(&log.dir().join("stage1.agent.log")), 0o600);
    }

    #[test]
    fn only_the_newest_runs_are_kept_and_foreign_directories_are_never_touched() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("not-ours")).unwrap();
        std::fs::write(root.path().join("not-ours/keep.txt"), "x").unwrap();
        for i in 0..KEEP_RUNS + 5 {
            let id = format!("relay/{i}-1-0");
            let mut log = RunLog::create(root.path(), &id, meta("t")).unwrap();
            // distinct, increasing start times without sleeping. A dead pid, so the
            // "still running" exception does not keep every one of these.
            log.run["started"] = json!(1_000 + i as u64);
            log.run["pid"] = json!(0x7fff_fff0_u32);
            // A run that ended less than two days ago would be kept too.
            log.run["ended"] = json!(now() - 3 * 86_400);
            log.save();
        }
        let ids: Vec<String> = runs(root.path())
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids.len(), KEEP_RUNS);
        assert_eq!(ids[0], format!("relay-{}-1-0", KEEP_RUNS + 4));
        assert!(!ids.contains(&"relay-0-1-0".to_string()));
        assert!(root.path().join("not-ours/keep.txt").is_file());
    }

    #[test]
    fn a_record_that_cannot_be_written_is_remembered_until_a_write_works() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/8-8-0", meta("t")).unwrap();
        assert!(log.save_error().is_none());
        let blocker = log.dir().join("run.json.tmp");
        std::fs::create_dir(&blocker).unwrap();
        log.set("a", json!(1));
        assert!(log.save_error().is_some());
        std::fs::remove_dir(&blocker).unwrap();
        log.finish(true);
        assert!(log.save_error().is_none());
    }

    #[test]
    fn a_run_is_named_by_branch_or_number_and_last_is_the_later_id() {
        let root = tempfile::tempdir().unwrap();
        for id in ["relay/7-1-9", "relay/7-1-10"] {
            let mut log = RunLog::create(root.path(), id, meta("t")).unwrap();
            log.run["started"] = json!(1_000);
            log.save();
        }
        let all = runs(root.path());
        for (which, id) in [
            ("last", "relay-7-1-10"),
            ("relay/7-1-9", "relay-7-1-9"),
            ("7-1-9", "relay-7-1-9"),
        ] {
            let RunPick::One(r) = pick_run(&all, which) else {
                panic!("{which}");
            };
            assert_eq!(r["id"], id, "{which}");
        }
    }

    #[test]
    fn a_huge_log_keeps_only_its_end() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/3-3-0", meta("t")).unwrap();
        let big = format!("START{}END", "x".repeat(MAX_LOG_CHARS + 100));
        log.stage(1, &big, "", "", json!({}));
        let text = std::fs::read_to_string(log.dir().join("stage1.agent.log")).unwrap();
        assert!(
            text.contains("earlier output cut") && text.ends_with("END") && !text.contains("START")
        );
    }

    #[test]
    fn usage_limit_messages_are_recognised_and_ordinary_output_is_not() {
        assert_eq!(
            usage_limit_line("working\nError: you have reached your usage limit. Resets at 5pm.\n")
                .unwrap(),
            "Error: you have reached your usage limit. Resets at 5pm."
        );
        assert!(usage_limit_line("HTTP 429 Too Many Requests").is_some());
        assert!(usage_limit_line("compiled 3 files, all tests pass").is_none());
    }

    #[test]
    fn a_limit_in_a_line_of_printed_json_is_only_its_string() {
        let line = r#"  "message": "API error (status 402 Payment Required): Grok Build usage balance exhausted","#;
        assert_eq!(
            usage_limit_line(line).as_deref(),
            Some("API error (status 402 Payment Required): Grok Build usage balance exhausted")
        );
        assert_eq!(
            usage_limit_line(r#""error": "usage limit\nreached""#).as_deref(),
            Some("usage limit reached")
        );
    }

    #[test]
    fn a_record_names_the_version_that_wrote_it() {
        let root = tempfile::tempdir().unwrap();
        RunLog::create(root.path(), "relay/6-6-0", meta("t")).unwrap();
        let version = env!("CARGO_PKG_VERSION");
        let run = read_json(&root.path().join("relay-6-6-0/run.json"));
        assert_eq!(run["version"], version);
        let mut out = Vec::new();
        show(
            &mut out,
            root.path(),
            Path::new(""),
            Some("last"),
            false,
            false,
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(&format!("  version {version}\n")), "{text}");
    }

    #[test]
    fn show_lists_runs_and_details_one_with_the_end_of_failed_logs() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/5-5-0", meta("make it work")).unwrap();
        log.stage(1, "", "usage limit hit", "", json!({"agent":"agy","how":"exit 1","secs":1,"files":0,"accepted":false,"usage_limit":"usage limit hit"}));
        log.finish(false);
        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, false),
            0
        );
        let list = String::from_utf8(out).unwrap();
        assert!(
            list.contains("relay-5-5-0")
                && list.contains("not accepted")
                && list.contains("make it work")
        );
        for which in ["last", "relay-5-5-0", "relay-5"] {
            let mut out = Vec::new();
            assert_eq!(
                show(
                    &mut out,
                    root.path(),
                    Path::new(""),
                    Some(which),
                    false,
                    false
                ),
                0,
                "{which}"
            );
            let text = String::from_utf8(out).unwrap();
            assert!(
                text.contains("looks like a usage limit") && text.contains("| usage limit hit"),
                "{text}"
            );
        }
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("nope"),
                false,
                false
            ),
            1
        );
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("last"),
                false,
                true
            ),
            0
        );
        assert!(serde_json::from_slice::<Value>(&out).is_ok());
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn create_records_this_process_and_a_missing_pid_stays_unfinished() {
        let root = tempfile::tempdir().unwrap();
        let log = RunLog::create(root.path(), "relay/1-1-1", meta("t")).unwrap();
        let run = read_json(&log.dir().join("run.json"));
        assert_eq!(run["pid"].as_u64(), Some(u64::from(std::process::id())));
        assert_eq!(result_word(&json!({"finished": false})), "unfinished");
        assert_eq!(
            result_word(&json!({"finished": true, "accepted": true, "cautions": []})),
            "accepted"
        );
        assert_eq!(
            result_word(&json!({
                "finished": true,
                "accepted": true,
                "cautions": ["the diff is empty"]
            })),
            "accepted (!)"
        );
        assert_eq!(
            result_word(&json!({
                "finished": true,
                "accepted": false,
                "cautions": ["the diff is empty"]
            })),
            "not accepted"
        );
    }

    #[cfg(unix)]
    #[test]
    fn alive_is_this_process_and_not_an_impossible_pid() {
        let root = tempfile::tempdir().unwrap();
        let log = RunLog::create(root.path(), "relay/1-1-2", meta("t")).unwrap();
        let run = read_json(&log.dir().join("run.json"));
        assert_eq!(alive(&run), Some(true));
        assert_eq!(result_word(&run), "running");
        let dead = json!({"finished": false, "pid": 0x7fff_fff0_u32});
        assert_eq!(alive(&dead), Some(false));
        assert_eq!(result_word(&dead), "interrupted");
        assert_eq!(alive(&json!({"finished": false})), None);
    }

    #[test]
    fn cautions_are_printed_on_the_run_and_mark_an_accepted_result() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/4-4-0", meta("t")).unwrap();
        log.set(
            "cautions",
            json!(["the diff is empty", "acceptance was already green"]),
        );
        log.finish(true);
        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, false),
            0
        );
        let list = String::from_utf8(out).unwrap();
        assert!(list.contains("accepted (!)"), "{list}");
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("last"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("check    the diff is empty")
                && text.contains("check    acceptance was already green")
                && text.contains("accepted (!)"),
            "{text}"
        );
    }

    #[test]
    fn a_stage_streams_events_and_live_json_then_both_ends_clear_it() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/2-2-0", meta("t")).unwrap();
        let mut live = log.start_stage(1, "cursor-agent", Some("gpt"));
        let live_path = log.dir().join("live.json");
        let events = log.dir().join("stage1.events.jsonl");
        let v = read_json(&live_path);
        assert_eq!(v["stage"], 1);
        assert_eq!(v["agent"], "cursor-agent");
        assert_eq!(v["model"], "gpt");
        assert_eq!(v["tool_calls"], 0);
        assert!(v["last_action"].is_null());
        assert!(v["action_since"].is_null());
        assert_eq!(v["started"], v["last_event"]);
        let keys: std::collections::BTreeSet<_> = v.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            [
                "action_since",
                "agent",
                "last_action",
                "last_event",
                "model",
                "stage",
                "started",
                "tool_calls"
            ]
            .into_iter()
            .map(str::to_string)
            .collect()
        );
        live.line("{\"type\":\"tool\"}", Some("shell: cargo test"), 1);
        live.line("more", Some("shell: cargo test"), 2);
        let v = read_json(&live_path);
        // same action inside the same second: the second line is kept, the snapshot is not
        assert_eq!(v["tool_calls"].as_u64(), Some(1));
        assert_eq!(v["last_action"], "shell: cargo test");
        live.line("edit", Some("edit: src/a.rs"), 3);
        let v = read_json(&live_path);
        assert_eq!(v["tool_calls"].as_u64(), Some(3));
        assert_eq!(v["last_action"], "edit: src/a.rs");
        let text = std::fs::read_to_string(&events).unwrap();
        assert_eq!(text, "{\"type\":\"tool\"}\nmore\nedit\n");
        assert!(!live_path.with_file_name("live.json.tmp").exists());
        log.stage(1, "done", "", "ok", json!({"agent": "cursor-agent"}));
        assert!(!live_path.exists());
        assert!(events.is_file());
        let mut again = log.start_stage(2, "agy", None);
        again.line("hi\n", None, 0);
        assert_eq!(
            std::fs::read_to_string(log.dir().join("stage2.events.jsonl")).unwrap(),
            "hi\n"
        );
        let v = read_json(&live_path);
        assert!(v["model"].is_null());
        log.finish(false);
        assert!(!live_path.exists());
    }

    #[test]
    fn live_json_is_rewritten_at_most_once_a_second_until_the_action_changes() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/2-2-1", meta("t")).unwrap();
        let mut live = log.start_stage(1, "agy", None);
        live.line("one", Some("shell: cargo test"), 1);
        let first = read_json(&log.dir().join("live.json"))["last_event"]
            .as_u64()
            .unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        live.line("two", Some("shell: cargo test"), 4);
        let v = read_json(&log.dir().join("live.json"));
        assert_eq!(v["tool_calls"].as_u64(), Some(4));
        assert!(v["last_event"].as_u64().unwrap() > first);
    }

    #[test]
    fn events_stop_after_eight_mibibytes_but_live_json_still_updates() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/8-8-8", meta("t")).unwrap();
        let mut live = log.start_stage(2, "agy", None);
        let chunk = "y".repeat(1024 * 1024);
        for i in 0..8 {
            live.line(&chunk, Some("shell: x"), i);
        }
        live.line("SENTINEL", Some("edit: src/a.rs"), 99);
        let path = log.dir().join("stage2.events.jsonl");
        let len = std::fs::metadata(&path).unwrap().len();
        assert!(len > 6 << 20, "{len}");
        assert!(len < (8 << 20) + chunk.len() as u64 + 8, "{len}");
        let tail = {
            let file = std::fs::read(&path).unwrap();
            let start = file.len().saturating_sub(64);
            String::from_utf8_lossy(&file[start..]).into_owned()
        };
        assert!(!tail.contains("SENTINEL"), "{tail}");
        let v = read_json(&log.dir().join("live.json"));
        assert_eq!(v["last_action"], "edit: src/a.rs");
        assert_eq!(v["tool_calls"].as_u64(), Some(99));
    }

    #[cfg(unix)]
    #[test]
    fn live_files_are_private_and_an_alive_run_is_not_pruned() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let clock = now();
        let mut old = RunLog::create(root.path(), "relay/0-0-1", meta("still going")).unwrap();
        old.run["started"] = json!(clock);
        old.save();
        let mut live = old.start_stage(1, "agy", None);
        live.line("x", Some("shell: true"), 1);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&old.dir().join("live.json")), 0o600);
        assert_eq!(mode(&old.dir().join("stage1.events.jsonl")), 0o600);
        for i in 0..KEEP_RUNS + 3 {
            let mut log =
                RunLog::create(root.path(), &format!("relay/{i}-9-9"), meta("t")).unwrap();
            log.run["started"] = json!(clock + 100 + i as u64);
            log.run["pid"] = json!(0x7fff_fff0_u32);
            // A run that ended less than two days ago would be kept too.
            log.run["ended"] = json!(now() - 3 * 86_400);
            log.save();
        }
        let ids: Vec<String> = runs(root.path())
            .iter()
            .filter_map(|r| r["id"].as_str().map(str::to_string))
            .collect();
        assert!(ids.contains(&"relay-0-0-1".to_string()), "{ids:?}");
        assert!(ids.len() > KEEP_RUNS, "{ids:?}");
        assert!(!ids.contains(&"relay-0-9-9".to_string()), "{ids:?}");
    }

    #[test]
    fn one_line_replaces_control_characters_with_spaces() {
        assert_eq!(one_line("fix\nit\tnow", 50), "fix it now");
        assert_eq!(
            one_line("shell:\u{1b}cargo\u{0}test", 80),
            "shell: cargo test"
        );
        assert_eq!(one_line("agy\u{7}cursor", 40), "agy cursor");
        assert_eq!(one_line("abcdef", 5), "ab...");
        assert_eq!(one_line("\u{1}\u{2}", 10), "");
    }

    #[test]
    fn relay_log_prints_task_chain_and_agent_without_control_characters() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(
            root.path(),
            "relay/7-7-0",
            json!({
                "task": "fix\u{1}it\nnow",
                "chain": ["agy\nclaude", "grok"],
                "accept": "true",
                "branch": "b",
                "base": "abc",
                "worktree": "/w",
            }),
        )
        .unwrap();
        log.stage(
            1,
            "out",
            "",
            "",
            json!({
                "agent": "cursor\u{7}agent",
                "how": "exit 1",
                "secs": 1,
                "files": 0,
                "accepted": false,
            }),
        );
        log.finish(false);
        let stored = read_json(&log.dir().join("run.json"));
        assert!(stored["stages"][0]["agent"]
            .as_str()
            .unwrap()
            .contains('\u{7}'));
        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, false),
            0
        );
        let list = String::from_utf8(out).unwrap();
        assert!(list.contains("fix it now"), "{list}");
        assert!(list.contains("agy claude,grok"), "{list}");
        assert!(
            list.chars().all(|c| c == '\n' || !c.is_control()),
            "{list:?}"
        );
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("last"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("cursor agent"), "{text}");
        assert!(text.contains("fix it now"), "{text}");
        assert!(
            text.chars().all(|c| c == '\n' || !c.is_control()),
            "{text:?}"
        );
    }

    #[test]
    fn action_since_tracks_the_action_and_thinking_lines_are_not_stored() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/2-3-0", meta("t")).unwrap();
        let mut live = log.start_stage(1, "cursor-agent", None);
        let path = log.dir().join("live.json");
        assert!(read_json(&path)["action_since"].is_null());
        live.line(
            r#"{"type":"thinking","text":"secret plan"}"#,
            Some("shell: cargo test"),
            1,
        );
        let since = read_json(&path)["action_since"].as_u64().unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        live.line(
            r#"{"type": "thinking", "text":"still secret"}"#,
            Some("shell: cargo test"),
            4,
        );
        let v = read_json(&path);
        assert_eq!(v["action_since"].as_u64(), Some(since));
        assert!(v["last_event"].as_u64().unwrap() > since);
        assert_eq!(v["tool_calls"].as_u64(), Some(4));
        let nested = r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hidden"}]}}"#;
        live.line(nested, Some("edit: src/a.rs"), 5);
        live.line(
            r#"{"type":"thinking_delta","text":"keep me"}"#,
            Some("edit: src/a.rs"),
            5,
        );
        let events = std::fs::read_to_string(log.dir().join("stage1.events.jsonl")).unwrap();
        assert!(!events.contains("secret plan"), "{events}");
        assert!(!events.contains("still secret"), "{events}");
        assert!(events.contains("\"type\":\"assistant\""), "{events}");
        assert!(events.contains("hidden"), "{events}");
        assert!(events.contains("keep me"), "{events}");
        let v = read_json(&path);
        assert!(v["action_since"].as_u64().unwrap() > since);
        assert_eq!(v["last_action"], "edit: src/a.rs");
    }

    #[test]
    fn dropping_the_stage_removes_live_json_and_a_killed_relay_keeps_it() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/2-9-0", meta("t")).unwrap();
        let live_path = log.dir().join("live.json");
        let events = log.dir().join("stage1.events.jsonl");
        {
            let mut live = log.start_stage(1, "agy", None);
            live.line("x", Some("shell: cargo test"), 1);
            assert!(live_path.is_file());
        }
        assert!(
            !live_path.exists(),
            "drop removes live.json so status says the result is being checked"
        );
        assert!(
            events.is_file(),
            "events stay; only live.json is the stage handle"
        );
        let checking = read_json(&log.dir().join("checking.json"));
        assert_eq!(checking["stage"], 1);
        assert_eq!(checking["agent"], "agy");
        assert!(checking["model"].is_null());
        assert!(checking["last_event"].as_u64().is_some());
        assert_eq!(checking["last_action"], "shell: cargo test");
        let keys: std::collections::BTreeSet<_> =
            checking.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            ["agent", "last_action", "last_event", "model", "stage"]
                .into_iter()
                .map(str::to_string)
                .collect()
        );

        log.stage(1, "done", "", "ok", json!({}));
        assert!(
            !log.dir().join("checking.json").exists(),
            "stage() drops the checking note once the result is recorded"
        );

        {
            let mut again = log.start_stage(2, "agy", None);
            again.line("y", Some("edit: a.rs"), 1);
        }
        assert_eq!(
            read_json(&log.dir().join("checking.json"))["last_action"],
            "edit: a.rs"
        );
        log.finish(false);
        assert!(!log.dir().join("checking.json").exists());

        let live = log.start_stage(3, "agy", None);
        assert!(log.dir().join("live.json").is_file());
        // A killed relay does not run Drop, so it never writes checking.json either.
        std::mem::forget(live);
        assert!(log.dir().join("live.json").is_file());
        assert!(log.dir().join("stage3.events.jsonl").is_file());
        assert!(!log.dir().join("checking.json").exists());
    }

    fn write_run(
        root: &Path,
        id: &str,
        started: u64,
        worktree: &str,
        finished: bool,
        pid: Option<u64>,
        logs_pruned: bool,
    ) {
        let dir = root.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let mut v = json!({
            "id": id,
            "started": started,
            "finished": finished,
            "accepted": Value::Null,
            "stages": [],
            "worktree": worktree,
            "task": "t",
            "chain": ["agy"],
            "branch": format!("relay/{id}"),
            "repo": "/repo",
            "base": "abc",
        });
        if let Some(pid) = pid {
            v["pid"] = json!(pid);
        }
        if logs_pruned {
            v["logs_pruned"] = json!(true);
        }
        std::fs::write(
            dir.join("run.json"),
            serde_json::to_string_pretty(&v).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn prune_strips_logs_when_the_worktree_remains_and_drops_the_record_when_it_is_gone() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let wt_s = wt.path().to_string_lossy().to_string();
        write_run(root.path(), "old-kept", 1, &wt_s, true, None, false);
        let old = root.path().join("old-kept");
        std::fs::write(old.join("stage1.agent.log"), "secret").unwrap();
        std::fs::write(old.join("stage1.events.jsonl"), "{}\n").unwrap();
        std::fs::write(old.join("live.json"), "{}").unwrap();
        age_file(&old.join("run.json"), 3 * 86_400);
        for i in 0..KEEP_RUNS {
            write_run(
                root.path(),
                &format!("new-{i:02}"),
                100 + i as u64,
                "/no/such",
                true,
                None,
                false,
            );
        }
        prune(root.path(), KEEP_RUNS);
        let v = read_json(&old.join("run.json"));
        assert_eq!(v["logs_pruned"], true);
        assert!(!old.join("stage1.agent.log").exists());
        assert!(!old.join("stage1.events.jsonl").exists());
        assert!(!old.join("live.json").exists());
        assert_eq!(runs(root.path()).len(), KEEP_RUNS + 1);
        assert!(wt.path().is_dir());

        // Already stripped: prune must not walk the directory again.
        std::fs::write(old.join("sentinel.log"), "x").unwrap();
        prune(root.path(), KEEP_RUNS);
        assert!(old.join("sentinel.log").is_file());
        assert_eq!(read_json(&old.join("run.json"))["logs_pruned"], true);

        std::fs::remove_dir_all(wt.path()).unwrap();
        prune(root.path(), KEEP_RUNS);
        assert!(!old.exists(), "worktree gone, so the stripped record goes");
        assert_eq!(runs(root.path()).len(), KEEP_RUNS);
    }

    #[test]
    fn prune_keeps_a_recent_unfinished_run_when_the_process_cannot_be_checked() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let wt_s = wt.path().to_string_lossy().to_string();
        let clock = now();
        write_run(
            root.path(),
            "recent-unknown",
            clock.saturating_sub(60),
            &wt_s,
            false,
            None,
            false,
        );
        write_run(
            root.path(),
            "old-unknown",
            clock.saturating_sub(3 * 86_400),
            &wt_s,
            false,
            None,
            false,
        );
        std::fs::write(root.path().join("recent-unknown/stage1.agent.log"), "keep").unwrap();
        std::fs::write(root.path().join("old-unknown/stage1.agent.log"), "strip").unwrap();
        // `started` is three days ago, but the file was just written. mtime, not `started`.
        write_run(
            root.path(),
            "old-start-fresh",
            clock.saturating_sub(3 * 86_400),
            &wt_s,
            false,
            None,
            false,
        );
        std::fs::write(
            root.path().join("old-start-fresh/stage1.agent.log"),
            "fresh",
        )
        .unwrap();
        // This one's run.json really is old.
        age_file(&root.path().join("old-unknown/run.json"), 3 * 86_400);
        for i in 0..KEEP_RUNS {
            write_run(
                root.path(),
                &format!("fill-{i:02}"),
                clock + 10_000 + i as u64,
                "/no/such",
                true,
                None,
                false,
            );
        }
        prune(root.path(), KEEP_RUNS);
        let recent = root.path().join("recent-unknown");
        assert_eq!(
            std::fs::read_to_string(recent.join("stage1.agent.log")).unwrap(),
            "keep"
        );
        assert!(read_json(&recent.join("run.json"))["logs_pruned"].is_null());
        let old = root.path().join("old-unknown");
        assert!(!old.join("stage1.agent.log").exists());
        assert_eq!(read_json(&old.join("run.json"))["logs_pruned"], true);
        assert!(
            old.is_dir(),
            "the worktree is still there, so the record stays"
        );
        let fresh = root.path().join("old-start-fresh");
        assert_eq!(
            std::fs::read_to_string(fresh.join("stage1.agent.log")).unwrap(),
            "fresh",
            "started long ago, but run.json was just written"
        );
        assert!(read_json(&fresh.join("run.json"))["logs_pruned"].is_null());
    }

    #[test]
    fn prune_keeps_an_ended_run_for_two_days_and_relay_log_says_when_logs_are_gone() {
        let root = tempfile::tempdir().unwrap();
        let clock = now();
        let ended = [
            ("failed-new", false, clock - 3_600),
            ("failed-old", false, clock - 3 * 86_400),
            ("passed-new", true, clock - 3_600),
            ("passed-old", true, clock - 3 * 86_400),
        ];
        let wt = tempfile::tempdir().unwrap();
        for (id, accepted, at) in ended {
            write_run(
                root.path(),
                id,
                1,
                &wt.path().to_string_lossy(),
                true,
                None,
                false,
            );
            let p = root.path().join(id).join("run.json");
            let mut v = read_json(&p);
            v["accepted"] = json!(accepted);
            v["ended"] = json!(at);
            std::fs::write(&p, v.to_string()).unwrap();
            std::fs::write(root.path().join(id).join("stage1.agent.log"), "x").unwrap();
        }
        prune(root.path(), 0);
        let kept = |id: &str| root.path().join(id).join("stage1.agent.log").is_file();
        assert!(kept("failed-new"));
        assert!(!kept("failed-old"));
        assert!(kept("passed-new"));
        assert!(!kept("passed-old"));
        let text = |id: &str| {
            let mut out = Vec::new();
            show(&mut out, root.path(), Path::new(""), Some(id), false, false);
            String::from_utf8(out).unwrap()
        };
        assert!(text("failed-old").contains("logs     removed"));
        assert!(!text("failed-new").contains("logs     removed"));
    }

    #[test]
    fn relay_log_names_the_check_of_an_interrupted_stage_as_relay_did() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/8-0-0", meta("t")).unwrap();
        for (n, how) in [
            (1, "interrupted (SIGINT)"),
            (2, "SIGINT (acceptance interrupted)"),
        ] {
            let info =
                json!({"agent":"agy","how":how,"files":1,"interrupted":true,"accepted":false});
            log.stage(n, "", "", "", info);
        }
        let mut out = Vec::new();
        show(
            &mut out,
            root.path(),
            Path::new(""),
            Some("last"),
            false,
            false,
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("acceptance: skipped"), "{text}");
        assert!(text.contains("acceptance: interrupted"), "{text}");
        assert!(!text.contains("FAILED"), "{text}");
    }

    fn age_file(path: &Path, secs: u64) {
        let t = SystemTime::now()
            .checked_sub(Duration::from_secs(secs))
            .unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(t).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn prune_strips_a_dead_unfinished_run_two_days_after_it_ended() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let clock = now();
        write_run(
            root.path(),
            "dead-recent",
            clock.saturating_sub(30),
            &wt.path().to_string_lossy(),
            false,
            Some(0x7fff_fff0),
            false,
        );
        std::fs::write(root.path().join("dead-recent/stage1.agent.log"), "gone").unwrap();
        age_file(&root.path().join("dead-recent/run.json"), 3 * 86_400);
        for i in 0..KEEP_RUNS {
            write_run(
                root.path(),
                &format!("fill-{i:02}"),
                clock + 10_000 + i as u64,
                "/no/such",
                true,
                Some(0x7fff_fff0),
                false,
            );
        }
        prune(root.path(), KEEP_RUNS);
        let dead = root.path().join("dead-recent");
        assert!(!dead.join("stage1.agent.log").exists());
        assert_eq!(read_json(&dead.join("run.json"))["logs_pruned"], true);
        assert!(wt.path().is_dir());
    }

    #[test]
    fn prune_caps_records_at_500_and_still_keeps_a_recent_unknown_run_whole() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let wt_s = wt.path().to_string_lossy().to_string();
        let clock = now();
        for i in 0..MAX_RUN_RECORDS {
            write_run(
                root.path(),
                &format!("fill-{i:04}"),
                clock + 10 + i as u64,
                &wt_s,
                true,
                None,
                true,
            );
        }
        // Oldest of the fillers, but still inside the cap once the ancient record is gone.
        std::fs::write(root.path().join("fill-0000/sentinel.log"), "stay").unwrap();
        write_run(
            root.path(),
            "recent-unknown",
            clock.saturating_sub(3_600),
            &wt_s,
            false,
            None,
            false,
        );
        std::fs::write(root.path().join("recent-unknown/stage1.agent.log"), "whole").unwrap();
        write_run(root.path(), "ancient", 1, &wt_s, true, None, false);
        std::fs::write(root.path().join("ancient/stage1.agent.log"), "old").unwrap();
        // Unfinished, started long ago, run.json still fresh: kept whole even past the cap.
        write_run(root.path(), "old-start-fresh", 2, &wt_s, false, None, false);
        std::fs::write(
            root.path().join("old-start-fresh/stage1.agent.log"),
            "fresh",
        )
        .unwrap();
        // Same shape, but run.json has not been touched for two days: the cap may delete it.
        write_run(root.path(), "stale-unknown", 3, &wt_s, false, None, false);
        std::fs::write(root.path().join("stale-unknown/stage1.agent.log"), "stale").unwrap();
        age_file(&root.path().join("stale-unknown/run.json"), 3 * 86_400);

        prune(root.path(), KEEP_RUNS);

        assert!(
            !root.path().join("ancient").exists(),
            "past 500, the oldest goes"
        );
        assert!(
            !root.path().join("stale-unknown").exists(),
            "past the cap, an unknown run whose run.json is old goes with its worktree"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("recent-unknown/stage1.agent.log")).unwrap(),
            "whole",
            "unknown and under two days is kept whole even past the cap"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("old-start-fresh/stage1.agent.log")).unwrap(),
            "fresh"
        );
        assert!(read_json(&root.path().join("recent-unknown/run.json"))["logs_pruned"].is_null());
        assert!(read_json(&root.path().join("old-start-fresh/run.json"))["logs_pruned"].is_null());
        assert_eq!(
            std::fs::read_to_string(root.path().join("fill-0000/sentinel.log")).unwrap(),
            "stay"
        );
        // recent-unknown and old-start-fresh are kept past the cap.
        assert_eq!(runs(root.path()).len(), MAX_RUN_RECORDS + 2);
    }

    #[test]
    fn create_leaves_at_most_500_finished_records() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let wt_s = wt.path().to_string_lossy().to_string();
        let clock = now();
        for i in 0..MAX_RUN_RECORDS {
            write_run(
                root.path(),
                &format!("fill-{i:04}"),
                clock + 10 + i as u64,
                &wt_s,
                true,
                None,
                true,
            );
        }
        let made = RunLog::create(root.path(), "relay/cap-0", meta("t")).unwrap();
        let ids: Vec<String> = runs(root.path())
            .iter()
            .filter_map(|r| r["id"].as_str().map(str::to_string))
            .collect();
        assert_eq!(ids.len(), MAX_RUN_RECORDS);
        assert!(ids.contains(&"relay-cap-0".to_string()), "{ids:?}");
        assert!(
            !ids.contains(&"fill-0000".to_string()),
            "the oldest finished record makes room for the new one"
        );
        assert!(made.dir().join("run.json").is_file());
    }

    #[test]
    fn the_list_shows_only_the_newest_runs_and_counts_older_worktrees() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        for i in 0..KEEP_RUNS {
            write_run(
                root.path(),
                &format!("new-{i:02}"),
                1_000 + i as u64,
                "/no/such",
                true,
                None,
                false,
            );
        }
        write_run(
            root.path(),
            "old-wt",
            1,
            &wt.path().to_string_lossy(),
            true,
            None,
            true,
        );
        write_run(root.path(), "old-gone", 2, "/no/such", true, None, true);
        // One relay-clean keeps (its repository is not found) is not counted.
        let kept = tempfile::tempdir().unwrap();
        let kept = kept.path().to_string_lossy();
        write_run(root.path(), "old-kept", 4, &kept, true, None, true);
        let repo = tempfile::tempdir().unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "t@t"],
            &["config", "user.name", "t"],
            &["commit", "-q", "--allow-empty", "-m", "base"],
        ] {
            git(repo.path(), args);
        }
        let removable = |id: &str, wt: &Path| {
            let path = wt.join("wt");
            let branch = format!("relay/{id}");
            let at = path.to_str().unwrap();
            git(repo.path(), &["worktree", "add", "-q", "-b", &branch, at]);
            let record = root.path().join(id).join("run.json");
            let mut v = read_json(&record);
            v["repo"] = json!(repo.path().display().to_string());
            v["worktree"] = json!(at);
            std::fs::write(record, v.to_string()).unwrap();
        };
        removable("old-wt", wt.path());

        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, false),
            0
        );
        let list = String::from_utf8(out).unwrap();
        assert!(list.contains("new-00") && list.contains("new-29"), "{list}");
        assert!(!list.contains("old-wt"), "{list}");
        assert!(!list.contains("old-gone"), "{list}");
        assert!(
            list.contains(
                "1 older run still has a worktree. `pipishrimp relay-clean` removes them."
            ),
            "{list}"
        );
        let wt2 = tempfile::tempdir().unwrap();
        write_run(
            root.path(),
            "old-wt-2",
            3,
            &wt2.path().to_string_lossy(),
            true,
            None,
            true,
        );
        removable("old-wt-2", wt2.path());
        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, false),
            0
        );
        let list = String::from_utf8(out).unwrap();
        assert!(
            list.contains(
                "2 older runs still have a worktree. `pipishrimp relay-clean` removes them."
            ),
            "{list}"
        );
        assert!(!list.contains("old-wt-2"), "{list}");

        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, true),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows.len(), KEEP_RUNS);
        assert!(rows.iter().all(|r| {
            let id = r["id"].as_str();
            id != Some("old-wt") && id != Some("old-gone") && id != Some("old-wt-2")
        }));

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("old-wt"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("old-wt"), "{text}");
    }

    #[test]
    fn parse_ps_etime_handles_all_formats_and_rejects_bad_input() {
        assert_eq!(parse_ps_etime("00:00"), Some(0));
        assert_eq!(parse_ps_etime("05:42\n"), Some(342));
        assert_eq!(parse_ps_etime("  1:02:03  "), Some(3_723));
        assert_eq!(parse_ps_etime("2-03:04:05"), Some(183_845));
        assert_eq!(parse_ps_etime("12-00:05:09\n"), Some(12 * 86_400 + 309));
        for bad in [
            "",
            "5",
            "1-02:03",
            "01:60",
            "00:61",
            "1-24:00:00",
            "1:2:3:4",
            "-1:00",
            "abc",
            "01:02\n03:04",
            "9999999999999999999999:00:00",
        ] {
            assert_eq!(parse_ps_etime(bad), None, "{bad:?}");
        }
        assert!(!is_reused_pid(1_010, 1_000));
        assert!(is_reused_pid(1_011, 1_000));
        assert!(!is_reused_pid(900, 1_000));
        assert!(!is_reused_pid(1_000, u64::MAX));
    }

    #[test]
    fn interrupted_runs_are_never_alive_and_are_pruned_past_the_cap() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let wt_s = wt.path().to_string_lossy().to_string();
        let clock = now();
        let interrupted = json!({
            "finished": false,
            "interrupted": true,
            "pid": std::process::id(),
            "started": clock,
        });
        assert_eq!(alive(&interrupted), Some(false));
        assert_eq!(result_word(&interrupted), "interrupted");
        assert!(!keep_record_whole(&interrupted));

        write_run(
            root.path(),
            "old-interrupted",
            1,
            &wt_s,
            false,
            Some(u64::from(std::process::id())),
            false,
        );
        let p = root.path().join("old-interrupted/run.json");
        let mut v = read_json(&p);
        v["interrupted"] = json!(true);
        std::fs::write(&p, v.to_string()).unwrap();
        std::fs::write(root.path().join("old-interrupted/stage1.agent.log"), "old").unwrap();
        for i in 0..MAX_RUN_RECORDS {
            write_run(
                root.path(),
                &format!("fill-{i:04}"),
                clock + 10 + i as u64,
                &wt_s,
                true,
                None,
                true,
            );
        }
        prune(root.path(), KEEP_RUNS);
        assert!(!root.path().join("old-interrupted").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_reused_pid_started_long_after_the_run_is_not_alive() {
        let run = json!({
            "finished": false,
            "pid": std::process::id(),
            "started": now().saturating_sub(3_600),
        });
        assert_eq!(alive(&run), Some(false));
        assert_eq!(result_word(&run), "interrupted");
    }

    #[test]
    fn unreadable_runs_dir_fails_instead_of_looking_empty() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(try_runs(&tmp.path().join("missing")).unwrap().is_empty());
        let file = tmp.path().join("not-a-dir");
        std::fs::write(&file, "").unwrap();
        assert!(try_runs(&file).is_err());
        let mut out = Vec::new();
        assert_eq!(show(&mut out, &file, Path::new(""), None, false, false), 2);
    }

    #[test]
    fn the_list_names_the_repository_and_here_filters_before_the_cut() {
        let root = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q"]);
        let mut mine = meta("mine");
        mine["repo"] = json!(repo.path().display().to_string());
        let mut log = RunLog::create(root.path(), "relay/1-0-0", mine).unwrap();
        log.set("started", json!(1));
        for i in 0..KEEP_RUNS {
            // Written by hand: `create` would prune the old run above.
            let id = format!("relay-{i}-2-0");
            std::fs::create_dir(root.path().join(&id)).unwrap();
            let run = json!({"id": id, "started": 100 + i, "finished": true, "repo": "/x/other"});
            std::fs::write(root.path().join(&id).join("run.json"), run.to_string()).unwrap();
        }
        let list = |cwd: &Path, here: bool| {
            let mut out = Vec::new();
            let code = show(&mut out, root.path(), cwd, None, here, false);
            (code, String::from_utf8(out).unwrap())
        };
        let (_, all) = list(repo.path(), false);
        assert!(all.contains(" other ") && !all.contains("mine"), "{all}");
        let (code, own) = list(repo.path(), true);
        assert_eq!(code, 0);
        assert!(own.contains("mine") && !own.contains("other"), "{own}");
        let outside = tempfile::tempdir().unwrap();
        assert_eq!(list(outside.path(), true).0, 2);
    }

    #[test]
    fn here_finds_a_run_whose_starting_directory_is_gone() {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q"]);
        let gone = repo.path().join("removed").display().to_string();
        let mut here = Here::new(repo.path());
        assert!(!here.owns(&json!({"repo": gone})));
        let git_dir = repo.path().join(".git").display().to_string();
        assert!(here.owns(&json!({"repo": gone, "git_dir": git_dir})));
        let worktree = repo.path().display().to_string();
        assert!(here.owns(&json!({"repo": gone, "worktree": worktree})));
        let other = tempfile::tempdir().unwrap();
        git(other.path(), &["init", "-q"]);
        let theirs = other.path().join(".git").display().to_string();
        assert!(!here.owns(&json!({"repo": gone, "git_dir": theirs})));
    }

    #[test]
    fn ordinary_words_and_line_numbers_are_not_a_usage_limit() {
        for ordinary in [
            "I'll do an exhaustive search of the callers",
            "the bug is at src/app.rs:429",
            "see line 429 of the parser",
            "error at src/error.rs:429",
            "I exhausted every branch of the match",
            "the quota table is now sorted",
            "there is insufficient test coverage here",
            "I reached your helper function",
            "the button that hit your limit switch",
            "the car hit your bumper",
            "we hit your limit of 10",
            "hit your limit test",
            "the credit limit field is validated",
            "hit the size limit of the buffer",
            "hit the limit of 10",
            "hit your cap",
            "Server is temporarily limiting requests (not your usage limit)",
        ] {
            assert_eq!(usage_limit_line(ordinary), None, "{ordinary}");
        }
        for limit in [
            "API error (status 402 Payment Required): Grok Build usage balance exhausted",
            "RESOURCE_EXHAUSTED: try again later",
            "API Error: 429 {}",
            "HTTP/1.1 429",
            r#"{"code":429}"#,
            "you exceeded your current quota",
            "insufficient_quota",
            "Insufficient funds",
            "You've hit your 5-hour limit · resets 9pm (America/Toronto)",
            "You've hit your weekly limit",
            "hit your usage limit",
            "You've hit your limit.",
            "hit your limit · resets 9pm",
            "hit your daily limit",
            "You hit your 5 hour limit",
            "hit your quota",
            "You're out of extra usage · resets 9pm",
            "You've hit your org's monthly spend limit",
            "You've hit your channel's monthly spend limit.",
            "Credit balance is too low",
            "You've hit the credit limit for your plan.",
            "You've hit your spending cap.",
            "Individual quota reached. Resets in 2h10m",
        ] {
            assert!(usage_limit_line(limit).is_some(), "{limit}");
        }
    }

    #[test]
    fn out_of_usage_is_shown_and_old_run_json_still_reads() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/8-1-0", meta("finish feature")).unwrap();
        log.set("started", json!(1_000));
        log.stage(
            1,
            "You've hit your 5-hour limit · resets 9pm",
            "",
            "",
            json!({
                "agent": "claude",
                "how": "exit 1",
                "secs": 180,
                "files": 8,
                "accepted": true,
                "usage_limit": "You've hit your 5-hour limit · resets 9pm",
                "out_of_usage": true,
            }),
        );
        log.set(
            "out_of_usage",
            json!({
                "agent": "claude",
                "message": "You've hit your 5-hour limit · resets 9pm",
                "resets_at": 1_797_991_200,
            }),
        );
        log.finish(false);

        let mut old = RunLog::create(root.path(), "relay/8-0-0", meta("old fail")).unwrap();
        old.set("started", json!(900));
        old.stage(
            1,
            "",
            "boom",
            "fail",
            json!({"agent": "agy", "how": "exit 1", "secs": 2, "files": 0, "accepted": false}),
        );
        old.finish(false);

        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, false),
            0
        );
        let list = String::from_utf8(out).unwrap();
        assert!(
            list.contains("relay-8-1-0") && list.contains("out of usage"),
            "{list}"
        );
        assert!(
            list.contains("relay-8-0-0") && list.contains("not accepted"),
            "{list}"
        );

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-8-1-0"),
                false,
                false
            ),
            0
        );
        let detail = String::from_utf8(out).unwrap();
        assert!(detail.contains("(out of usage)"), "{detail}");
        assert!(
            detail.contains("claude ran out of usage (You've hit your 5-hour limit"),
            "{detail}"
        );
        assert!(
            detail.contains("(out of usage: \"You've hit your 5-hour limit"),
            "{detail}"
        );
        let expected_reset =
            pipishrimp_core::agent_stream::format_local_datetime(1_797_991_200).unwrap();
        assert!(
            detail.contains(&format!(", resets {expected_reset})")),
            "{detail}"
        );
    }

    #[test]
    fn set_waiting_is_cleared_by_start_stage_and_finish() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/8-2-0", meta("wait")).unwrap();
        let wait_path = log.dir().join("waiting.json");
        log.set_waiting("claude", 1_797_991_200, "21:00");
        assert!(wait_path.is_file());
        let w = read_json(&wait_path);
        assert_eq!(w["agent"], "claude");
        assert_eq!(w["until_hhmm"], "21:00");
        let live = log.start_stage(2, "claude", None);
        assert!(!wait_path.exists());
        drop(live);
        log.set_waiting("claude", 1_797_991_200, "21:05");
        assert!(wait_path.is_file());
        log.finish(false);
        assert!(!wait_path.exists());
    }

    #[test]
    fn show_prints_accept_host_accept_error_and_repair_round() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(
            root.path(),
            "relay/9-9-1",
            json!({
                "task": "remote repair",
                "chain": ["agy"],
                "accept": "cargo test",
                "accept_host": "build:/srv/repo",
                "branch": "relay/9-9-1",
                "base": "abc",
                "worktree": "/w",
            }),
        )
        .unwrap();
        let live = log.start_repair_stage(2, "agy", None, Some((1, 2)));
        let v = read_json(&log.dir().join("live.json"));
        assert_eq!(v["repair"], 1);
        assert_eq!(v["repair_max"], 2);
        drop(live);
        let checking = read_json(&log.dir().join("checking.json"));
        assert_eq!(checking["stage"], 2);
        assert_eq!(checking["agent"], "agy");
        assert_eq!(checking["repair"], 1);
        assert_eq!(checking["repair_max"], 2);
        log.stage(
            2,
            "fixed",
            "",
            "ok",
            json!({
                "agent": "agy",
                "how": "finished",
                "secs": 3,
                "files": 1,
                "accepted": false,
                "accept_unavailable": "\u{1b}[31mssh exited 255\u{1b}[0m",
                "repair": 1,
                "repair_max": 2,
            }),
        );
        log.stage(
            3,
            "",
            "",
            "",
            json!({
                "agent": "agy",
                "how": "finished",
                "secs": 3,
                "files": 1,
                "accepted": false,
                "accept_error": "\u{1b}[31mno such directory\u{1b}[0m",
            }),
        );
        log.set("accept_error", json!("\u{1b}[31mssh exited 255\u{1b}[0m"));
        log.finish(false);
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("last"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("check on build:/srv/repo"), "{text}");
        assert!(
            text.contains("error    check could not run: ssh exited 255"),
            "{text}"
        );
        assert!(text.contains("(repair 1/2)"), "{text}");
        assert!(text.contains("UNAVAILABLE (ssh exited 255)"), "{text}");
        assert!(
            text.contains("acceptance: could not run (no such directory)"),
            "{text}"
        );
    }

    #[test]
    fn format_stage_times_with_and_without_check() {
        assert_eq!(format_stage_times(33, Some(302)), "agent 33s, check 302s");
        assert_eq!(format_stage_times(33, None), "agent 33s");
    }

    #[test]
    fn show_formats_new_and_old_stage_times() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/9-9-2", meta("split times")).unwrap();
        log.stage(
            1,
            "done",
            "",
            "ok",
            json!({
                "agent": "agy",
                "how": "finished",
                "secs": 335,
                "agent_secs": 33,
                "check_secs": 302,
                "files": 1,
                "accepted": true,
            }),
        );
        log.stage(
            2,
            "",
            "",
            "",
            json!({
                "agent": "agy",
                "how": "interrupted (SIGINT)",
                "secs": 12,
                "agent_secs": 12,
                "check_secs": Value::Null,
                "files": 0,
                "accepted": false,
            }),
        );
        log.stage(
            3,
            "",
            "",
            "fail",
            json!({
                "agent": "claude",
                "how": "exit 1",
                "secs": 180,
                "files": 2,
                "accepted": false,
            }),
        );
        log.finish(false);

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("last"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        let stage1 = text.lines().find(|l| l.starts_with("stage 1")).unwrap();
        assert!(
            stage1.contains("finished, agent 33s, check 302s,"),
            "{stage1}"
        );
        assert!(!stage1.contains("335s"), "{stage1}");
        let stage2 = text.lines().find(|l| l.starts_with("stage 2")).unwrap();
        assert!(
            stage2.contains("interrupted (SIGINT), agent 12s, 0 file(s) changed"),
            "{stage2}"
        );
        assert!(!stage2.contains("check "), "{stage2}");
        let stage3 = text.lines().find(|l| l.starts_with("stage 3")).unwrap();
        assert!(
            stage3.contains("exit 1, 180s, 2 file(s) changed"),
            "{stage3}"
        );
        assert!(!stage3.contains("agent "), "{stage3}");
        assert!(!stage3.contains("check "), "{stage3}");
    }

    #[test]
    fn create_never_prunes_or_strips_resumed_from_record() {
        // Case 1: old run WITH worktree at index >= KEEP_RUNS must not have its logs stripped.
        let root1 = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let mut target_with_wt = RunLog::create(
            root1.path(),
            "relay/0-0-1",
            json!({ "task": "old with wt", "worktree": wt.path().display().to_string() }),
        )
        .unwrap();
        target_with_wt.set("started", json!(1));
        target_with_wt.stage(1, "agent out", "", "accept out", json!({ "agent": "agy" }));
        target_with_wt.finish(false);
        // 29 fillers + target = KEEP_RUNS runs; creating the next run puts target at index >= keep.
        for i in 0..KEEP_RUNS.saturating_sub(1) {
            let mut l = RunLog::create(
                root1.path(),
                &format!("relay/1-0-{i}"),
                json!({ "task": "filler", "worktree": "/no/such/wt" }),
            )
            .unwrap();
            l.set("started", json!(100 + i as u64));
            l.finish(false);
        }
        let _r1 = RunLog::create(
            root1.path(),
            "relay/2-0-1",
            json!({
                "task": "resume 1",
                "resumed_from": "relay-0-0-1",
                "worktree": "/no/such/wt",
            }),
        )
        .unwrap();
        let kept_with_wt: Value = serde_json::from_str(
            &std::fs::read_to_string(root1.path().join("relay-0-0-1/run.json")).unwrap(),
        )
        .unwrap();
        assert_ne!(kept_with_wt["logs_pruned"].as_bool(), Some(true));
        assert!(root1.path().join("relay-0-0-1/stage1.agent.log").is_file());

        // Case 2: old run WITHOUT worktree at index >= KEEP_RUNS must not be deleted.
        let root2 = tempfile::tempdir().unwrap();
        let mut target_no_wt = RunLog::create(
            root2.path(),
            "relay/0-0-2",
            json!({ "task": "old without wt", "worktree": "/no/such/wt" }),
        )
        .unwrap();
        target_no_wt.set("started", json!(2));
        target_no_wt.stage(1, "agent out", "", "accept out", json!({ "agent": "agy" }));
        target_no_wt.finish(false);
        for i in 0..KEEP_RUNS.saturating_sub(1) {
            let mut l = RunLog::create(
                root2.path(),
                &format!("relay/1-0-{i}"),
                json!({ "task": "filler", "worktree": "/no/such/wt" }),
            )
            .unwrap();
            l.set("started", json!(100 + i as u64));
            l.finish(false);
        }
        let _r2 = RunLog::create(
            root2.path(),
            "relay/2-0-2",
            json!({
                "task": "resume 2",
                "resumed_from": "relay-0-0-2",
                "worktree": "/no/such/wt",
            }),
        )
        .unwrap();
        assert!(root2.path().join("relay-0-0-2/run.json").is_file());
        assert!(root2.path().join("relay-0-0-2/stage1.agent.log").is_file());
    }

    #[test]
    fn not_checked_run_and_stage_labels() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(
            root.path(),
            "relay/7-7-7",
            json!({
                "task": "unchecked task",
                "accept": Value::Null,
                "unchecked": true,
                "chain": ["agy"],
                "chain_from": "picked",
                "worktree": "/no/such/wt",
            }),
        )
        .unwrap();
        log.stage(
            1,
            "done",
            "",
            "",
            json!({
                "agent": "agy",
                "how": "finished",
                "secs": 3,
                "agent_secs": 3,
                "files": 1,
                "accepted": false,
                "not_checked": true,
            }),
        );
        log.set("not_checked", json!(true));
        log.finish(false);

        let all = runs(root.path());
        assert_eq!(result_word(&all[0]), "not checked");

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-7-7-7"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("(not checked)"), "{text}");
        assert!(text.contains("accept   (none)"), "{text}");
        assert!(text.contains("acceptance: not checked"), "{text}");
        assert!(!text.contains("accepted"), "{text}");
    }
}
