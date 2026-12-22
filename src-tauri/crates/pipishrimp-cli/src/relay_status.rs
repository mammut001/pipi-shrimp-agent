//! `pipishrimp relay-status`: what a relay run is doing right now.
//!
//! With no id, every unfinished run whose process is still alive (several relays often run at
//! once), newest first. With an id, that run whatever its state.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;

use pipishrimp_core::external::git;
use serde_json::{json, Value};

use crate::relay_log::{ago, alive, compact_duration, now, one_line, pick_run, runs, RunPick};

/// `pipishrimp relay-status`. Exit 0 when the report was printed (including "nothing is running"),
/// 1 when an id matches nothing or more than one run.
pub fn show<W: Write>(w: &mut W, root: &Path, which: Option<&str>, json_out: bool) -> i32 {
    let all = runs(root);
    let chosen: Vec<&Value> = match which {
        None => all
            .iter()
            .filter(|r| r["finished"].as_bool() != Some(true) && alive(r) == Some(true))
            .collect(),
        Some(id) => match pick_run(&all, id) {
            RunPick::One(r) => vec![r],
            RunPick::None => {
                let _ = writeln!(w, "relay-status: no run matches `{id}`");
                return 1;
            }
            RunPick::Many => {
                let _ = writeln!(w, "relay-status: `{id}` matches more than one run");
                return 1;
            }
        },
    };
    if chosen.is_empty() {
        if json_out {
            let _ = writeln!(w, "[]");
        } else {
            let _ = writeln!(w, "no relay is running");
        }
        return 0;
    }
    let views: Vec<View> = chosen.iter().map(|r| view(root, r)).collect();
    if json_out {
        let _ = writeln!(
            w,
            "{}",
            Value::Array(views.iter().map(|v| v.json.clone()).collect())
        );
        return 0;
    }
    for (i, v) in views.iter().enumerate() {
        if i > 0 {
            let _ = writeln!(w);
        }
        write_text(w, v);
    }
    0
}

struct View {
    json: Value,
    /// When this stage started (unix seconds), from `live.json`. Absent between stages.
    stage_started: Option<u64>,
    checking: bool,
}

fn view(root: &Path, run: &Value) -> View {
    let dir = root.join(run["id"].as_str().unwrap_or(""));
    let live = read_live(&dir);
    let clock = now();
    let elapsed = clock.saturating_sub(run["started"].as_u64().unwrap_or(clock));
    let state = state_word(run);
    let (stage, agent, model, quiet, action, tools, stage_started) = match &live {
        Some(live) => (
            live["stage"].as_u64().unwrap_or(0),
            live["agent"].as_str().map(str::to_string),
            live["model"].as_str().map(str::to_string),
            live["last_event"].as_u64().map(|t| clock.saturating_sub(t)),
            live["last_action"].as_str().map(str::to_string),
            live["tool_calls"].as_u64(),
            live["started"].as_u64().or(live["last_event"].as_u64()),
        ),
        None => {
            let last = run["stages"].as_array().and_then(|s| s.last());
            (
                last.and_then(|s| s["n"].as_u64()).unwrap_or(0),
                last.and_then(|s| s["agent"].as_str()).map(str::to_string),
                last.and_then(|s| s["model"].as_str()).map(str::to_string),
                None,
                None,
                None,
                None,
            )
        }
    };
    let stages = run["chain"]
        .as_array()
        .map(|c| c.len() as u64)
        .unwrap_or_else(|| {
            run["stages"]
                .as_array()
                .map(|s| s.len() as u64)
                .unwrap_or(0)
        });
    let worktree = run["worktree"].as_str().unwrap_or("");
    let files = files_changed(worktree, run["base"].as_str().unwrap_or(""));
    View {
        json: json!({
            "id": run["id"].as_str().unwrap_or(""),
            "state": state,
            "task": run["task"].as_str().unwrap_or(""),
            "repo": run["repo"].as_str().unwrap_or(""),
            "branch": run["branch"].as_str().unwrap_or(""),
            "worktree": worktree,
            "stage": stage,
            "stages": stages,
            "agent": agent,
            "model": model,
            "elapsed_secs": elapsed,
            "quiet_secs": quiet,
            "last_action": action,
            "tool_calls": tools,
            "files_changed": files,
        }),
        stage_started,
        checking: live.is_none() && state != "finished",
    }
}

fn read_live(dir: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(dir.join("live.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.is_object().then_some(v)
}

fn state_word(run: &Value) -> &'static str {
    if run["finished"].as_bool() == Some(true) {
        "finished"
    } else {
        match alive(run) {
            Some(true) => "running",
            Some(false) => "interrupted",
            None => "unfinished",
        }
    }
}

fn write_text<W: Write>(w: &mut W, v: &View) {
    let id = v.json["id"].as_str().unwrap_or("?");
    let state = v.json["state"].as_str().unwrap_or("?");
    let elapsed = compact_duration(v.json["elapsed_secs"].as_u64().unwrap_or(0));
    let stage = v.json["stage"].as_u64().unwrap_or(0);
    let stages = v.json["stages"].as_u64().unwrap_or(0);
    let agent = v.json["agent"].as_str().unwrap_or("?");
    let _ = writeln!(w, "{id}  {state} {elapsed}  stage {stage}/{stages} {agent}");
    let _ = writeln!(
        w,
        "  task     {}",
        one_line(v.json["task"].as_str().unwrap_or(""), 100)
    );
    write_doing(w, v);
    let quiet = match v.json["quiet_secs"].as_u64() {
        Some(q) => compact_duration(q),
        None => "--".to_string(),
    };
    let tools = match v.json["tool_calls"].as_u64() {
        Some(n) => n.to_string(),
        None => "--".to_string(),
    };
    let files = v.json["files_changed"].as_u64().unwrap_or(0);
    let _ = writeln!(
        w,
        "  quiet    {quiet}     tools {tools}     files changed {files}"
    );
    let _ = writeln!(
        w,
        "  worktree {}",
        v.json["worktree"].as_str().unwrap_or("")
    );
}

fn write_doing<W: Write>(w: &mut W, v: &View) {
    if v.checking || v.stage_started.is_none() {
        let word = if v.json["state"].as_str() == Some("finished") {
            "finished"
        } else {
            "checking the result"
        };
        let _ = writeln!(w, "  doing    {word}");
        return;
    }
    // `started` in live.json is when this stage began, not when the relay did.
    let when = ago(v.stage_started.unwrap_or(0));
    if let Some(action) = v.json["last_action"].as_str().filter(|s| !s.is_empty()) {
        let _ = writeln!(w, "  doing    {}   (started {when})", one_line(action, 120));
    } else {
        let _ = writeln!(w, "  doing    (started {when})");
    }
}

/// Lines of `git status --porcelain` in the worktree, plus paths committed since `base`, each
/// path once. `0` when the worktree directory is gone.
fn files_changed(worktree: &str, base: &str) -> usize {
    let path = Path::new(worktree);
    if worktree.is_empty() || !path.is_dir() {
        return 0;
    }
    let mut paths = BTreeSet::new();
    for line in git(path, &["status", "--porcelain"]).lines() {
        if let Some(p) = porcelain_path(line) {
            paths.insert(p);
        }
    }
    let base = base.trim();
    if !base.is_empty() {
        // Net paths committed since the base. A path that is also dirty is already in the set.
        for line in git(path, &["diff", "--name-only", base, "HEAD"]).lines() {
            if let Some(p) = diff_path(line) {
                paths.insert(p);
            }
        }
    }
    paths.len()
}

fn porcelain_path(line: &str) -> Option<String> {
    let b = line.as_bytes();
    if b.len() < 4 || b[2] != b' ' {
        return None;
    }
    if !b[..2].iter().all(|c| b" MADRCU?!T".contains(c)) {
        return None;
    }
    let rest = line[3..].trim();
    if rest.is_empty() {
        return None;
    }
    let path = rest
        .rsplit_once(" -> ")
        .map(|(_, p)| p.trim())
        .unwrap_or(rest);
    let path = unquote(path);
    if path.is_empty() {
        None
    } else {
        Some(path)
    }
}

fn unquote(path: &str) -> String {
    let p = path.trim();
    if p.len() >= 2 && p.starts_with('"') && p.ends_with('"') {
        p[1..p.len() - 1].to_string()
    } else {
        p.to_string()
    }
}

fn diff_path(line: &str) -> Option<String> {
    let line = line.trim();
    if line.is_empty()
        || line.starts_with("fatal:")
        || line.starts_with("error:")
        || line.starts_with("warning:")
    {
        return None;
    }
    Some(unquote(line))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay_log::RunLog;
    use serde_json::json;

    fn meta(task: &str, worktree: &str) -> Value {
        json!({
            "task": task,
            "chain": ["cursor-agent", "agy"],
            "accept": "true",
            "repo": "/repo",
            "branch": "relay/1-2-0",
            "base": "abc",
            "worktree": worktree,
        })
    }

    #[test]
    fn nothing_running_is_a_quiet_success() {
        let root = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), None, false), 0);
        assert_eq!(String::from_utf8(out).unwrap(), "no relay is running\n");
        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), None, true), 0);
        assert_eq!(String::from_utf8(out).unwrap(), "[]\n");
    }

    #[cfg(unix)]
    #[test]
    fn lists_only_live_runs_and_one_id_reports_any_state() {
        let root = tempfile::tempdir().unwrap();
        let clock = now();
        let mut live = RunLog::create(
            root.path(),
            "relay/9-1-0",
            meta("make the build pass\nplease", "/no/such/worktree"),
        )
        .unwrap();
        live.set("started", json!(clock.saturating_sub(750)));
        let mut stage = live.start_stage(1, "cursor-agent", Some("gpt"));
        stage.line("{}", Some("shell: xcodebuild build"), 57);
        // Stage began 100s ago; the last line arrived 40s ago. The two clocks differ.
        let path = live.dir().join("live.json");
        let mut body: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        body["started"] = json!(clock.saturating_sub(100));
        body["last_event"] = json!(clock.saturating_sub(40));
        std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).unwrap();

        let mut dead = RunLog::create(
            root.path(),
            "relay/9-0-0",
            meta("older dead", "/no/such/worktree"),
        )
        .unwrap();
        dead.set("started", json!(clock.saturating_sub(20)));
        dead.set("pid", json!(0x7fff_fff0_u32));

        let mut done = RunLog::create(
            root.path(),
            "relay/8-0-0",
            meta("already done", "/no/such/worktree"),
        )
        .unwrap();
        done.set("started", json!(clock.saturating_sub(10)));
        done.finish(true);

        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), None, false), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("relay-9-1-0"), "{text}");
        assert!(!text.contains("relay-9-0-0"), "{text}");
        assert!(!text.contains("relay-8-0-0"), "{text}");
        assert!(text.contains("running 12m"), "{text}");
        assert!(text.contains("stage 1/2 cursor-agent"), "{text}");
        assert!(text.contains("make the build pass please"), "{text}");
        assert!(
            text.contains("doing    shell: xcodebuild build   (started 1m ago)"),
            "{text}"
        );
        let quiet_ok = (40..=50).any(|n| text.contains(&format!("quiet    {n}s")));
        assert!(quiet_ok, "{text}");
        assert!(text.contains("tools 57"), "{text}");
        assert!(text.contains("files changed 0"), "{text}");
        assert!(text.contains("worktree /no/such/worktree"), "{text}");

        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), None, true), 0);
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "relay-9-1-0");
        assert_eq!(rows[0]["state"], "running");
        assert_eq!(rows[0]["stage"], 1);
        assert_eq!(rows[0]["stages"], 2);
        assert_eq!(rows[0]["agent"], "cursor-agent");
        assert_eq!(rows[0]["model"], "gpt");
        assert_eq!(rows[0]["tool_calls"], 57);
        assert_eq!(rows[0]["last_action"], "shell: xcodebuild build");
        assert_eq!(rows[0]["files_changed"], 0);
        assert_eq!(rows[0]["repo"], "/repo");
        assert_eq!(rows[0]["branch"], "relay/1-2-0");
        let quiet = rows[0]["quiet_secs"].as_u64().unwrap();
        assert!((40..=45).contains(&quiet), "{quiet}");
        let elapsed = rows[0]["elapsed_secs"].as_u64().unwrap();
        assert!((750..=760).contains(&elapsed), "{elapsed}");

        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), Some("relay-9-0"), false), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("relay-9-0-0") && text.contains("interrupted"),
            "{text}"
        );

        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), Some("last"), false), 0);
        let text = String::from_utf8(out).unwrap();
        // newest started time is the finished run
        assert!(text.starts_with("relay-8-0-0  finished"), "{text}");
        assert!(text.contains("doing    finished"), "{text}");

        live.stage(
            1,
            "out",
            "",
            "ok",
            json!({"agent": "cursor-agent", "model": "gpt"}),
        );
        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), Some("relay-9-1-0"), false), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("doing    checking the result"), "{text}");
        assert!(text.contains("stage 1/2 cursor-agent"), "{text}");
        assert!(text.contains("quiet    --"), "{text}");
        assert!(text.contains("tools --"), "{text}");
    }

    #[test]
    fn an_id_that_matches_nothing_or_too_much_fails() {
        let root = tempfile::tempdir().unwrap();
        let _a = RunLog::create(root.path(), "relay/1-0-0", meta("a", "/no/wt")).unwrap();
        let _b = RunLog::create(root.path(), "relay/1-2-0", meta("b", "/no/wt")).unwrap();
        // exact id wins over a longer id that starts the same way
        let _exact = RunLog::create(root.path(), "relay/1", meta("exact", "/no/wt")).unwrap();
        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), Some("nope"), false), 1);
        assert_eq!(show(&mut out, root.path(), Some("relay-1-"), false), 1);
        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), Some("relay/1"), true), 1);
        // ids are stored with `/` turned into `-`, so this exact id is `relay-1`
        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), Some("relay-1"), true), 0);
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "relay-1");
        #[cfg(unix)]
        assert_eq!(rows[0]["state"], "running");
        #[cfg(not(unix))]
        assert_eq!(rows[0]["state"], "unfinished");
    }

    #[test]
    fn porcelain_and_diff_paths_are_parsed() {
        assert_eq!(porcelain_path(" M src/a.rs").as_deref(), Some("src/a.rs"));
        assert_eq!(porcelain_path("?? new.txt").as_deref(), Some("new.txt"));
        assert_eq!(
            porcelain_path("R  old.rs -> new.rs").as_deref(),
            Some("new.rs")
        );
        assert_eq!(
            porcelain_path("?? \"odd name.txt\"").as_deref(),
            Some("odd name.txt")
        );
        assert_eq!(porcelain_path("fatal: not a repository"), None);
        assert_eq!(diff_path("src/a.rs").as_deref(), Some("src/a.rs"));
        assert_eq!(diff_path("fatal: bad revision"), None);
        assert_eq!(files_changed("/no/such/worktree", "abc"), 0);
        assert_eq!(files_changed("", "abc"), 0);
    }

    #[test]
    fn files_changed_counts_a_dirty_path_and_a_commit_once_each() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        std::fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        git(dir.path(), &["add", "a.txt"]);
        git(
            dir.path(),
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--no-verify",
                "-m",
                "base",
            ],
        );
        let base = git(dir.path(), &["rev-parse", "HEAD"]);
        let base = base.trim();
        assert!(
            base.len() >= 7 && base.chars().all(|c| c.is_ascii_hexdigit()),
            "git did not make a commit: {base}"
        );
        std::fs::write(dir.path().join("b.txt"), "b\n").unwrap();
        git(dir.path(), &["add", "b.txt"]);
        git(
            dir.path(),
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--no-verify",
                "-m",
                "more",
            ],
        );
        let head = git(dir.path(), &["rev-parse", "HEAD"]);
        let head = head.trim().lines().next().unwrap_or("");
        assert_ne!(head, base, "the second commit did not land");
        assert!(
            head.chars().all(|c| c.is_ascii_hexdigit()) && head.len() >= 7,
            "{head}"
        );
        // b.txt is committed since base and dirty again; c.txt is only untracked.
        // Counting lines instead of paths would report 3.
        std::fs::write(dir.path().join("b.txt"), "changed\n").unwrap();
        std::fs::write(dir.path().join("c.txt"), "c\n").unwrap();
        assert_eq!(files_changed(&dir.path().to_string_lossy(), base), 2);
    }
}
