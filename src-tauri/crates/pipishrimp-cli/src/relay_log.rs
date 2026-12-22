//! Records of `pipishrimp relay` runs, so a run can be looked at afterwards.
//!
//! One directory per run under the data directory (`relay-runs/<id>/`, the id being the relay branch
//! name with `/` turned into `-`): `run.json` (task, chain, acceptance command, base commit, branch,
//! worktree, and one entry per stage), `stageN.agent.log` (what the agent printed: stdout, then
//! stderr) and `stageN.accept.log` (what the acceptance command printed after that stage).
//!
//! The logs hold the user's task text and whatever the agents printed, so they stay on this machine
//! (owner-only permissions), each log keeps at most its last 1 MiB, and only the newest
//! [`KEEP_RUNS`] runs are kept. While a stage is running, `stageN.events.jsonl` collects that
//! agent's stdout as it arrives (thinking lines left out, at most 8 MiB) and `live.json` says what
//! it is doing; `live.json` goes away when the stage is recorded or the run finishes. Nothing here
//! ever makes a relay fail: a log that cannot be written is skipped.

use pipishrimp_core::external::tail;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How many runs are kept; older ones are deleted when a new run starts.
pub const KEEP_RUNS: usize = 30;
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

/// Phrases agents print when their plan or quota is used up.
const LIMIT_PHRASES: [&str; 14] = [
    "usage limit",
    "rate limit",
    "quota",
    "exhaust",
    "limit reached",
    "reached your",
    "too many requests",
    "429",
    "out of credits",
    "out of usage",
    "resets at",
    "resets in",
    "upgrade your plan",
    "insufficient",
];

/// The first line of `text` that reads like a usage-limit message, cut to 160 characters.
pub fn usage_limit_line(text: &str) -> Option<String> {
    text.lines()
        .find(|l| {
            let low = l.to_lowercase();
            LIMIT_PHRASES.iter().any(|p| low.contains(p))
        })
        .map(|l| l.trim().chars().take(160).collect())
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(path)?.write_all(text.as_bytes())
}

fn make_private_dir(path: &Path) -> std::io::Result<()> {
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
}

impl RunLog {
    /// Start a record for run `id`. `meta` is an object that is merged into `run.json`. Returns
    /// `None` when the directory cannot be made; old runs beyond [`KEEP_RUNS`] are deleted first.
    pub fn create(root: &Path, id: &str, meta: Value) -> Option<RunLog> {
        make_private_dir(root).ok()?;
        prune(root, KEEP_RUNS.saturating_sub(1));
        let dir = root.join(id.replace('/', "-"));
        make_private_dir(&dir).ok()?;
        let mut run = json!({
            "id": id.replace('/', "-"),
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
        let log = RunLog { dir, run };
        log.save();
        Some(log)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn save(&self) {
        let Ok(text) = serde_json::to_string_pretty(&self.run) else {
            return;
        };
        let tmp = self.dir.join("run.json.tmp");
        if write_private(&tmp, &text).is_ok() {
            let _ = std::fs::rename(&tmp, self.dir.join("run.json"));
        }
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
        if let Some(list) = self.run["stages"].as_array_mut() {
            list.push(entry);
        }
        self.save();
    }

    /// Add one fact about the whole run to `run.json`.
    pub fn set(&mut self, key: &str, value: Value) {
        self.run[key] = value;
        self.save();
    }

    pub fn finish(&mut self, accepted: bool) {
        self.clear_live();
        self.run["finished"] = Value::Bool(true);
        self.run["accepted"] = Value::Bool(accepted);
        self.run["ended"] = json!(now());
        self.save();
    }

    fn clear_live(&self) {
        let _ = std::fs::remove_file(self.dir.join("live.json"));
    }

    /// Call before stage `n` starts. Makes `live.json` and `stage<n>.events.jsonl` in the run's
    /// directory. The returned [`LiveStage`] owns its paths; it does not borrow this log.
    pub fn start_stage(&mut self, n: usize, agent: &str, model: Option<&str>) -> LiveStage {
        let started = now();
        let mut stage = LiveStage {
            events_path: self.dir.join(format!("stage{n}.events.jsonl")),
            live_path: self.dir.join("live.json"),
            stage: n,
            agent: agent.to_string(),
            model: model.map(str::to_string),
            started,
            last_event: started,
            last_action: None,
            action_since: None,
            tool_calls: 0,
            event_bytes: 0,
            last_write: Instant::now(),
        };
        let _ = write_private(&stage.events_path, "");
        stage.write_live();
        stage
    }
}

/// Stdout of the stage that is running now, plus `live.json` for `relay-status`.
pub struct LiveStage {
    events_path: PathBuf,
    live_path: PathBuf,
    stage: usize,
    agent: String,
    model: Option<String>,
    started: u64,
    last_event: u64,
    last_action: Option<String>,
    /// Unix seconds when `last_action` last changed. None until the first action.
    action_since: Option<u64>,
    tool_calls: usize,
    event_bytes: u64,
    last_write: Instant,
}

impl LiveStage {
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
        if changed || self.last_write.elapsed() >= Duration::from_secs(1) {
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
        let body = json!({
            "stage": self.stage,
            "agent": self.agent,
            "model": self.model,
            "started": self.started,
            "last_event": self.last_event,
            "last_action": self.last_action,
            "action_since": self.action_since,
            "tool_calls": self.tool_calls,
        });
        let Ok(text) = serde_json::to_string_pretty(&body) else {
            return;
        };
        let tmp = self.live_path.with_file_name("live.json.tmp");
        if write_private(&tmp, &text).is_ok() && std::fs::rename(&tmp, &self.live_path).is_ok() {
            self.last_write = Instant::now();
        }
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

/// The recorded runs, newest first, as their `run.json` contents.
pub fn runs(root: &Path) -> Vec<Value> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out: Vec<Value> = rd
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path().join("run.json")).ok())
        .filter_map(|t| serde_json::from_str(&t).ok())
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r["started"].as_u64().unwrap_or(0)));
    out
}

/// Delete all but the newest `keep` runs. Only directories that hold a `run.json` are touched.
/// A run that is still going (its process is alive) is never deleted.
fn prune(root: &Path, keep: usize) {
    for old in runs(root).iter().skip(keep) {
        if old["finished"].as_bool() != Some(true) && alive(old) == Some(true) {
            continue;
        }
        if let Some(id) = old["id"]
            .as_str()
            .filter(|i| !i.is_empty() && !i.contains('/'))
        {
            let dir = root.join(id);
            if dir.join("run.json").is_file() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}

/// `Some(true)` when `run`'s pid is a live process, `Some(false)` when it is not, `None` when
/// there is no pid or this is not Unix. `EPERM` counts as alive: the process exists, we may
/// just not be allowed to signal it.
pub(crate) fn alive(run: &Value) -> Option<bool> {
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
        if rc == 0 {
            return Some(true);
        }
        Some(std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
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

fn result_word(r: &Value) -> &'static str {
    match (r["finished"].as_bool(), r["accepted"].as_bool()) {
        (Some(true), Some(true)) if r["cautions"].as_array().is_some_and(|c| !c.is_empty()) => {
            "accepted (!)"
        }
        (Some(true), Some(true)) => "accepted",
        (Some(true), _) => "not accepted",
        _ => match alive(r) {
            Some(true) => "running",
            Some(false) => "interrupted",
            None => "unfinished",
        },
    }
}

/// One run by exact id, a unique prefix of an id, or `last` (the newest). An exact id wins when
/// it is also a prefix of another.
pub(crate) enum RunPick<'a> {
    One(&'a Value),
    None,
    Many,
}

pub(crate) fn pick_run<'a>(all: &'a [Value], which: &str) -> RunPick<'a> {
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
        [one] => RunPick::One(*one),
        [first, ..] if first["id"].as_str() == Some(which) => RunPick::One(*first),
        [] => RunPick::None,
        _ => RunPick::Many,
    }
}

/// `pipishrimp relay-log`: with no `which`, a list of recent runs; with a run id (or a unique
/// start of one, or `last`), that run's stages and the end of each failed stage's agent log.
pub fn show<W: Write>(w: &mut W, root: &Path, which: Option<&str>, json_out: bool) -> i32 {
    let all = runs(root);
    let Some(which) = which else {
        if json_out {
            let _ = writeln!(w, "{}", Value::Array(all));
            return 0;
        }
        if all.is_empty() {
            let _ = writeln!(w, "no relay runs recorded yet ({})", root.display());
            return 0;
        }
        for r in &all {
            let chain = r["chain"]
                .as_array()
                .map(|c| {
                    c.iter()
                        .filter_map(|x| x.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            let _ = writeln!(
                w,
                "{}  {:>8}  {:<12} {:<22} {}",
                r["id"].as_str().unwrap_or("?"),
                ago(r["started"].as_u64().unwrap_or(0)),
                result_word(r),
                one_line(&chain, usize::MAX),
                one_line(r["task"].as_str().unwrap_or(""), 50)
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
        let _ = writeln!(w, "{r}");
        return 0;
    }
    let dir = root.join(r["id"].as_str().unwrap_or(""));
    let _ = writeln!(
        w,
        "run      {}  ({})",
        r["id"].as_str().unwrap_or("?"),
        result_word(r)
    );
    let _ = writeln!(
        w,
        "task     {}",
        one_line(r["task"].as_str().unwrap_or(""), 200)
    );
    let _ = writeln!(w, "accept   {}", r["accept"].as_str().unwrap_or(""));
    let _ = writeln!(
        w,
        "branch   {}   base {}",
        r["branch"].as_str().unwrap_or("?"),
        r["base"].as_str().unwrap_or("?")
    );
    let _ = writeln!(w, "worktree {}", r["worktree"].as_str().unwrap_or("?"));
    if let Some(list) = r["cautions"].as_array() {
        for c in list {
            if let Some(text) = c.as_str() {
                let _ = writeln!(w, "check    {text}");
            }
        }
    }
    for s in r["stages"].as_array().into_iter().flatten() {
        let _ = writeln!(
            w,
            "stage {}  {:<13} {}, {}s, {} file(s) changed, acceptance: {}{}",
            s["n"],
            one_line(s["agent"].as_str().unwrap_or("?"), usize::MAX),
            s["how"].as_str().unwrap_or("?"),
            s["secs"],
            s["files"],
            if s["accepted"].as_bool() == Some(true) {
                "PASSED"
            } else {
                "FAILED"
            },
            s["usage_limit"]
                .as_str()
                .map(|l| format!("  (looks like a usage limit: \"{l}\")"))
                .unwrap_or_default()
        );
        if s["accepted"].as_bool() != Some(true) {
            for key in ["agent_log", "accept_log"] {
                let Some(name) = s[key].as_str() else {
                    continue;
                };
                let Ok(text) = std::fs::read_to_string(dir.join(name)) else {
                    continue;
                };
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
    }
    let _ = writeln!(w, "logs     {}", dir.display());
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(task: &str) -> Value {
        json!({"task": task, "chain": ["agy"], "accept": "true", "branch": "relay/1-2-0", "base": "abc", "worktree": "/w"})
    }

    #[test]
    fn a_run_is_recorded_stage_by_stage_and_listed() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/1-2-0", meta("fix it")).unwrap();
        assert!(log.dir().ends_with("relay-1-2-0"));
        log.stage(
            1,
            "all done",
            "boom",
            "grep failed",
            json!({"agent":"agy","how":"exit 1","secs":3,"files":0,"accepted":false}),
        );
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
        assert_eq!(r["task"], "fix it");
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
    fn show_lists_runs_and_details_one_with_the_end_of_failed_logs() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(root.path(), "relay/5-5-0", meta("make it work")).unwrap();
        log.stage(1, "", "usage limit hit", "", json!({"agent":"agy","how":"exit 1","secs":1,"files":0,"accepted":false,"usage_limit":"usage limit hit"}));
        log.finish(false);
        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), None, false), 0);
        let list = String::from_utf8(out).unwrap();
        assert!(
            list.contains("relay-5-5-0")
                && list.contains("not accepted")
                && list.contains("make it work")
        );
        for which in ["last", "relay-5-5-0", "relay-5"] {
            let mut out = Vec::new();
            assert_eq!(
                show(&mut out, root.path(), Some(which), false),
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
        assert_eq!(show(&mut out, root.path(), Some("nope"), false), 1);
        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), Some("last"), true), 0);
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
        assert_eq!(show(&mut out, root.path(), None, false), 0);
        let list = String::from_utf8(out).unwrap();
        assert!(list.contains("accepted (!)"), "{list}");
        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), Some("last"), false), 0);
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
        assert!(v["last_event"].as_u64().unwrap() >= first + 1);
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
        let mut old = RunLog::create(root.path(), "relay/0-0-1", meta("still going")).unwrap();
        old.run["started"] = json!(1);
        old.save();
        let mut live = old.start_stage(1, "agy", None);
        live.line("x", Some("shell: true"), 1);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&old.dir().join("live.json")), 0o600);
        assert_eq!(mode(&old.dir().join("stage1.events.jsonl")), 0o600);
        for i in 0..KEEP_RUNS + 3 {
            let mut log =
                RunLog::create(root.path(), &format!("relay/{i}-9-9"), meta("t")).unwrap();
            log.run["started"] = json!(100 + i as u64);
            log.run["pid"] = json!(0x7fff_fff0_u32);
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
        assert!(stored["stages"][0]["agent"].as_str().unwrap().contains('\u{7}'));
        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), None, false), 0);
        let list = String::from_utf8(out).unwrap();
        assert!(list.contains("fix it now"), "{list}");
        assert!(list.contains("agy claude,grok"), "{list}");
        assert!(
            list.chars().all(|c| c == '\n' || !c.is_control()),
            "{list:?}"
        );
        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), Some("last"), false), 0);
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
        assert!(v["last_event"].as_u64().unwrap() >= since + 1);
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
}
