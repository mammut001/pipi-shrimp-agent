//! `pipishrimp relay-status`: what a relay run is doing right now.
//!
//! With no id, every unfinished run whose process is still alive (several relays often run at
//! once), those of the current directory's repository first, then newest first. With an id, that
//! run whatever its state.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;

use pipishrimp_core::agent_stream::format_local_time;
use pipishrimp_core::external::git as git_in_repo;
use serde_json::{json, Value};

use crate::relay_log::{
    ago, alive, compact_duration, continued_as, is_interrupted, now, one_line, pick_run, repo_name,
    still_running, try_runs, Here, RunPick,
};

/// With more runs than this to print, other repositories get one line each.
const MAX_FULL_BLOCKS: usize = 4;

/// Git in a worktree an agent may be using. `--no-optional-locks` is the first argument we pass
/// (the shared helper puts its own `-c` name and email before that), still ahead of the
/// subcommand, so `status` does not take `index.lock` and make the agent's git commands fail.
fn git(dir: &Path, args: &[&str]) -> String {
    let mut full = Vec::with_capacity(args.len() + 1);
    full.push("--no-optional-locks");
    full.extend_from_slice(args);
    git_in_repo(dir, &full)
}

/// `pipishrimp relay-status`. Exit 0 when the report was printed (including "nothing is running"),
/// 1 when an id matches nothing or more than one run, 2 when `here` is asked outside a git
/// repository. `here` limits the runs without an id to the repository of `cwd`.
pub fn show<W: Write>(
    w: &mut W,
    root: &Path,
    cwd: &Path,
    which: Option<&str>,
    here: bool,
    json_out: bool,
) -> i32 {
    let all = match try_runs(root) {
        Ok(all) => all,
        Err(e) => {
            eprintln!("relay-status: cannot read {}: {e}", root.display());
            return 2;
        }
    };
    let mut this = Here::new(cwd);
    if here && !this.in_git() {
        eprintln!("relay-status: --here needs a git repository");
        return 2;
    }
    let mut chosen: Vec<&Value> = match which {
        None => all
            .iter()
            .filter(|r| {
                r["finished"].as_bool() != Some(true)
                    && (!is_interrupted(r) && alive(r) == Some(true)
                        // Its relay is gone and what it started is not.
                        || state_word(r) == "interrupted"
                            && still_running(&root.join(r["id"].as_str().unwrap_or(""))).is_some())
            })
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
    // How many of `chosen`, from the front, belong to this repository.
    let mut own = 0;
    let mut elsewhere = 0;
    if which.is_none() {
        let (mine, others): (Vec<&Value>, Vec<&Value>) =
            chosen.into_iter().partition(|r| this.owns(r));
        own = mine.len();
        chosen = mine;
        if here {
            elsewhere = others.len();
        } else {
            chosen.extend(others);
        }
    }
    if chosen.is_empty() {
        if json_out {
            let _ = writeln!(w, "[]");
        } else if here {
            let more = if elsewhere > 0 {
                format!(" ({elsewhere} elsewhere)")
            } else {
                String::new()
            };
            let _ = writeln!(w, "no relay is running for this repository{more}");
        } else {
            let _ = writeln!(w, "no relay is running");
        }
        return 0;
    }
    let views: Vec<View> = chosen
        .iter()
        .map(|r| {
            let mut v = view(root, r);
            if let Some(id) = continued_as(&all, r) {
                v.json["continued_as"] = json!(id);
            }
            v
        })
        .collect();
    if json_out {
        let _ = writeln!(
            w,
            "{}",
            Value::Array(views.iter().map(|v| v.json.clone()).collect())
        );
        return 0;
    }
    let full = if which.is_none() && views.len() > MAX_FULL_BLOCKS {
        own
    } else {
        views.len()
    };
    for (i, v) in views.iter().take(full).enumerate() {
        if i > 0 {
            let _ = writeln!(w);
        }
        write_text(w, v);
    }
    if full > 0 && full < views.len() {
        let _ = writeln!(w);
    }
    for v in views.iter().skip(full) {
        write_line(w, v);
    }
    0
}

struct View {
    /// The stage number says nothing about the chain's length: print it without `/M`.
    bare_stage: bool,
    json: Value,
    /// When this stage started (unix seconds), from `live.json`. Absent between stages.
    stage_started: Option<u64>,
    /// When `last_action` last changed (unix seconds). Absent before the first action.
    action_since: Option<u64>,
    checking: bool,
    /// How long relay has been checking the result, when `checking.json` is there.
    checking_secs: Option<u64>,
    /// Name of the run's repository, already cleaned for printing.
    repo: String,
    /// Acceptance command on the untouched checkout, before stage 1 exists.
    starting: bool,
    /// Stopped gracefully during the acceptance preflight, before stage 1 started.
    stopped_preflight: bool,
    /// The last recorded stage was marked interrupted.
    stage_interrupted: bool,
    /// That interrupted stage was stopped while running acceptance (not skipped).
    accept_interrupted: bool,
    /// The process is gone, or we cannot tell and nothing is live on disk. Elapsed and quiet
    /// stay put; the text says "was doing".
    past: bool,
    /// Agent whose usage limit a waiting relay is waiting on (kept separate from the last stage).
    waiting_agent: Option<String>,
    /// Local time (`HH:MM`, or `Sat 12-26 09:01` when not today) when the wait ends.
    waiting_until: Option<String>,
    /// Message recorded when the run finished out of usage.
    out_of_usage_msg: Option<String>,
    /// The live agent's `doing`, said instead of its last action.
    doing: Option<String>,
    /// The check host and for how long, while the check waits for another relay's.
    lock_wait: Option<(String, u64)>,
    /// The process group that outlived its relay, and whether it is the agent or the check.
    orphan: Option<(u32, &'static str)>,
}

fn view(root: &Path, run: &Value) -> View {
    let dir = root.join(run["id"].as_str().unwrap_or(""));
    let live = read_live(&dir);
    // Written when the agent stops, removed when the stage result is recorded. Present while
    // relay commits and runs acceptance, and left behind if relay is killed there.
    let checking_note = if live.is_none() {
        // One with only a process group is the check before the first stage.
        read_object(&dir.join("checking.json"))
            .filter(|c| c.get("stage").is_some() || c.get("pgid").is_none())
    } else {
        None
    };
    let clock = now();
    let state = state_word(run);
    // Dead, or not knowable and no agent is writing `live.json`. Not "now".
    let past = state == "interrupted" || (state == "unfinished" && live.is_none());
    let is_finished = state == "finished" || state == "out of usage";
    // Read `waiting.json` for a live wait or a kill mid-wait, and `interrupted_waiting` from
    // `run.json` when Ctrl-C / SIGTERM removed `waiting.json`.
    let waiting_note = if live.is_none() && !is_finished {
        read_object(&dir.join("waiting.json")).or_else(|| {
            past.then(|| {
                run["interrupted_waiting"]
                    .is_object()
                    .then(|| run["interrupted_waiting"].clone())
            })
            .flatten()
        })
    } else {
        None
    };
    let waiting_agent = waiting_note
        .as_ref()
        .and_then(|w| w["agent"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let waiting_until = waiting_note.as_ref().and_then(|w| {
        w["until"]
            .as_i64()
            .and_then(|ts| format_local_time(ts, clock as i64))
            .or_else(|| {
                w["until_hhmm"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
    });
    let lock_wait = (!past && !is_finished && live.is_none())
        .then(|| read_object(&dir.join("lockwait.json")))
        .flatten()
        .and_then(|w| {
            let host = w["host"].as_str()?.to_string();
            Some((host, clock.saturating_sub(w["since"].as_u64()?)))
        });
    let out_of_usage_msg = (state == "out of usage")
        .then(|| {
            run["out_of_usage"]["message"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .flatten();
    let started_at = run["started"].as_u64().unwrap_or(clock);
    let last_event = live
        .as_ref()
        .and_then(|l| l["last_event"].as_u64())
        .or_else(|| {
            checking_note
                .as_ref()
                .and_then(|c| c["last_event"].as_u64())
        });
    // A finished run ended when it ended (or when `run.json` was last written for older records).
    // A past run stops at its last event, `ended`, or the last time `run.json` was written.
    let elapsed_end = if is_finished {
        run["ended"]
            .as_u64()
            .or_else(|| file_mtime(&dir.join("run.json")))
            .unwrap_or(started_at)
    } else if past {
        last_event
            .or_else(|| run["ended"].as_u64())
            .or_else(|| file_mtime(&dir.join("run.json")))
            .unwrap_or(started_at)
    } else {
        clock
    };
    let elapsed = elapsed_end.saturating_sub(started_at);
    let last_stage = run["stages"].as_array().and_then(|s| s.last());
    let last_stage_interrupted =
        last_stage.is_some_and(|s| s["interrupted"].as_bool() == Some(true));
    let (
        mut stage,
        mut agent,
        mut model,
        mut quiet,
        mut action,
        mut tools,
        mut stage_started,
        mut action_since,
    ) = match &live {
        Some(live) => (
            live["stage"].as_u64().unwrap_or(0),
            live["agent"].as_str().map(str::to_string),
            live["model"].as_str().map(str::to_string),
            // Quiet is how long the live agent has been silent. Once it is in the past that
            // number is not known, and `now - last_event` would grow on every look.
            if past {
                None
            } else {
                live["last_event"].as_u64().map(|t| clock.saturating_sub(t))
            },
            live["last_action"].as_str().map(str::to_string),
            live["tool_calls"].as_u64(),
            live["started"].as_u64().or(live["last_event"].as_u64()),
            live["action_since"].as_u64(),
        ),
        None => (
            last_stage.and_then(|s| s["n"].as_u64()).unwrap_or(0),
            last_stage
                .and_then(|s| s["agent"].as_str())
                .map(str::to_string),
            last_stage
                .and_then(|s| s["model"].as_str())
                .map(str::to_string),
            None,
            last_stage
                .filter(|s| past && s["interrupted"].as_bool() == Some(true))
                .and_then(|s| s["last_action"].as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            None,
            None,
            None,
        ),
    };
    let mut repair = match &live {
        Some(live) => live["repair"].as_u64().zip(live["repair_max"].as_u64()),
        None => last_stage.and_then(|s| s["repair"].as_u64().zip(s["repair_max"].as_u64())),
    };
    // The agent has stopped: `live.json` is gone, but `stageN.events.jsonl` is already there
    // and the stage is not in `run.json` yet. That window is the commit and the acceptance
    // command, which can take minutes. Without this, stage 1 looks like "still starting".
    let pending = (live.is_none() && waiting_note.is_none())
        .then(|| {
            checking_note
                .as_ref()
                .and_then(|c| c["stage"].as_u64())
                .filter(|n| *n > 0)
                .or_else(|| event_stage(&dir))
        })
        .flatten()
        .filter(|n| *n > stage);
    if let Some(n) = pending {
        stage = n;
        let (chain_agent, chain_model) = chain_slot(run, n);
        let note = checking_note
            .as_ref()
            .filter(|c| c["stage"].as_u64() == Some(n));
        let note_agent = note
            .and_then(|c| c["agent"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(recorded_agent) = note_agent {
            agent = Some(recorded_agent);
            model = note
                .and_then(|c| c["model"].as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        } else {
            agent = chain_agent;
            model = chain_model;
        }
        repair = note.and_then(|c| c["repair"].as_u64().zip(c["repair_max"].as_u64()));
        quiet = None;
        action = None;
        tools = None;
        stage_started = None;
        action_since = None;
    }
    if let Some(text) = checking_note
        .as_ref()
        .filter(|_| past)
        .and_then(|c| c["last_action"].as_str())
        .filter(|s| !s.is_empty())
    {
        action = Some(text.to_string());
    }
    let chain_len = run["chain"]
        .as_array()
        .map(|c| c.len() as u64)
        .unwrap_or_else(|| {
            run["stages"]
                .as_array()
                .map(|s| s.len() as u64)
                .unwrap_or(0)
        });
    let after_review = live.as_ref().is_some_and(|l| l["after_review"].is_u64())
        || checking_note
            .as_ref()
            .is_some_and(|c| c["stage"].as_u64() == Some(stage) && c["after_review"].is_u64());
    let bare_stage =
        stage > chain_len || after_review || repeats_an_agent(run, stage, agent.as_deref(), repair);
    // A retried last agent is a stage past the chain: `stages` in JSON never falls behind it.
    let stages = chain_len.max(stage);
    let worktree = run["worktree"].as_str().unwrap_or("");
    let files = files_changed(worktree, run["base"].as_str().unwrap_or(""));
    // How long the current action has been the current action. Null before the first one.
    let action_secs = action_since.map(|t| clock.saturating_sub(t));
    // Only a process we know is alive, before any stage, is "starting". A past run is not.
    let starting = live.is_none()
        && checking_note.is_none()
        && waiting_note.is_none()
        && state == "running"
        && stage == 0;
    // A review that runs now, or that relay was stopped in.
    let stopped_review = run["reviews"]
        .as_array()
        .and_then(|r| r.last())
        .filter(|r| {
            past && live.is_none()
                && r["how"]
                    .as_str()
                    .is_some_and(|h| h.starts_with("interrupted"))
        });
    let review = live
        .as_ref()
        .and_then(|l| l["review"].as_u64())
        .or_else(|| stopped_review.and_then(|r| r["n"].as_u64()));
    if let Some(r) = stopped_review {
        agent = r["agent"].as_str().map(str::to_string);
        model = r["model"].as_str().map(str::to_string);
    }
    let stopped_preflight = past
        && live.is_none()
        && checking_note.is_none()
        && waiting_note.is_none()
        && is_interrupted(run)
        && stage == 0
        && review.is_none();
    let stage_interrupted =
        past && live.is_none() && checking_note.is_none() && last_stage_interrupted;
    let accept_interrupted = stage_interrupted
        && last_stage
            .and_then(|s| s["how"].as_str())
            .is_some_and(|h| h.contains("acceptance interrupted"));
    // The file is written once, when the agent stops; its `last_event` can be much older.
    let checking_secs = checking_note
        .as_ref()
        .filter(|_| !past && !is_finished && waiting_note.is_none())
        .and_then(|_| file_mtime(&dir.join("checking.json")))
        .map(|t| clock.saturating_sub(t));
    let checking = live.is_none() && waiting_note.is_none() && !is_finished;
    let orphan = (state == "interrupted")
        .then(|| still_running(&dir))
        .flatten();
    let mut json = json!({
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
        "action_secs": action_secs,
        "tool_calls": tools,
        "files_changed": files,
        "waiting_agent": waiting_agent,
        "waiting_until": waiting_until,
        "out_of_usage": run.get("out_of_usage").cloned().unwrap_or(Value::Null),
        "unproven": run.get("unproven").cloned().unwrap_or(Value::Null),
        "not_checked": run.get("not_checked").cloned().unwrap_or(Value::Null),
        "accepted": run.get("accepted").cloned().unwrap_or(Value::Null),
        "cautions": run.get("cautions").cloned().unwrap_or_else(|| json!([])),
        "starting": starting,
        // As the text says "checking the result": not before the first stage, not of a dead run.
        "checking": checking && !past && !starting,
        "checking_secs": checking_secs,
        "lock_host": lock_wait.as_ref().map(|(host, _)| host),
        "lock_wait_secs": lock_wait.as_ref().map(|(_, secs)| secs),
        "still_running_pgid": orphan.map(|(pgid, _)| pgid),
    });
    if let Some(obj) = json.as_object_mut() {
        if let Some(n) = review {
            obj.insert("review".to_string(), json!(n));
        }
        if let Some(reviews) = run.get("reviews") {
            obj.insert("reviews".to_string(), reviews.clone());
        }
    }
    if let (Some((round, max)), Some(obj)) = (repair, json.as_object_mut()) {
        obj.insert("repair".to_string(), json!(round));
        obj.insert("repair_max".to_string(), json!(max));
    }
    View {
        json,
        bare_stage,
        stage_started,
        action_since,
        checking,
        checking_secs,
        repo: repo_name(run),
        starting,
        stopped_preflight,
        stage_interrupted,
        accept_interrupted,
        past,
        waiting_agent,
        waiting_until,
        out_of_usage_msg,
        doing: live
            .as_ref()
            .and_then(|l| l["doing"].as_str())
            .map(str::to_string),
        lock_wait,
        orphan,
    }
}

fn file_mtime(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

fn read_live(dir: &Path) -> Option<Value> {
    read_object(&dir.join("live.json"))
}

fn read_object(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.is_object().then_some(v)
}

/// Highest `stageN.events.jsonl` in the run directory. `None` when a stage has not started.
fn event_stage(dir: &Path) -> Option<u64> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut best: Option<u64> = None;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix("stage") else {
            continue;
        };
        let Some(n) = rest.strip_suffix(".events.jsonl") else {
            continue;
        };
        let Ok(n) = n.parse::<u64>() else {
            continue;
        };
        if n == 0 {
            continue;
        }
        best = Some(best.map_or(n, |b| b.max(n)));
    }
    best
}

/// Chain entries are `agent` or `agent:model`. A stage past the chain is the last agent, retried.
fn chain_slot(run: &Value, stage: u64) -> (Option<String>, Option<String>) {
    let Some(chain) = run["chain"].as_array() else {
        return (None, None);
    };
    if chain.is_empty() || stage == 0 {
        return (None, None);
    }
    let idx = (stage as usize - 1).min(chain.len() - 1);
    let Some(entry) = chain.get(idx).and_then(Value::as_str) else {
        return (None, None);
    };
    let entry = entry.trim();
    let (name, model) = match entry.split_once(':') {
        Some((name, model)) => (name.trim(), model.trim()),
        None => (entry, ""),
    };
    (
        if name.is_empty() {
            None
        } else {
            Some(name.to_string())
        },
        if model.is_empty() {
            None
        } else {
            Some(model.to_string())
        },
    )
}

fn state_word(run: &Value) -> &'static str {
    if run["finished"].as_bool() == Some(true) {
        if run["accepted"].as_bool() != Some(true) && run["out_of_usage"].is_object() {
            "out of usage"
        } else {
            "finished"
        }
    } else if is_interrupted(run) {
        "interrupted"
    } else {
        match alive(run) {
            Some(true) => "running",
            Some(false) => "interrupted",
            None => "unfinished",
        }
    }
}

/// `  in <repo>`, or nothing when the run recorded none.
fn in_repo(v: &View) -> String {
    if v.repo.is_empty() {
        String::new()
    } else {
        format!("  in {}", v.repo)
    }
}

fn stage_and_agent(v: &View) -> String {
    let stage = v.json["stage"].as_u64().unwrap_or(0);
    let stages = v.json["stages"].as_u64().unwrap_or(0);
    let agent = one_line(v.json["agent"].as_str().unwrap_or("?"), usize::MAX);
    let repair = match (v.json["repair"].as_u64(), v.json["repair_max"].as_u64()) {
        (Some(round), Some(max)) => format!("  repair {round}/{max}"),
        _ => String::new(),
    };
    let of = if v.bare_stage {
        String::new()
    } else {
        format!("/{stages}")
    };
    if let Some(n) = v.json["review"].as_u64() {
        return format!("review {n} {agent}");
    }
    format!("stage {stage}{of} {agent}{repair}")
}

/// Whether stage `stage`, or one before it, was a repair or a retry of the last agent. A retry is
/// not recorded as such: it follows a silent or early end with the same agent, where the chain
/// names another.
fn repeats_an_agent(
    run: &Value,
    stage: u64,
    agent: Option<&str>,
    repair: Option<(u64, u64)>,
) -> bool {
    if repair.is_some() {
        return true;
    }
    let mut before: Option<&Value> = None;
    for s in run["stages"].as_array().into_iter().flatten() {
        let n = s["n"].as_u64().unwrap_or(0);
        if n > stage {
            break;
        }
        if !s["repair"].is_null()
            || !s["after_review"].is_null()
            || is_retry(run, before, n, s["agent"].as_str())
        {
            return true;
        }
        before = Some(s);
    }
    // The current stage may not be recorded yet.
    before.is_some_and(|b| b["n"].as_u64() < Some(stage)) && is_retry(run, before, stage, agent)
}

fn is_retry(run: &Value, before: Option<&Value>, n: u64, agent: Option<&str>) -> bool {
    before.is_some_and(|b| {
        (b["stalled"].as_bool() == Some(true) || b["ended_early"].as_bool() == Some(true))
            && b["agent"].as_str() == agent
            && chain_slot(run, n).0.as_deref() != agent
    })
}

fn waiting_phrase(agent: Option<&str>, until: &str) -> String {
    let until = one_line(until, 32);
    match agent.filter(|s| !s.is_empty()) {
        Some(agent) => format!("waiting for {} usage until {until}", one_line(agent, 64)),
        None => format!("waiting for usage until {until}"),
    }
}

fn lock_phrase(host: &str, secs: u64) -> String {
    format!(
        "waiting for another check on {} (for {})",
        one_line(host, 128),
        compact_duration(secs)
    )
}

/// The changed-file count, `--` when it cannot be known.
fn files_word(v: &View) -> String {
    match v.json["files_changed"].as_u64() {
        Some(n) => n.to_string(),
        None => "--".to_string(),
    }
}

/// One run on one line.
fn write_line<W: Write>(w: &mut W, v: &View) {
    let id = v.json["id"].as_str().unwrap_or("?");
    let elapsed = compact_duration(v.json["elapsed_secs"].as_u64().unwrap_or(0));
    let stage = if v.starting {
        "starting".to_string()
    } else {
        stage_and_agent(v)
    };
    let repo = in_repo(v);
    let files = files_word(v);
    let quiet = v.json["quiet_secs"]
        .as_u64()
        .map(|q| format!("  quiet {}", compact_duration(q)))
        .unwrap_or_default();
    let waiting = v
        .waiting_until
        .as_deref()
        .map(|until| format!("  {}", waiting_phrase(v.waiting_agent.as_deref(), until)))
        .or_else(|| {
            let (host, secs) = v.lock_wait.as_ref()?;
            Some(format!("  {}", lock_phrase(host, *secs)))
        })
        .unwrap_or_default();
    let orphan = v
        .orphan
        .map(|(pgid, what)| format!("  {what} still running: kill -- -{pgid}"))
        .unwrap_or_default();
    let continued = v.json["continued_as"]
        .as_str()
        .map(|next| format!("  continued as {}", one_line(next, 200)))
        .unwrap_or_default();
    let _ = writeln!(
        w,
        "{id}  {elapsed}  {stage}{repo}  files changed {files}{quiet}{waiting}{orphan}{continued}"
    );
}

fn write_text<W: Write>(w: &mut W, v: &View) {
    let id = v.json["id"].as_str().unwrap_or("?");
    let state = match v.json["continued_as"].as_str() {
        Some(next) => format!("continued as {}", one_line(next, 200)),
        None => v.json["state"].as_str().unwrap_or("?").to_string(),
    };
    let elapsed = compact_duration(v.json["elapsed_secs"].as_u64().unwrap_or(0));
    let repo = in_repo(v);
    if v.starting {
        // No stage yet: the relay is running `--accept` on the checkout it has not touched.
        let _ = writeln!(
            w,
            "{id}  {state} {elapsed}  starting: checking the acceptance command{repo}"
        );
    } else if v.stopped_preflight {
        let _ = writeln!(
            w,
            "{id}  {state} {elapsed}  stopped during the acceptance preflight{repo}"
        );
    } else {
        let stage = stage_and_agent(v);
        let _ = writeln!(w, "{id}  {state} {elapsed}  {stage}{repo}");
    }
    let _ = writeln!(
        w,
        "  task     {}",
        one_line(v.json["task"].as_str().unwrap_or(""), 100)
    );
    write_doing(w, v);
    if let Some((pgid, what)) = v.orphan {
        let _ = writeln!(
            w,
            "  note     relay is gone but the {what} is still running; stop it with: kill -- -{pgid}"
        );
    }
    let quiet = match v.json["quiet_secs"].as_u64() {
        Some(q) => compact_duration(q),
        None => "--".to_string(),
    };
    let tools = match v.json["tool_calls"].as_u64() {
        Some(n) => n.to_string(),
        None => "--".to_string(),
    };
    let files = files_word(v);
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
    if let Some((host, secs)) = &v.lock_wait {
        let _ = writeln!(w, "  doing    {}", lock_phrase(host, *secs));
        return;
    }
    if v.starting {
        return;
    }
    if v.stopped_preflight {
        let _ = writeln!(w, "  was doing checking the acceptance command");
        return;
    }
    if let Some(until) = &v.waiting_until {
        let label = if v.past { "was doing" } else { "doing   " };
        let _ = writeln!(
            w,
            "  {label} {}",
            waiting_phrase(v.waiting_agent.as_deref(), until)
        );
        return;
    }
    if v.past && v.json["review"].is_u64() {
        let _ = writeln!(w, "  was doing reviewing the change");
        return;
    }
    let body = if v.checking || v.stage_started.is_none() {
        if v.json["state"].as_str() == Some("out of usage") {
            match &v.out_of_usage_msg {
                Some(msg) => format!("out of usage ({})", one_line(msg, 120)),
                None => "out of usage".to_string(),
            }
        } else if v.json["state"].as_str() == Some("finished") {
            if v.json["not_checked"].as_bool() == Some(true) {
                "finished, not checked".to_string()
            } else {
                let unproven = &v.json["unproven"];
                match (unproven["agent"].as_str(), unproven["how"].as_str()) {
                    (Some(agent), Some(how)) => format!(
                        "finished, not accepted: {} {}, and the check passed before any agent ran",
                        one_line(agent, 40),
                        one_line(how, 120)
                    ),
                    _ => "finished".to_string(),
                }
            }
        } else if v.past {
            if v.stage_interrupted && !v.accept_interrupted {
                match v.json["last_action"].as_str().filter(|s| !s.is_empty()) {
                    Some(action) => format!("interrupted (last: {})", one_line(action, 120)),
                    None => "interrupted".to_string(),
                }
            } else {
                match v.json["last_action"].as_str().filter(|s| !s.is_empty()) {
                    Some(action) => {
                        format!("checking the result (last: {})", one_line(action, 120))
                    }
                    None => "checking the result".to_string(),
                }
            }
        } else {
            match v.checking_secs {
                Some(secs) => format!("checking the result (for {})", compact_duration(secs)),
                None => "checking the result".to_string(),
            }
        }
    } else if let Some(doing) = &v.doing {
        one_line(doing, 140)
    } else if let Some(action) = v.json["last_action"].as_str().filter(|s| !s.is_empty()) {
        // The age is when this action started, not when the stage did.
        let when = ago(v.action_since.or(v.stage_started).unwrap_or(0));
        format!("{}   (started {when})", one_line(action, 120))
    } else {
        let when = ago(v.stage_started.unwrap_or(0));
        format!("thinking (started {when})")
    };
    // Gone, or not knowable and not live: this is what it was doing.
    if v.past {
        let _ = writeln!(w, "  was doing {body}");
    } else {
        let _ = writeln!(w, "  doing    {body}");
    }
}

/// Lines of `git status --porcelain --untracked-files=all` in the worktree, plus paths committed
/// since `base`, each path once. `None` when the worktree directory is gone. Without
/// `--untracked-files=all` a new directory is one line, so its files would count as one.
fn files_changed(worktree: &str, base: &str) -> Option<usize> {
    let path = Path::new(worktree);
    if worktree.is_empty() || !path.is_dir() {
        return None;
    }
    let mut paths = BTreeSet::new();
    for line in git(path, &["status", "--porcelain", "--untracked-files=all"]).lines() {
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
    Some(paths.len())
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
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, false),
            0
        );
        assert_eq!(String::from_utf8(out).unwrap(), "no relay is running\n");
        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, true),
            0
        );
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
        live.set("started", json!(clock.saturating_sub(2)));
        let mut stage = live.start_stage(1, "cursor-agent", Some("gpt"));
        stage.line("{}", Some("shell: xcodebuild build"), 57);
        // Stage began 100s ago; the action began then too; the last line arrived 40s ago.
        let path = live.dir().join("live.json");
        let mut body: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        body["started"] = json!(clock.saturating_sub(100));
        body["last_event"] = json!(clock.saturating_sub(40));
        body["action_since"] = json!(clock.saturating_sub(100));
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
        done.set("started", json!(clock));
        done.finish(true);

        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, false),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("relay-9-1-0"), "{text}");
        assert!(!text.contains("relay-9-0-0"), "{text}");
        assert!(!text.contains("relay-8-0-0"), "{text}");
        assert!(
            (2..=10).any(|n| text.contains(&format!("running {n}s"))),
            "{text}"
        );
        assert!(text.contains("stage 1/2 cursor-agent"), "{text}");
        assert!(text.contains("make the build pass please"), "{text}");
        assert!(
            text.contains("doing    shell: xcodebuild build   (started 1m ago)"),
            "{text}"
        );
        let quiet_ok = (40..=50).any(|n| text.contains(&format!("quiet    {n}s")));
        assert!(quiet_ok, "{text}");
        assert!(text.contains("tools 57"), "{text}");
        assert!(text.contains("files changed --"), "{text}");
        assert!(text.contains("worktree /no/such/worktree"), "{text}");

        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, true),
            0
        );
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
        assert!(rows[0]["files_changed"].is_null());
        assert_eq!(rows[0]["repo"], "/repo");
        assert_eq!(rows[0]["branch"], "relay/1-2-0");
        let quiet = rows[0]["quiet_secs"].as_u64().unwrap();
        assert!((40..=45).contains(&quiet), "{quiet}");
        let elapsed = rows[0]["elapsed_secs"].as_u64().unwrap();
        assert!((2..=10).contains(&elapsed), "{elapsed}");
        let action_secs = rows[0]["action_secs"].as_u64().unwrap();
        assert!((100..=120).contains(&action_secs), "{action_secs}");

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-9-0"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("relay-9-0-0") && text.contains("interrupted"),
            "{text}"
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
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-9-1-0"),
                false,
                false
            ),
            0
        );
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
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-1-"),
                false,
                false
            ),
            1
        );
        // the branch name picks its run too
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay/1"),
                false,
                true
            ),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["id"], "relay-1");
        // ids are stored with `/` turned into `-`, so this exact id is `relay-1`
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-1"),
                false,
                true
            ),
            0
        );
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
        assert_eq!(files_changed("/no/such/worktree", "abc"), None);
        assert_eq!(files_changed("", "abc"), None);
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
        assert_eq!(files_changed(&dir.path().to_string_lossy(), base), Some(2));
    }

    #[test]
    fn action_age_is_not_the_stage_age_and_thinking_comes_first() {
        let root = tempfile::tempdir().unwrap();
        let clock = now();
        let mut log = RunLog::create(
            root.path(),
            "relay/2-4-0",
            meta("think first", "/no/such/worktree"),
        )
        .unwrap();
        let _stage = log.start_stage(1, "cursor-agent", Some("gpt"));
        let path = log.dir().join("live.json");
        let mut body: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        body["started"] = json!(clock.saturating_sub(20));
        std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).unwrap();

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-2-4-0"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        let thinking =
            (20..=40).any(|n| text.contains(&format!("doing    thinking (started {n}s ago)")));
        assert!(thinking, "{text}");
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-2-4-0"),
                false,
                true
            ),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert!(rows[0]["action_secs"].is_null(), "{rows:?}");

        body["last_action"] = json!("shell: cargo test");
        body["action_since"] = json!(clock.saturating_sub(200));
        std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).unwrap();
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-2-4-0"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("doing    shell: cargo test   (started 3m ago)"),
            "{text}"
        );
        assert!(!text.contains("started 20s ago"), "{text}");
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-2-4-0"),
                false,
                true
            ),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        let action_secs = rows[0]["action_secs"].as_u64().unwrap();
        assert!((200..=230).contains(&action_secs), "{action_secs}");

        body["doing"] = json!("thinking, last: shell: cargo test");
        std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).unwrap();
        let mut out = Vec::new();
        let which = Some("relay-2-4-0");
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), which, false, false),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("doing    thinking, last: shell: cargo test\n"),
            "{text}"
        );
    }

    #[test]
    fn a_finished_run_elapsed_is_ended_minus_started() {
        let root = tempfile::tempdir().unwrap();
        let clock = now();
        let mut done = RunLog::create(
            root.path(),
            "relay/3-0-0",
            meta("done task", "/no/such/worktree"),
        )
        .unwrap();
        done.set("started", json!(clock.saturating_sub(10_000)));
        done.finish(true);
        done.set("ended", json!(clock.saturating_sub(8_000)));
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-3-0-0"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("finished 33m"), "{text}");
        assert!(text.contains("doing    finished"), "{text}");
        assert!(!text.contains("was doing"), "{text}");
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-3-0-0"),
                false,
                true
            ),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["elapsed_secs"], 2_000);
    }

    #[cfg(unix)]
    #[test]
    fn an_interrupted_run_stops_at_its_last_event_and_says_was_doing() {
        let root = tempfile::tempdir().unwrap();
        let clock = now();
        let mut dead = RunLog::create(
            root.path(),
            "relay/3-1-0",
            meta("died mid tool", "/no/such/worktree"),
        )
        .unwrap();
        dead.set("started", json!(clock.saturating_sub(10_000)));
        dead.set("pid", json!(0x7fff_fff0_u32));
        let mut stage = dead.start_stage(1, "agy", None);
        stage.line("{}", Some("shell: cargo test"), 2);
        let path = dead.dir().join("live.json");
        let mut body: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        body["last_event"] = json!(clock.saturating_sub(8_000));
        body["action_since"] = json!(clock.saturating_sub(8_200));
        std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).unwrap();
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-3-1-0"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("interrupted 33m"), "{text}");
        assert!(text.contains("was doing shell: cargo test"), "{text}");
        assert!(!text.contains("  doing    "), "{text}");
        // Quiet is not "now minus the last event": that grows every time someone looks.
        assert!(text.contains("quiet    --"), "{text}");
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-3-1-0"),
                false,
                true
            ),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["state"], "interrupted");
        assert_eq!(rows[0]["elapsed_secs"], 2_000);
        assert!(rows[0]["quiet_secs"].is_null(), "{rows:?}");
    }

    #[test]
    fn a_retried_last_stage_does_not_pass_the_chain_length() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(
            root.path(),
            "relay/6-0-0",
            json!({
                "task": "retry",
                "chain": ["agy"],
                "accept": "true",
                "repo": "/repo",
                "branch": "relay/6-0-0",
                "base": "abc",
                "worktree": "/no/such/worktree",
            }),
        )
        .unwrap();
        let mut stage = log.start_stage(2, "agy", None);
        stage.line("{}", Some("shell: cargo test"), 1);
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-6-0-0"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("stage 2 agy"), "{text}");
        assert!(!text.contains("stage 2/"), "{text}");
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-6-0-0"),
                false,
                true
            ),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["stage"], 2);
        assert_eq!(rows[0]["stages"], 2);
    }

    #[test]
    fn a_stage_after_a_retry_is_printed_without_the_chain_length() {
        let run = json!({
            "chain": ["agy", "claude"],
            "stages": [{"n": 1, "agent": "agy", "stalled": true}],
        });
        assert!(repeats_an_agent(&run, 2, Some("agy"), None));
        assert!(!repeats_an_agent(&run, 2, Some("claude"), None));
        assert!(!repeats_an_agent(&run, 1, Some("agy"), None));
        let twice = json!({"chain": ["agy", "agy"], "stages": run["stages"]});
        assert!(!repeats_an_agent(&twice, 2, Some("agy"), None));
    }

    #[test]
    fn before_the_first_stage_it_is_checking_the_acceptance_command() {
        let root = tempfile::tempdir().unwrap();
        let _log = RunLog::create(
            root.path(),
            "relay/6-1-0",
            meta("before agents", "/no/such/worktree"),
        )
        .unwrap();
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-6-1-0"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        // Unix can see this process. Elsewhere liveness is unknown and, with no live.json,
        // the run is already in the past.
        #[cfg(unix)]
        {
            assert!(
                text.contains("starting: checking the acceptance command"),
                "{text}"
            );
            assert!(!text.contains("was doing"), "{text}");
            assert!(!text.contains("checking the result"), "{text}");
            assert!(!text.contains("stage "), "{text}");
            assert!(!text.contains('?'), "{text}");
        }
        #[cfg(not(unix))]
        {
            assert!(text.contains("was doing"), "{text}");
            assert!(!text.contains("starting:"), "{text}");
        }
    }

    #[test]
    fn status_text_replaces_control_characters_in_task_action_and_agent() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(
            root.path(),
            "relay/4-1-0",
            meta("fix\u{1}the\ntest", "/no/such/worktree"),
        )
        .unwrap();
        let mut stage = log.start_stage(1, "agy\u{7}x", None);
        stage.line("{}", Some("shell:\u{1b}cargo\u{0}test"), 1);
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-4-1-0"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("fix the test"), "{text}");
        assert!(text.contains("agy x"), "{text}");
        assert!(text.contains("shell: cargo test"), "{text}");
        assert!(
            text.chars().all(|c| c == '\n' || !c.is_control()),
            "{text:?}"
        );
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-4-1-0"),
                false,
                true
            ),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert!(rows[0]["task"].as_str().unwrap().contains('\u{1}'));
        assert!(rows[0]["agent"].as_str().unwrap().contains('\u{7}'));
    }

    #[test]
    fn files_changed_counts_each_file_in_a_new_directory() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        let sub = dir.path().join("newdir");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("a.txt"), "a\n").unwrap();
        std::fs::write(sub.join("b.txt"), "b\n").unwrap();
        assert_eq!(files_changed(&dir.path().to_string_lossy(), ""), Some(2));
    }

    #[test]
    fn status_git_does_not_take_the_index_lock() {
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
        assert!(base.len() >= 7, "{base}");
        std::fs::write(dir.path().join("b.txt"), "b\n").unwrap();
        // Held by the agent. `status` must not wait on it or replace it.
        let lock = dir.path().join(".git/index.lock");
        std::fs::write(&lock, "held\n").unwrap();
        assert_eq!(files_changed(&dir.path().to_string_lossy(), base), Some(1));
        assert_eq!(std::fs::read_to_string(&lock).unwrap(), "held\n");
        let listed = git(
            dir.path(),
            &["status", "--porcelain", "--untracked-files=all"],
        );
        assert!(
            !listed.contains("index.lock") && !listed.to_lowercase().contains("unable to create"),
            "{listed}"
        );
    }

    #[test]
    fn after_the_agent_stops_status_says_it_is_checking_the_result() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(
            root.path(),
            "relay/5-1-0",
            meta("while accepting", "/no/such/worktree"),
        )
        .unwrap();
        {
            let mut stage = log.start_stage(1, "cursor-agent", Some("gpt"));
            stage.line("{}", Some("shell: cargo test"), 4);
            let mut out = Vec::new();
            assert_eq!(
                show(
                    &mut out,
                    root.path(),
                    Path::new(""),
                    Some("relay-5-1-0"),
                    false,
                    false
                ),
                0
            );
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains("shell: cargo test"), "{text}");
        }
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-5-1-0"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("stage 1/2 cursor-agent"), "{text}");
        assert!(!text.contains("starting:"), "{text}");
        // Still this process: present tense, and the agent's last command is not the current
        // one. Where the process cannot be checked, the same files are a run in the past.
        #[cfg(unix)]
        {
            assert!(text.contains("doing    checking the result"), "{text}");
            assert!(!text.contains("shell:"), "{text}");
            assert!(!text.contains("was doing"), "{text}");
        }
        #[cfg(not(unix))]
        {
            assert!(
                text.contains("was doing checking the result (last: shell: cargo test)"),
                "{text}"
            );
        }
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-5-1-0"),
                false,
                true
            ),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        #[cfg(unix)]
        assert!(rows[0]["last_action"].is_null(), "{rows:?}");
        #[cfg(not(unix))]
        assert_eq!(rows[0]["last_action"], "shell: cargo test");
        assert_eq!(rows[0]["model"], "gpt", "{rows:?}");
        assert!(rows[0]["tool_calls"].is_null(), "{rows:?}");
        assert_eq!(rows[0]["stage"], 1);
        assert_eq!(rows[0]["agent"], "cursor-agent");
    }

    #[test]
    fn a_killed_relay_keeps_the_action_in_live_json() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(
            root.path(),
            "relay/5-2-0",
            meta("killed mid command", "/no/such/worktree"),
        )
        .unwrap();
        let mut stage = log.start_stage(1, "agy", None);
        stage.line("{}", Some("shell: cargo test"), 2);
        // A killed process does not run Drop, so the last action stays on disk.
        std::mem::forget(stage);
        assert!(log.dir().join("live.json").is_file());
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-5-2-0"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("shell: cargo test"), "{text}");
        assert!(!text.contains("checking the result"), "{text}");
    }

    fn age_file(path: &Path, secs: u64) {
        use std::time::{Duration, SystemTime};
        let t = SystemTime::now()
            .checked_sub(Duration::from_secs(secs))
            .unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(t).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_interrupted_checking_window_freezes_elapsed_and_names_the_last_action() {
        let root = tempfile::tempdir().unwrap();
        let clock = now();
        let mut dead = RunLog::create(
            root.path(),
            "relay/3-2-0",
            meta("killed while accepting", "/no/such/worktree"),
        )
        .unwrap();
        dead.set("started", json!(clock.saturating_sub(10_000)));
        dead.set("pid", json!(0x7fff_fff0_u32));
        {
            let mut stage = dead.start_stage(1, "cursor-agent", Some("gpt"));
            stage.line("{}", Some("shell: cargo test"), 4);
        }
        let path = dead.dir().join("checking.json");
        assert!(
            path.is_file(),
            "drop writes checking.json before removing live.json"
        );
        assert!(!dead.dir().join("live.json").exists());
        let mut body: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        body["last_event"] = json!(clock.saturating_sub(8_000));
        body["last_action"] = json!("shell: cargo test");
        std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).unwrap();

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-3-2-0"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("interrupted 33m"), "{text}");
        assert!(
            text.contains("was doing checking the result (last: shell: cargo test)"),
            "{text}"
        );
        assert!(text.contains("quiet    --"), "{text}");
        assert!(!text.contains("starting:"), "{text}");
        assert!(!text.contains("  doing    "), "{text}");
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-3-2-0"),
                false,
                true
            ),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["elapsed_secs"], 2_000);
        assert!(rows[0]["quiet_secs"].is_null(), "{rows:?}");
        assert_eq!(rows[0]["last_action"], "shell: cargo test");
        assert_eq!(rows[0]["stage"], 1);
    }

    #[test]
    fn an_unfinished_run_with_unknown_liveness_and_no_live_json_is_in_the_past() {
        let root = tempfile::tempdir().unwrap();
        let clock = now();
        let mut log = RunLog::create(
            root.path(),
            "relay/3-3-0",
            meta("no process to check", "/no/such/worktree"),
        )
        .unwrap();
        let started = clock.saturating_sub(10_000);
        log.set("started", json!(started));
        let path = log.dir().join("run.json");
        let mut body: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        body.as_object_mut().unwrap().remove("pid");
        std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).unwrap();
        // Last write is the end. Not `started`, and not the clock: a clock end would be ~10000s.
        age_file(&path, 8_000);
        let expect = file_mtime(&path).unwrap().saturating_sub(started);

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-3-3-0"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(&format!("unfinished {}", compact_duration(expect))),
            "{text}"
        );
        assert!(text.contains("was doing"), "{text}");
        assert!(!text.contains("starting:"), "{text}");
        assert!(!text.contains("  doing    "), "{text}");
        assert!(text.contains("quiet    --"), "{text}");
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-3-3-0"),
                false,
                true
            ),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["state"], "unfinished");
        assert_eq!(rows[0]["elapsed_secs"], expect);
        assert!((1_900..=2_100).contains(&expect), "{expect}");
        assert!(rows[0]["quiet_secs"].is_null(), "{rows:?}");
    }

    #[test]
    fn old_finished_run_without_ended_uses_run_json_mtime() {
        let root = tempfile::tempdir().unwrap();
        let clock = now();
        let mut done = RunLog::create(
            root.path(),
            "relay/7-0-0",
            meta("old finished", "/no/such/worktree"),
        )
        .unwrap();
        let started = clock.saturating_sub(10_000);
        done.set("started", json!(started));
        done.finish(true);
        let path = done.dir().join("run.json");
        let mut body: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        body.as_object_mut().unwrap().remove("ended");
        std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).unwrap();
        age_file(&path, 8_000);
        let expect = file_mtime(&path).unwrap().saturating_sub(started);

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-7-0-0"),
                false,
                true
            ),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["state"], "finished");
        assert_eq!(rows[0]["elapsed_secs"], expect);
        assert!((1_900..=2_100).contains(&expect), "{expect}");
    }

    #[test]
    fn interrupted_preflight_and_stage_show_accurate_status_even_with_live_pid() {
        let root = tempfile::tempdir().unwrap();
        let clock = now();
        let mut pre = RunLog::create(
            root.path(),
            "relay/7-1-0",
            meta("preflight stop", "/no/such/worktree"),
        )
        .unwrap();
        pre.set("started", json!(clock.saturating_sub(30)));
        pre.set("interrupted", json!(true));
        pre.set("ended", json!(clock.saturating_sub(20)));

        // Must not be listed as running even though `pid` is this live process.
        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, false),
            0
        );
        assert_eq!(String::from_utf8(out).unwrap(), "no relay is running\n");

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-7-1-0"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("interrupted 10s"), "{text}");
        assert!(
            text.contains("stopped during the acceptance preflight"),
            "{text}"
        );
        assert!(!text.contains("stage 0/"), "{text}");
        assert!(!text.contains("checking the result"), "{text}");

        let mut st = RunLog::create(
            root.path(),
            "relay/7-2-0",
            meta("stage stop", "/no/such/worktree"),
        )
        .unwrap();
        st.set("started", json!(clock.saturating_sub(60)));
        st.stage(
            1,
            "",
            "",
            "",
            json!({
                "agent": "agy",
                "how": "interrupted (SIGINT) (last: shell: cargo test)",
                "interrupted": true,
                "last_action": "shell: cargo test",
            }),
        );
        st.set("interrupted", json!(true));
        st.set("ended", json!(clock.saturating_sub(10)));

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-7-2-0"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("interrupted 50s"), "{text}");
        assert!(
            text.contains("was doing interrupted (last: shell: cargo test)"),
            "{text}"
        );
        assert!(!text.contains("checking the result"), "{text}");

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-7-2-0"),
                false,
                true
            ),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["state"], "interrupted");
        assert_eq!(rows[0]["last_action"], "shell: cargo test");
        assert_eq!(rows[0]["elapsed_secs"], 50);

        let mut acc = RunLog::create(
            root.path(),
            "relay/7-3-0",
            meta("accept stop", "/no/such/worktree"),
        )
        .unwrap();
        acc.set("started", json!(clock.saturating_sub(60)));
        acc.stage(
            1,
            "",
            "",
            "",
            json!({
                "agent": "agy",
                "how": "interrupted (SIGINT) (acceptance interrupted)",
                "interrupted": true,
                "last_action": "edit: src/a.rs",
            }),
        );
        acc.set("interrupted", json!(true));
        acc.set("ended", json!(clock.saturating_sub(10)));
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-7-3-0"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("was doing checking the result (last: edit: src/a.rs)"),
            "{text}"
        );
    }

    #[test]
    fn unreadable_runs_dir_returns_error_code_2() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("not-a-dir");
        std::fs::write(&file, "").unwrap();
        let mut out = Vec::new();
        assert_eq!(show(&mut out, &file, Path::new(""), None, false, false), 2);
    }

    #[cfg(unix)]
    fn repository(parent: &Path, name: &str) -> std::path::PathBuf {
        let dir = parent.join(name);
        std::fs::create_dir(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        dir
    }

    fn run_in(root: &Path, n: u64, repo: &Path) -> RunLog {
        let mut body = meta("t", "/no/such/worktree");
        body["repo"] = json!(repo.display().to_string());
        let mut log = RunLog::create(root, &format!("relay/{n}-0-0"), body).unwrap();
        log.set("started", json!(now().saturating_sub(5) + n));
        log
    }

    fn status(root: &Path, cwd: &Path, which: Option<&str>, here: bool) -> (i32, String) {
        let mut out = Vec::new();
        let code = show(&mut out, root, cwd, which, here, false);
        (code, String::from_utf8(out).unwrap())
    }

    #[cfg(unix)]
    #[test]
    fn this_repository_comes_first_and_many_other_runs_are_one_line_each() {
        let root = tempfile::tempdir().unwrap();
        let repos = tempfile::tempdir().unwrap();
        let mine = repository(repos.path(), "mine");
        let other = repository(repos.path(), "other");
        let _own = run_in(root.path(), 1, &mine);
        let _others: Vec<RunLog> = (2..6).map(|n| run_in(root.path(), n, &other)).collect();

        let (_, text) = status(root.path(), &mine, None, false);
        assert!(text.starts_with("relay-1-0-0  running"), "{text}");
        assert!(
            text.contains("starting: checking the acceptance command  in mine\n"),
            "{text}"
        );
        assert_eq!(text.matches("  task     ").count(), 1, "{text}");
        let lines: Vec<&str> = text.lines().filter(|l| l.contains("in other")).collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert!(lines[0].starts_with("relay-5-0-0  "), "{text}");
        assert!(lines[0].ends_with("starting  in other  files changed --"));

        let outside = tempfile::tempdir().unwrap();
        let (_, text) = status(root.path(), outside.path(), None, false);
        assert_eq!(text.lines().count(), 5, "{text}");
        let (_, text) = status(root.path(), outside.path(), Some("relay-2-0-0"), false);
        assert!(text.contains("  task     "), "{text}");

        let mut out = Vec::new();
        assert_eq!(show(&mut out, root.path(), &mine, None, false, true), 0);
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0]["id"], "relay-1-0-0");
        assert!(rows.iter().all(|r| r["task"] == "t"), "{rows:?}");
    }

    #[cfg(unix)]
    #[test]
    fn here_keeps_the_worktrees_of_this_repository_only() {
        let root = tempfile::tempdir().unwrap();
        let repos = tempfile::tempdir().unwrap();
        let mine = repository(repos.path(), "mine");
        git(
            &mine,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--no-verify",
                "--allow-empty",
                "-m",
                "base",
            ],
        );
        git(&mine, &["worktree", "add", "-q", "../side"]);
        let side = repos.path().join("side");
        let other = repository(repos.path(), "other");

        assert_eq!(
            status(root.path(), &mine, None, true),
            (0, "no relay is running for this repository\n".to_string())
        );
        let _a = run_in(root.path(), 1, &other);
        assert_eq!(
            status(root.path(), &mine, None, true).1,
            "no relay is running for this repository (1 elsewhere)\n"
        );
        let _b = run_in(root.path(), 2, &side);
        let (_, text) = status(root.path(), &mine, None, true);
        assert!(
            text.contains("in side") && !text.contains("in other"),
            "{text}"
        );

        let outside = tempfile::tempdir().unwrap();
        assert_eq!(status(root.path(), outside.path(), None, true).0, 2);
    }

    #[test]
    fn checking_says_for_how_long_and_the_repo_name_is_cleaned() {
        let root = tempfile::tempdir().unwrap();
        let mut log = run_in(root.path(), 1, Path::new("/x/bad\u{1b}name"));
        drop(log.start_stage(1, "agy", None));
        let (_, text) = status(root.path(), Path::new(""), Some("relay-1-0-0"), false);
        assert!(text.contains("in bad name\n"), "{text}");
        #[cfg(unix)]
        assert!(
            text.contains("doing    checking the result (for "),
            "{text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_check_waiting_for_another_on_the_host_is_shown() {
        let root = tempfile::tempdir().unwrap();
        let log = RunLog::create(
            root.path(),
            "relay/9-1-0",
            meta("busy host", "/no/such/worktree"),
        )
        .unwrap();
        let note = json!({ "host": "box:/srv/repo", "since": now() });
        std::fs::write(log.dir().join("lockwait.json"), note.to_string()).unwrap();
        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, false),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("doing    waiting for another check on box:/srv/repo (for "),
            "{text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_group_whose_leader_is_gone_is_still_running() {
        use std::os::unix::process::CommandExt;
        let root = tempfile::tempdir().unwrap();
        let mut leader = std::process::Command::new("sh")
            .args(["-c", "sleep 60 >/dev/null 2>&1 &"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = leader.id();
        leader.wait().unwrap();
        let body = json!({"pgid": pgid, "pgid_start": "gone"});
        std::fs::write(root.path().join("live.json"), body.to_string()).unwrap();
        let found = still_running(root.path());
        let _ = std::process::Command::new("kill")
            .args(["-9", "--", &format!("-{pgid}")])
            .status();
        assert_eq!(found, Some((pgid, "agent")));
    }

    #[cfg(unix)]
    #[test]
    fn what_outlived_a_killed_relay_is_named_and_not_resumed_over() {
        use crate::relay_log::process_start;
        use std::os::unix::process::CommandExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("relay-1");
        let mut log = RunLog::create(root.path(), "relay/1", meta("t", "")).unwrap();
        let live = log.start_stage(1, "agy", None);
        live.watch_next_spawn();
        let mut command = std::process::Command::new("sleep");
        command.arg("600");
        // Stopped at once: only what was recorded as it started is looked at.
        pipishrimp_core::external::run_limited(command, std::time::Duration::ZERO, None).unwrap();
        let recorded = read_live(&dir).unwrap();
        assert!(recorded["pgid_start"].is_string(), "{recorded}");

        // One that is still there stands in for the agent of a relay that was killed.
        let mut agent = std::process::Command::new("sleep")
            .arg("600")
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = agent.id();
        let (_, start) = process_start(pgid).unwrap();
        let write = |start: &str| {
            let body = json!({"stage": 1, "agent": "agy", "pgid": pgid, "pgid_start": start});
            std::fs::write(dir.join("live.json"), body.to_string()).unwrap();
        };
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        let dead_relay = gone.id();
        gone.wait().unwrap();
        log.set("pid", json!(dead_relay));

        write(&start);
        let kill = format!("kill -- -{pgid}");
        let (_, text) = status(root.path(), Path::new(""), None, false);
        assert!(text.contains("agent is still running"), "{text}");
        assert!(text.contains(&kill), "{text}");
        let request = crate::relay::ResumeOptions {
            run: "relay-1".into(),
            cwd: root.path().to_path_buf(),
            log_root: Some(root.path().to_path_buf()),
            followup: None,
            chain: None,
            accept: None,
            accept_host: None,
            accept_timeout: None,
            stage_timeout: None,
            repair: None,
            idle_timeout: None,
            link: None,
            wait_for_limit: None,
            review: None,
            review_rounds: None,
            detached: false,
        };
        let mut out = Vec::new();
        let code = crate::relay::run_resume(&mut out, std::ffi::OsStr::new(""), &request);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 2, "{text}");
        assert!(text.contains(&kill), "{text}");

        // The same process id with another start time is someone else.
        write("Thu Jan 1 00:00:00 1970");
        assert_eq!(still_running(&dir), None);
        write(&start);
        agent.kill().unwrap();
        agent.wait().unwrap();
        assert_eq!(still_running(&dir), None);
        drop(live);
    }

    #[cfg(unix)]
    #[test]
    fn waiting_for_usage_and_finished_out_of_usage_are_shown() {
        let root = tempfile::tempdir().unwrap();
        let clock = now();
        let mut waiting = RunLog::create(
            root.path(),
            "relay/8-1-0",
            meta("wait task", "/no/such/worktree"),
        )
        .unwrap();
        waiting.set("started", json!(clock.saturating_sub(30)));
        waiting.stage(
            1,
            "",
            "",
            "",
            json!({
                "agent": "cursor-agent",
                "model": "gpt-5",
                "how": "exit 1",
                "secs": 20,
                "files": 3,
                "accepted": true,
                "out_of_usage": true,
                "usage_limit": "You've hit your 5-hour limit",
            }),
        );
        let target = clock as i64 + 600;
        let expected_until = format_local_time(target, clock as i64).unwrap();
        waiting.set_waiting("claude", target, &expected_until);

        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, false),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(&format!(
                "doing    waiting for claude usage until {expected_until}"
            )),
            "{text}"
        );
        assert!(text.contains("stage 1/2 cursor-agent"), "{text}");
        assert!(!text.contains("checking the result"), "{text}");

        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, true),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["stage"], 1);
        assert_eq!(rows[0]["agent"], "cursor-agent");
        assert_eq!(rows[0]["model"], "gpt-5");
        assert_eq!(rows[0]["accepted"], Value::Null);
        assert_eq!(rows[0]["cautions"], json!([]));
        assert_eq!(rows[0]["starting"], false);
        assert_eq!(rows[0]["checking"], false);
        assert_eq!(rows[0]["checking_secs"], Value::Null);
        assert_eq!(rows[0]["lock_host"], Value::Null);
        assert_eq!(rows[0]["lock_wait_secs"], Value::Null);
        assert_eq!(rows[0]["waiting_agent"], "claude");
        assert_eq!(rows[0]["waiting_until"], expected_until);

        waiting.set(
            "out_of_usage",
            json!({
                "agent": "claude",
                "message": "You've hit your 5-hour limit",
                "resets_at": null,
            }),
        );
        waiting.finish(false);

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
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("relay-8-1-0  out of usage"), "{text}");
        assert!(
            text.contains("doing    out of usage (You've hit your 5-hour limit)"),
            "{text}"
        );

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-8-1-0"),
                false,
                true
            ),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["state"], "out of usage");
    }

    #[test]
    fn shows_repair_round_when_live_json_carries_it() {
        let root = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(
            root.path(),
            "relay/9-9-2",
            meta("repairing", "/no/such/worktree"),
        )
        .unwrap();
        let mut stage = log.start_repair_stage(2, "agy", None, Some((1, 2)));
        stage.line("{}", Some("edit: src/lib.rs"), 3);

        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, false),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("stage 2 agy  repair 1/2"), "{text}");

        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, true),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["repair"], 1);
        assert_eq!(rows[0]["repair_max"], 2);
    }

    #[cfg(unix)]
    #[test]
    fn checking_a_repair_round_keeps_agent_and_repair_label() {
        let root = tempfile::tempdir().unwrap();
        let mut run = RunLog::create(
            root.path(),
            "relay/9-9-2b",
            meta("checking repair", "/no/such/worktree"),
        )
        .unwrap();
        run.stage(
            1,
            "",
            "",
            "",
            json!({"agent": "cursor-agent", "how": "finished", "secs": 5, "files": 1, "accepted": false}),
        );
        {
            let mut s = run.start_repair_stage(2, "cursor-agent", None, Some((1, 2)));
            s.line("{}", Some("edit: src/lib.rs"), 2);
        }
        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, false),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("stage 2 cursor-agent  repair 1/2"), "{text}");
        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, true),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["agent"], "cursor-agent");
        assert_eq!(rows[0]["repair"], 1);
        assert_eq!(rows[0]["repair_max"], 2);
    }

    #[cfg(unix)]
    #[test]
    fn checking_uses_stage_agent_and_model_from_checking_json_not_chain_slot() {
        let root = tempfile::tempdir().unwrap();
        let clock = now();
        let mut run = RunLog::create(
            root.path(),
            "relay/9-9-3",
            json!({
                "task": "skipped entry",
                "chain": ["claude:opus", "cursor-agent", "grok:grok-4.7"],
                "accept": "true",
                "branch": "relay/9-9-3",
                "base": "abc",
                "worktree": "/no/such/worktree",
            }),
        )
        .unwrap();
        // `started` stays now: a run older than the test process reads as a reused pid.
        run.stage(
            1,
            "",
            "",
            "",
            json!({"agent": "claude", "model": "opus", "how": "exit 1", "secs": 10, "files": 0, "accepted": false}),
        );
        // Stage 2 actually ran grok:grok-4.7 (skipping cursor-agent).
        {
            let mut s = run.start_stage(2, "grok", Some("grok-4.7"));
            s.line("{}", Some("shell: cargo test"), 1);
        }
        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, true),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["stage"], 2);
        assert_eq!(rows[0]["agent"], "grok");
        assert_eq!(rows[0]["model"], "grok-4.7");

        // An older checking.json without stage/agent/model still falls back to chain_slot.
        std::fs::write(
            run.dir().join("checking.json"),
            serde_json::to_string(&json!({"last_event": clock, "last_action": "edit: a.rs"}))
                .unwrap(),
        )
        .unwrap();
        let mut out = Vec::new();
        assert_eq!(
            show(&mut out, root.path(), Path::new(""), None, false, true),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["stage"], 2);
        assert_eq!(rows[0]["agent"], "cursor-agent");
        assert!(rows[0]["model"].is_null());
    }

    #[cfg(unix)]
    #[test]
    fn dead_runs_stopped_or_killed_while_waiting_say_was_doing_waiting() {
        let root = tempfile::tempdir().unwrap();
        let clock = now();
        let target = clock as i64 + 2 * 86_400;
        let expected_until = format_local_time(target, clock as i64).unwrap();

        // Killed while waiting: leftover waiting.json.
        let mut killed = RunLog::create(
            root.path(),
            "relay/9-9-4",
            meta("killed waiting", "/no/such/worktree"),
        )
        .unwrap();
        killed.set("started", json!(clock.saturating_sub(120)));
        killed.set("pid", json!(0x7fff_fff0_u32));
        killed.stage(
            1,
            "",
            "",
            "",
            json!({"agent": "cursor-agent", "how": "exit 1", "secs": 10, "files": 0, "accepted": false}),
        );
        killed.set_waiting("claude", target, &expected_until);

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-9-9-4"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(&format!(
                "was doing waiting for claude usage until {expected_until}"
            )),
            "{text}"
        );
        assert!(!text.contains("checking the result"), "{text}");

        // Ctrl-C while waiting: waiting.json removed, interrupted_waiting recorded in run.json.
        let mut stopped = RunLog::create(
            root.path(),
            "relay/9-9-5",
            meta("stopped waiting", "/no/such/worktree"),
        )
        .unwrap();
        stopped.set("started", json!(clock.saturating_sub(120)));
        stopped.set("interrupted", json!(true));
        stopped.set(
            "interrupted_waiting",
            json!({"agent": "claude", "until": target, "until_hhmm": expected_until}),
        );
        stopped.stage(
            1,
            "",
            "",
            "",
            json!({"agent": "cursor-agent", "how": "exit 1", "secs": 10, "files": 0, "accepted": false}),
        );

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-9-9-5"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(&format!(
                "was doing waiting for claude usage until {expected_until}"
            )),
            "{text}"
        );
        assert!(!text.contains("checking the result"), "{text}");
        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-9-9-5"),
                false,
                true
            ),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["waiting_agent"], "claude");
        assert_eq!(rows[0]["waiting_until"], expected_until);
        assert_eq!(rows[0]["agent"], "cursor-agent");
    }

    #[cfg(unix)]
    #[test]
    fn interrupted_review_after_accepted_without_agent_is_not_preflight() {
        let root = tempfile::tempdir().unwrap();
        let clock = now();
        let mut run = RunLog::create(
            root.path(),
            "relay/9-9-6",
            meta("stopped in review", "/no/such/worktree"),
        )
        .unwrap();
        run.set("started", json!(clock.saturating_sub(120)));
        run.set("pid", json!(0x7fff_fff0_u32));
        run.set("accepted_without_agent", json!(true));
        run.set("interrupted", json!(true));
        run.review(
            1,
            "",
            "",
            json!({
                "n": 1,
                "after_stage": 0,
                "agent": "cursor-agent",
                "model": "composer",
                "how": "interrupted (SIGINT)",
                "why": null,
                "secs": 3,
                "verdict": null,
                "findings": 0,
                "sent_back": false,
                "log": "review1.log",
            }),
        );

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-9-9-6"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("review 1 cursor-agent"), "{text}");
        assert!(
            !text.contains("stopped during the acceptance preflight"),
            "{text}"
        );
        assert!(text.contains("was doing reviewing the change"), "{text}");
        assert!(
            !text.contains("was doing checking the acceptance command"),
            "{text}"
        );

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-9-9-6"),
                false,
                true
            ),
            0
        );
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows[0]["review"], 1);
        assert_eq!(rows[0]["agent"], "cursor-agent");
    }

    #[cfg(unix)]
    #[test]
    fn checking_a_stage_after_a_review_drops_the_chain_total() {
        let root = tempfile::tempdir().unwrap();
        let clock = now();
        let mut run = RunLog::create(
            root.path(),
            "relay/9-9-7",
            meta("checking after review", "/no/such/worktree"),
        )
        .unwrap();
        run.set("started", json!(clock.saturating_sub(120)));
        run.stage(
            1,
            "",
            "",
            "",
            json!({"agent": "cursor-agent", "how": "finished", "secs": 10, "files": 1, "accepted": true}),
        );
        run.review(
            1,
            "1. a.rs:1 - bug -> wrong.\nREVIEW: CHANGES",
            "",
            json!({
                "n": 1,
                "after_stage": 1,
                "agent": "claude",
                "how": "finished",
                "secs": 5,
                "verdict": "changes",
                "findings": 1,
                "sent_back": true,
                "log": "review1.log",
            }),
        );
        {
            let mut s = run.start_stage(2, "cursor-agent", None);
            s.after_review(1);
        }
        let checking: Value = serde_json::from_str(
            &std::fs::read_to_string(run.dir().join("checking.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(checking["after_review"], 1);

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-9-9-7"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("stage 2 cursor-agent"), "{text}");
        assert!(!text.contains("stage 2/2 cursor-agent"), "{text}");
    }

    #[test]
    fn finished_not_checked_run_is_labeled_honestly() {
        let root = tempfile::tempdir().unwrap();
        let mut run = crate::relay_log::RunLog::create(
            root.path(),
            "relay/9-9-8",
            json!({
                "task": "unchecked",
                "accept": Value::Null,
                "unchecked": true,
                "chain": ["agy"],
                "worktree": "/no/such/wt",
            }),
        )
        .unwrap();
        run.stage(
            1,
            "done",
            "",
            "",
            json!({
                "agent": "agy",
                "how": "finished",
                "secs": 2,
                "files": 1,
                "accepted": false,
                "not_checked": true,
            }),
        );
        run.set("not_checked", json!(true));
        run.finish(false);

        let mut out = Vec::new();
        assert_eq!(
            show(
                &mut out,
                root.path(),
                Path::new(""),
                Some("relay-9-9-8"),
                false,
                false
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("doing    finished, not checked"), "{text}");
    }
}
