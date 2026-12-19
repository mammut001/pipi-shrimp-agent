//! Records of `pipishrimp relay` runs, so a run can be looked at afterwards.
//!
//! One directory per run under the data directory (`relay-runs/<id>/`, the id being the relay branch
//! name with `/` turned into `-`): `run.json` (task, chain, acceptance command, base commit, branch,
//! worktree, and one entry per stage), `stageN.agent.log` (what the agent printed: stdout, then
//! stderr) and `stageN.accept.log` (what the acceptance command printed after that stage).
//!
//! The logs hold the user's task text and whatever the agents printed, so they stay on this machine
//! (owner-only permissions), each log keeps at most its last 1 MiB, and only the newest
//! [`KEEP_RUNS`] runs are kept. Nothing here ever makes a relay fail: a log that cannot be written is
//! skipped.

use pipishrimp_core::external::tail;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// How many runs are kept; older ones are deleted when a new run starts.
pub const KEEP_RUNS: usize = 30;
/// The most one log file keeps (its end).
const MAX_LOG_CHARS: usize = 1 << 20;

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

fn now() -> u64 {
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
        if let (Some(obj), Some(extra)) = (run.as_object_mut(), meta.as_object()) {
            for (k, v) in extra {
                obj.insert(k.clone(), v.clone());
            }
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
        self.run["finished"] = Value::Bool(true);
        self.run["accepted"] = Value::Bool(accepted);
        self.run["ended"] = json!(now());
        self.save();
    }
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
fn prune(root: &Path, keep: usize) {
    for old in runs(root).iter().skip(keep) {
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

fn ago(secs: u64) -> String {
    let d = now().saturating_sub(secs);
    match d {
        0..=89 => format!("{d}s ago"),
        90..=5399 => format!("{}m ago", d / 60),
        5400..=129_599 => format!("{}h ago", d / 3600),
        _ => format!("{}d ago", d / 86_400),
    }
}

fn one_line(s: &str, max: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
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
        (Some(true), Some(true)) => "accepted",
        (Some(true), _) => "not accepted",
        _ => "unfinished",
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
                chain,
                one_line(r["task"].as_str().unwrap_or(""), 50)
            );
        }
        return 0;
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
    let r = match picked.as_slice() {
        [one] => *one,
        [first, ..] if first["id"].as_str() == Some(which) => *first,
        [] => {
            let _ = writeln!(w, "relay-log: no run matches `{which}`");
            return 1;
        }
        _ => {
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
    for s in r["stages"].as_array().into_iter().flatten() {
        let _ = writeln!(
            w,
            "stage {}  {:<13} {}, {}s, {} file(s) changed, acceptance: {}{}",
            s["n"],
            s["agent"].as_str().unwrap_or("?"),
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
            // distinct, increasing start times without sleeping
            log.run["started"] = json!(1_000 + i as u64);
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
}
