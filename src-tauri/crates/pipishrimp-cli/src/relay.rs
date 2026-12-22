//! `pipishrimp relay`: run a task through a chain of other coding agents, verifying after each one.
//!
//! The first agent works in an isolated git worktree on a new branch. When it stops, THIS process runs
//! the acceptance command (what the agent says about its own work is never taken as the result). If it
//! passes, the relay is done; if not, the next agent gets a handoff packet made of facts (the files the
//! previous one changed according to git, and the real acceptance output) plus the previous agent's last
//! words, labelled as an unverified claim. The result is left on a branch for the user to review; nothing
//! is applied to the user's own checkout.

use crate::relay_log::{self, RunLog};
use pipishrimp_core::agent_stream::StreamState;
use pipishrimp_core::external::{
    clean_command, git, run_limited, run_watched, scan, tail, unattended_argv_with_model, Found,
    Outcome, Settled, Worktree,
};
use serde_json::json;
use std::ffi::OsStr;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

pub struct RelayOptions {
    pub task: String,
    pub chain: Vec<String>,
    pub accept: String,
    pub stage_timeout: Duration,
    /// Stop a streaming agent that has printed no event for this long and is not waiting on a
    /// command it started. `None` turns the limit off.
    pub idle_timeout: Option<Duration>,
    pub repo: PathBuf,
    /// Where the record of this run goes (`None`: no record). See [`crate::relay_log`].
    pub log_root: Option<PathBuf>,
    /// Untracked paths of the user's checkout (`node_modules`, `.venv`) to link into the worktree.
    pub link: Vec<String>,
}

/// The prompt for stage `stage` (2 or later): the task, then facts, then the previous agent's claim.
pub fn handoff_packet(
    task: &str,
    previous: &str,
    stage: usize,
    changed: &str,
    acceptance_output: &str,
    claim: Option<&str>,
) -> String {
    let changed = if changed.trim().is_empty() {
        "(no file was changed)"
    } else {
        changed.trim()
    };
    let claim = match claim {
        Some(text) if !text.trim().is_empty() => format!(
            "What the previous agent said (its own claim, NOT verified; check before relying on it):\n{}\n\n",
            tail(text.trim(), 1200)
        ),
        _ => "The previous agent did not finish normally (it failed or was stopped), so it left no report.\n\n".to_string(),
    };
    format!(
        "{task}\n\n---\nThis is stage {stage} of a relay. The previous agent ({previous}) worked on it first and stopped.\n\
         Files it changed (checked from git, not reported by the agent):\n{changed}\n\n\
         Result of running the acceptance command on that work (run by the relay, still failing):\n{}\n\n\
         {claim}Continue from the current state of the files. Do not redo work that is already right. \
         Finish when the acceptance command exits 0.",
        tail(acceptance_output.trim(), 2500)
    )
}

/// One chain entry: `agent` or `agent:model` (the model goes to the agent's own model flag).
fn resolve_chain<'a>(
    chain: &[String],
    found: &'a [Found],
) -> Result<Vec<(&'a Found, Option<String>)>, String> {
    let mut out = Vec::new();
    for entry in chain {
        let (name, model) = match entry.split_once(':') {
            Some((n, m)) => (
                n.trim(),
                Some(m.trim().to_string()).filter(|m| !m.is_empty()),
            ),
            None => (entry.trim(), None),
        };
        let Some(f) = found.iter().find(|f| f.agent.binary == name) else {
            let known: Vec<&str> = crate::agents::KNOWN.iter().map(|a| a.binary).collect();
            return Err(format!(
                "`{name}` was not found on PATH (agents this knows: {})",
                known.join(", ")
            ));
        };
        if f.agent.unattended.is_none() {
            let ok: Vec<&str> = crate::agents::KNOWN
                .iter()
                .filter(|a| a.unattended.is_some())
                .map(|a| a.binary)
                .collect();
            return Err(format!(
                "`{name}` has no verified unattended mode yet, so relay will not start it; usable: {}",
                ok.join(", ")
            ));
        }
        if model.is_some() && f.agent.model_flag.is_none() {
            return Err(format!(
                "`{name}` has no model flag relay knows, so `{name}:<model>` cannot choose its model"
            ));
        }
        out.push((f, model));
    }
    if out.is_empty() {
        return Err("the chain is empty".to_string());
    }
    Ok(out)
}

/// Files and directories git ignores in the worktree (untracked, so never committed).
fn ignored_entries(dir: &std::path::Path) -> std::collections::BTreeSet<String> {
    git(
        dir,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    )
    .lines()
    .filter(|l| !l.starts_with("fatal:") && !l.starts_with("error:"))
    .map(str::to_string)
    .collect()
}

/// Things on the relay branch the user should look at before merging: a git repository inside the
/// project (committed only as a submodule pointer), a symlink that leaves the repository, a huge file.
fn review_notes(dir: &std::path::Path, from: &str) -> Vec<String> {
    const BIG: u64 = 10 * 1024 * 1024;
    let mut out = Vec::new();
    for line in git(dir, &["diff", "--raw", "--no-renames", from, "HEAD"]).lines() {
        // ":100644 100644 <old sha> <new sha> M<TAB><path>"
        let Some((meta, path)) = line.split_once('\t') else {
            continue;
        };
        let f: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        if f.len() < 5 || f[4].starts_with('D') {
            continue;
        }
        let (mode, sha) = (f[1], f[3]);
        match mode {
            "160000" => out.push(format!(
                "note: {path} is a git repository inside the project; it is on the branch only as a submodule pointer, not its files"
            )),
            "120000" => {
                let target = git(dir, &["cat-file", "-p", sha]);
                let t = target.trim();
                if t.starts_with('/') || t.split('/').any(|c| c == "..") {
                    out.push(format!(
                        "note: {path} is a symlink to {t}, outside the repository"
                    ));
                }
            }
            _ => {
                let size = git(dir, &["cat-file", "-s", sha])
                    .trim()
                    .parse::<u64>()
                    .unwrap_or(0);
                if size > BIG {
                    out.push(format!(
                        "note: {path} is {} MB and is now on the relay branch",
                        size / (1024 * 1024)
                    ));
                }
            }
        }
        if out.len() >= 5 {
            break;
        }
    }
    out
}

/// Link `name` (a relative path inside the user's checkout, e.g. `node_modules`) into the worktree,
/// and keep it out of the relay branch. The agent works on the user's real copy of it.
#[cfg(unix)]
fn link_into(wt: &Worktree, name: &str) -> Result<(), String> {
    let rel = std::path::Path::new(name);
    if name.trim().is_empty()
        || rel.is_absolute()
        || rel
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err("must be a relative path inside the repository (no `..`)".into());
    }
    let src = wt.repo.join(rel);
    if !src.exists() {
        return Err(format!("{} does not exist", src.display()));
    }
    let dst = wt.path.join(rel);
    if dst.symlink_metadata().is_ok() {
        return Err(
            "is already in the repository's last commit, so there is nothing to link".into(),
        );
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::os::unix::fs::symlink(&src, &dst).map_err(|e| e.to_string())?;
    let exclude = git(&wt.path, &["rev-parse", "--git-path", "info/exclude"]);
    let exclude = wt.path.join(exclude.trim());
    if let Some(parent) = exclude.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&exclude)
        .map_err(|e| e.to_string())?;
    writeln!(f, "/{name}").map_err(|e| e.to_string())
}

#[cfg(not(unix))]
fn link_into(_wt: &Worktree, _name: &str) -> Result<(), String> {
    Err("not supported on this platform".into())
}

fn note_log<W: Write>(w: &mut W, log: &Option<RunLog>) {
    if let Some(log) = log {
        let _ = writeln!(
            w,
            "Log:  {}   (pipishrimp relay-log last)",
            log.dir().display()
        );
    }
}

/// The longest task relay passes on (the prompt is one argument of the agent's command line).
const MAX_TASK_BYTES: usize = 100_000;

/// `pipishrimp relay`. Returns 0 when some stage passed the acceptance command, 1 when none did,
/// 2 when it could not start.
pub fn run<W: Write>(w: &mut W, path_var: &OsStr, opts: &RelayOptions) -> i32 {
    if opts.task.trim().is_empty() {
        let _ = writeln!(
            w,
            "relay: the task is empty (give a prompt, or `-` with the task on stdin)"
        );
        return 2;
    }
    // The task travels as one command-line argument: Linux refuses one over about 128 KB.
    if opts.task.len() > MAX_TASK_BYTES {
        let _ = writeln!(
            w,
            "relay: the task is {} KB; agents take it as a command-line argument, which operating systems limit (about 128 KB on Linux). Put the details in a file in the repository and tell the agent to read it.",
            opts.task.len() / 1024
        );
        return 2;
    }
    let found = scan(path_var);
    let chain = match resolve_chain(&opts.chain, &found) {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(w, "relay: {e}");
            return 2;
        }
    };
    let wt = match Worktree::create(&opts.repo) {
        Ok(wt) => wt,
        Err(e) => {
            let _ = writeln!(w, "relay: {e}");
            return 2;
        }
    };
    if !git(&wt.repo, &["status", "--porcelain"]).trim().is_empty() {
        let _ = writeln!(w, "note: uncommitted changes in your checkout are not part of the relay (it starts from the last commit)");
    }
    for name in &opts.link {
        if let Err(e) = link_into(&wt, name) {
            let _ = writeln!(w, "relay: --link {name}: {e}");
            git(
                &wt.repo,
                &["worktree", "remove", "--force", &wt.path.to_string_lossy()],
            );
            git(&wt.repo, &["branch", "-D", &wt.branch]);
            return 2;
        }
    }
    // Started from a subdirectory (a package of a monorepo): the agent and the acceptance command
    // work in the same subdirectory of the worktree, as they would in the user's checkout.
    let prefix = git(&opts.repo, &["rev-parse", "--show-prefix"])
        .trim()
        .to_string();
    let work_dir = if !prefix.is_empty() && wt.path.join(&prefix).is_dir() {
        wt.path.join(&prefix)
    } else {
        wt.path.clone()
    };
    let _ = writeln!(w, "relay on branch {} in {}", wt.branch, wt.path.display());
    if work_dir != wt.path {
        let _ = writeln!(w, "working in {prefix} (where you started it)");
    }
    let mut log = opts.log_root.as_deref().and_then(|root| {
        RunLog::create(
            root,
            &wt.branch,
            json!({
                "task": opts.task,
                "chain": opts.chain,
                "accept": opts.accept,
                "repo": opts.repo.display().to_string(),
                "base": wt.base,
                "branch": wt.branch,
                "worktree": wt.path.display().to_string(),
            }),
        )
    });

    let mut previous: Option<(String, Outcome)> = None;
    let mut accepted = false;
    let mut acceptance_output = String::new();
    let mut preflight_passes = false;
    // Set when the stage we accepted was killed while it was still working.
    let mut accepted_stop: Option<&'static str> = None;
    let never = AtomicBool::new(false);
    // The acceptance command on the untouched checkout: if it already passes it cannot tell whether
    // the task was done, and if it cannot even run (exit 126/127) no agent can satisfy it.
    {
        let mut pre = Command::new("sh");
        pre.current_dir(&work_dir).args(["-c", &opts.accept]);
        match run_limited(pre, Duration::from_secs(600), None) {
            Ok(o) if o.exit == Some(0) && !o.timed_out => {
                let _ = writeln!(
                    w,
                    "note: the acceptance command already passes before any agent ran, so a pass will not show the task was done"
                );
                preflight_passes = true;
                if let Some(l) = log.as_mut() {
                    l.set("preflight", json!("passes"));
                }
            }
            Ok(o) if matches!(o.exit, Some(126) | Some(127)) => {
                let _ = writeln!(
                    w,
                    "note: the acceptance command could not run (exit {}): {}",
                    o.exit.unwrap_or(0),
                    tail(o.output().trim(), 200).trim()
                );
                if let Some(l) = log.as_mut() {
                    l.set("preflight", json!("cannot run"));
                }
            }
            _ => {}
        }
    }
    let mut index = 0usize;
    let mut stage = 0usize;
    let mut retried = false;
    while index < chain.len() {
        let (f, model) = &chain[index];
        stage += 1;
        let prompt = match &previous {
            None => opts.task.clone(),
            Some((name, outcome)) => {
                let claim = (outcome.exit == Some(0) && !outcome.timed_out && !outcome.stalled)
                    .then_some(outcome.stdout.as_str());
                handoff_packet(
                    &opts.task,
                    name,
                    stage,
                    &wt.diff_stat(),
                    &acceptance_output,
                    claim,
                )
            }
        };
        let mut command = clean_command(&f.path);
        command
            .current_dir(&work_dir)
            .args(unattended_argv_with_model(
                f.agent,
                &prompt,
                model.as_deref(),
            ));
        if let Some(extra) = f.agent.stream_args {
            command.args(extra);
        }
        // Events make silence meaningful. Without them a quiet agent and a long command look the
        // same, so the idle limit stays off. stderr is not activity either way.
        let idle = f.agent.stream_args.and(opts.idle_timeout);
        let before = wt.branch_names();
        let ignored_before = ignored_entries(&wt.path);
        let tip_before = git(&wt.path, &["rev-parse", &wt.branch]).trim().to_string();
        let started = Instant::now();
        let mut state = StreamState::default();
        // `live` must not outlive this block: the stage record below borrows `log` again.
        let watched = {
            let mut live = log
                .as_mut()
                .map(|l| l.start_stage(stage, f.agent.binary, model.as_deref()));
            run_watched(
                command,
                opts.stage_timeout,
                idle,
                Some(&never),
                &mut |line| {
                    state.push_line(line);
                    if let Some(live) = live.as_mut() {
                        live.line(line, state.last_action(), state.tool_calls());
                    }
                    state.tool_running()
                },
            )
        };
        let mut outcome = match watched {
            Ok(o) => o,
            Err(e) => {
                let _ = writeln!(w, "note: {} could not be started: {e}", f.agent.binary);
                Outcome {
                    exit: None,
                    stdout: format!("could not start: {e}"),
                    stderr: String::new(),
                    timed_out: false,
                    cancelled: false,
                    stalled: false,
                }
            }
        };
        let last_action = state.last_action().map(str::to_string);
        let tool_calls = state.tool_calls();
        // The hand-off, the stage log and the usage-limit check want words, not the event stream.
        if state.saw_events() {
            outcome.stdout = state.final_text();
        }
        // Whatever the agent did with branches (made its own, committed itself, went detached),
        // make the relay branch hold its work: that is the branch the user is told to merge.
        // An agent that deleted its worktree (or the .git inside it) leaves nothing to take.
        let worktree_gone = !wt.path.join(".git").exists();
        let settled = if worktree_gone {
            Settled::Unrelated
        } else {
            wt.settle(&before, &format!("relay stage {stage}: {}", f.agent.binary))
        };
        let taken = !matches!(
            settled,
            Settled::UserBranch(_) | Settled::Unrelated | Settled::CommitFailed
        );
        let files = if taken {
            git(&wt.path, &["diff", "--name-only", &tip_before, "HEAD"])
                .lines()
                .count()
        } else {
            0
        };
        let mut accept = Command::new("sh");
        accept.current_dir(&work_dir).args(["-c", &opts.accept]);
        let verdict = run_limited(accept, Duration::from_secs(600), None);
        // Passing on files that are not on the relay branch is not a result the user can keep.
        accepted = matches!(&verdict, Ok(o) if o.exit == Some(0)) && taken;
        acceptance_output = verdict.map(|o| o.output()).unwrap_or_default();
        let idle_secs = match idle {
            Some(d) => d.as_secs(),
            None => started.elapsed().as_secs(),
        };
        let mut how = if outcome.stalled {
            format!("stopped: no activity for {idle_secs}s")
        } else if outcome.timed_out {
            "stopped at the time limit".to_string()
        } else {
            match outcome.exit {
                Some(0) => "finished".to_string(),
                Some(c) => format!("exit {c}"),
                None => "did not run".to_string(),
            }
        };
        if let Some(action) = last_action
            .as_deref()
            .filter(|_| outcome.stalled || outcome.timed_out)
        {
            how = format!("{how} (last: {action})");
        }
        let secs = started.elapsed().as_secs();
        // A fast failure that changed nothing may be an agent that ran out of usage; relay never
        // sees why an agent stopped, so look at what it printed.
        let limit = (!accepted && outcome.exit != Some(0) && files == 0)
            .then(|| relay_log::usage_limit_line(&outcome.output()))
            .flatten();
        let _ = writeln!(
            w,
            "stage {stage}  {:<13} {how}, {secs}s, {files} file(s) changed, acceptance: {}{}",
            f.agent.binary,
            if accepted { "PASSED" } else { "FAILED" },
            limit
                .as_deref()
                .map(|l| format!("  (looks like a usage limit: \"{l}\")"))
                .unwrap_or_default()
        );
        let name = f.agent.binary;
        let settle_note = match &settled {
            Settled::Ours => None,
            Settled::Adopted(b) => Some(format!(
                "note: {name} left the relay branch (it worked on {b}); its work was moved onto {}",
                wt.branch
            )),
            Settled::UserBranch(b) => Some(format!(
                "note: {name} switched its worktree to your branch {b}; nothing was committed there and nothing was taken from it"
            )),
            Settled::Unrelated if worktree_gone => Some(format!(
                "note: {name} deleted its worktree (or the .git folder in it); nothing could be taken from it"
            )),
            Settled::Unrelated => Some(format!(
                "note: {name} left its worktree on a commit that does not come from where it started; nothing was taken from it"
            )),
            Settled::CommitFailed => Some(format!(
                "note: a hook or setting refused the commit of what {name} left; its edits are uncommitted in the worktree"
            )),
        };
        if let Some(n) = &settle_note {
            let _ = writeln!(w, "{n}");
        }
        if taken && !worktree_gone {
            for n in review_notes(&wt.path, &tip_before) {
                let _ = writeln!(w, "{n}");
            }
        }
        // Files the agent made that the project's .gitignore hides are not committed: they are in
        // the worktree (so the acceptance command may pass on them) but not on the relay branch.
        let ignored_new: Vec<String> = ignored_entries(&wt.path)
            .difference(&ignored_before)
            .cloned()
            .collect();
        if !ignored_new.is_empty() {
            let shown: Vec<&str> = ignored_new.iter().take(4).map(String::as_str).collect();
            let _ = writeln!(
                w,
                "note: {} ignored by .gitignore ({}{}): not on the relay branch, so `git merge` will not bring {}",
                if ignored_new.len() == 1 { "1 new path is" } else { "new paths are" },
                shown.join(", "),
                if ignored_new.len() > 4 { ", ..." } else { "" },
                if ignored_new.len() == 1 { "it" } else { "them" },
            );
        }
        if let Some(log) = log.as_mut() {
            log.stage(
                stage,
                &outcome.stdout,
                &outcome.stderr,
                &acceptance_output,
                json!({
                    "agent": f.agent.binary,
                    "model": model,
                    "how": how,
                    "exit": outcome.exit,
                    "timed_out": outcome.timed_out,
                    "stalled": outcome.stalled,
                    "tool_calls": tool_calls,
                    "last_action": last_action,
                    "secs": secs,
                    "files": files,
                    "accepted": accepted,
                    "usage_limit": limit,
                    "settled": format!("{settled:?}"),
                    "ignored_new": ignored_new,
                }),
            );
        }
        if accepted {
            accepted_stop = if outcome.stalled {
                Some("stalled")
            } else if outcome.timed_out {
                Some("stopped at the time limit")
            } else {
                None
            };
        }
        // A stall on the last agent is one silent run, not a result. Try that agent once more.
        // A time limit or an ordinary failure is not a stall, and one retry is the cap.
        let retry = index + 1 == chain.len() && outcome.stalled && !accepted && taken && !retried;
        if retry {
            let _ = writeln!(
                w,
                "note: {} went silent; trying it once more",
                f.agent.binary
            );
            retried = true;
            previous = Some((f.agent.binary.to_string(), outcome));
            continue;
        }
        if accepted || !taken {
            // nothing usable to hand to the next agent: it would start from a worktree the relay
            // branch does not describe
            break;
        }
        previous = Some((f.agent.binary.to_string(), outcome));
        index += 1;
    }
    // Printed once, on the verdict. The stage line stays "acceptance: PASSED".
    let mut cautions: Vec<String> = Vec::new();
    if accepted {
        if preflight_passes {
            cautions.push(
                "the acceptance command already passes before any agent ran, so a pass will not show the task was done"
                    .to_string(),
            );
        }
        if let Some(why) = accepted_stop {
            cautions.push(format!(
                "the accepted stage was {why}: the agent was still working, so the task may be unfinished"
            ));
        }
        if wt.changed_files().is_empty() {
            cautions.push(format!(
                "the acceptance command passed but no file differs from {}: the agent changed nothing, so `--accept` may not test this task",
                wt.base
            ));
            if let Some(log) = log.as_mut() {
                log.set("vacuous", json!(true));
            }
        }
    }
    if let Some(log) = log.as_mut() {
        if !cautions.is_empty() {
            log.set("cautions", json!(cautions.clone()));
        }
        log.finish(accepted);
    }
    let (base, branch, work) = (&wt.base, &wt.branch, wt.path.display());
    if accepted {
        if cautions.is_empty() {
            let _ = writeln!(
                w,
                "\nAccepted. Review:  git diff {base}..{branch}\nKeep it:  git merge {branch}   (worktree: {work})"
            );
        } else {
            let _ = writeln!(w, "\nAccepted, but check these first:");
            for caution in &cautions {
                let _ = writeln!(w, "  - {caution}");
            }
            let _ = writeln!(
                w,
                "Review:  git diff {base}..{branch}\nKeep it:  git merge {branch}   (worktree: {work})"
            );
        }
        note_log(w, &log);
        0
    } else {
        let _ = writeln!(
            w,
            "\nNo stage passed `{}`. The work so far is on {branch} ({work}) for you to inspect.",
            opts.accept
        );
        let last = tail(acceptance_output.trim(), 600);
        if !last.trim().is_empty() {
            let _ = writeln!(w, "The acceptance command's last output:");
            for line in last.trim().lines() {
                let _ = writeln!(w, "  | {line}");
            }
        }
        note_log(w, &log);
        1
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn script(dir: &Path, name: &str, body: &str) {
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("state.txt"), "broken\n").unwrap();
        git(d.path(), &["init", "-q"]);
        git(d.path(), &["add", "-A"]);
        git(d.path(), &["commit", "-q", "-m", "base"]);
        d
    }

    fn opts(repo: &Path, chain: &[&str], timeout: Duration) -> RelayOptions {
        RelayOptions {
            task: "make state.txt say fixed".into(),
            chain: chain.iter().map(|s| s.to_string()).collect(),
            accept: "grep -q fixed state.txt".into(),
            stage_timeout: timeout,
            idle_timeout: None,
            repo: repo.to_path_buf(),
            log_root: None,
            link: Vec::new(),
        }
    }

    #[test]
    fn a_failed_stage_is_handed_over_with_facts_and_the_second_agent_finishes() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo \"I fixed it, all done\"");
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "echo \"$2\" > {}/prompt2.txt; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("stage 1") && text.contains("acceptance: FAILED"));
        assert!(text.contains("stage 2") && text.contains("acceptance: PASSED"));
        let prompt = std::fs::read_to_string(rec.path().join("prompt2.txt")).unwrap();
        assert!(
            prompt.contains("(no file was changed)"),
            "facts from git: {prompt}"
        );
        assert!(
            prompt.contains("NOT verified"),
            "the claim is labelled: {prompt}"
        );
        assert!(prompt.contains("I fixed it, all done"));
        // the user's own checkout was not touched
        assert_eq!(
            std::fs::read_to_string(r.path().join("state.txt")).unwrap(),
            "broken\n"
        );
        assert!(
            text.contains("\nAccepted. Review:  git diff") && !text.contains("check these first"),
            "{text}"
        );
    }

    #[test]
    fn a_stage_that_hangs_is_stopped_and_the_next_agent_gets_no_claim() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "sleep 10");
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "echo \"$2\" > {}/p.txt; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(
                r.path(),
                &["agy", "cursor-agent"],
                Duration::from_millis(1500),
            ),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("stopped at the time limit"));
        let prompt = std::fs::read_to_string(rec.path().join("p.txt")).unwrap();
        assert!(prompt.contains("did not finish normally"));
    }

    #[test]
    fn nothing_passing_reports_failure_and_keeps_the_branch() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "true");
        let r = repo();
        let mut out = Vec::new();
        assert_eq!(
            run(
                &mut out,
                bin.path().as_os_str(),
                &opts(r.path(), &["agy"], Duration::from_secs(10))
            ),
            1
        );
        assert!(String::from_utf8(out).unwrap().contains("No stage passed"));
        assert!(git(r.path(), &["branch", "--list", "relay/*"]).contains("relay/"));
    }

    #[test]
    fn agents_without_a_verified_unattended_mode_or_not_installed_are_refused() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "opencode", "true");
        let r = repo();
        for (chain, needle) in [
            (vec!["opencode"], "no verified unattended mode"),
            (vec!["claude"], "not found on PATH"),
            (vec![], "chain is empty"),
        ] {
            let mut out = Vec::new();
            assert_eq!(
                run(
                    &mut out,
                    bin.path().as_os_str(),
                    &opts(r.path(), &chain, Duration::from_secs(5))
                ),
                2
            );
            assert!(String::from_utf8(out).unwrap().contains(needle));
        }
    }

    #[test]
    fn a_run_is_recorded_and_an_agent_that_ran_out_of_usage_is_named_as_such() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "echo 'Error: you have reached your usage limit. Resets at 5pm.' >&2; exit 1",
        );
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("looks like a usage limit") && text.contains("Resets at 5pm"),
            "{text}"
        );
        assert!(
            text.contains("Log:  "),
            "the run says where its record is: {text}"
        );
        let runs = crate::relay_log::runs(logs.path());
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert_eq!(run["finished"], true);
        assert_eq!(run["accepted"], true);
        assert_eq!(run["task"], "make state.txt say fixed");
        assert_eq!(run["stages"][0]["agent"], "agy");
        assert_eq!(run["stages"][0]["accepted"], false);
        assert!(run["stages"][0]["usage_limit"]
            .as_str()
            .unwrap()
            .contains("usage limit"));
        assert!(run["stages"][1]["usage_limit"].is_null());
        let dir = logs.path().join(run["id"].as_str().unwrap());
        let agy_log = std::fs::read_to_string(dir.join("stage1.agent.log")).unwrap();
        assert!(agy_log.contains("--- stderr ---") && agy_log.contains("usage limit"));
        assert!(dir.join("stage2.accept.log").is_file());
    }

    #[test]
    fn a_failing_stage_that_changed_files_is_not_called_a_usage_limit() {
        let bin = tempfile::tempdir().unwrap();
        // prints a limit-like word, but did real work and exited 0
        script(
            bin.path(),
            "agy",
            "echo 'the quota table is now sorted'; echo wip > state.txt",
        );
        let r = repo();
        let mut out = Vec::new();
        run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["agy"], Duration::from_secs(10)),
        );
        assert!(!String::from_utf8(out).unwrap().contains("usage limit"));
    }

    #[test]
    fn an_empty_task_is_refused_before_any_agent_starts() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo ran > ../ran.txt");
        let r = repo();
        for task in ["", "   \n"] {
            let mut o = opts(r.path(), &["agy"], Duration::from_secs(10));
            o.task = task.to_string();
            let mut out = Vec::new();
            assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 2);
            assert!(String::from_utf8(out).unwrap().contains("task is empty"));
        }
        assert!(git(r.path(), &["branch", "--list", "relay/*"])
            .trim()
            .is_empty());
    }

    #[test]
    fn output_that_is_not_utf8_is_kept_and_a_usage_limit_in_it_is_still_seen() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "printf '\\377\\376 usage limit reached\\n' >&2; exit 1",
        );
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(10));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("looks like a usage limit"), "{text}");
        let run = &crate::relay_log::runs(logs.path())[0];
        let dir = logs.path().join(run["id"].as_str().unwrap());
        let log = std::fs::read_to_string(dir.join("stage1.agent.log")).unwrap();
        assert!(log.contains("usage limit reached"), "{log}");
    }

    #[test]
    fn an_agent_that_works_on_a_branch_of_its_own_still_leaves_its_work_on_the_relay_branch() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "git checkout -q -b rogue; echo fixed > state.txt; git add -A; git commit -qm by-agent",
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["agy"], Duration::from_secs(20)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("left the relay branch"), "{text}");
        assert!(text.contains("1 file(s) changed"), "{text}");
        let branch = git(r.path(), &["branch", "--list", "relay/*"])
            .trim()
            .trim_start_matches(['*', '+', ' '])
            .to_string();
        let shown = git(r.path(), &["show", &format!("{branch}:state.txt")]);
        assert_eq!(
            shown.trim(),
            "fixed",
            "the branch the user is told to merge"
        );
    }

    #[test]
    fn an_agent_that_switches_to_a_branch_of_the_users_stops_the_relay_and_nothing_is_called_accepted(
    ) {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "git checkout -q other; echo fixed > state.txt",
        );
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        git(r.path(), &["branch", "other"]);
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("switched its worktree to your branch other"));
        assert!(text.contains("acceptance: FAILED"));
        assert!(
            !text.contains("stage 2"),
            "no hand-over from an unusable state: {text}"
        );
        assert!(!text.contains("Accepted"));
    }

    #[test]
    fn files_the_gitignore_hides_are_called_out_because_they_will_not_be_merged() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "echo fixed > state.txt; mkdir -p out; echo doc > out/notes.md",
        );
        let r = repo();
        std::fs::write(r.path().join(".gitignore"), "out/\n").unwrap();
        git(r.path(), &["add", "-A"]);
        git(r.path(), &["commit", "-q", "-m", "ignore out"]);
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept = "grep -q fixed state.txt && test -f out/notes.md".into();
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("ignored by .gitignore") && text.contains("out/"),
            "{text}"
        );
        assert!(
            text.contains("1 file(s) changed"),
            "only state.txt is committed: {text}"
        );
    }

    #[test]
    fn started_from_a_subdirectory_the_agent_and_the_acceptance_command_work_there() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "pwd > where.txt; echo fixed > state.txt");
        let r = repo();
        std::fs::create_dir_all(r.path().join("pkg/app")).unwrap();
        std::fs::write(r.path().join("pkg/app/state.txt"), "broken\n").unwrap();
        git(r.path(), &["add", "-A"]);
        git(r.path(), &["commit", "-q", "-m", "package"]);
        let mut o = opts(&r.path().join("pkg/app"), &["agy"], Duration::from_secs(20));
        o.accept = "grep -q fixed state.txt".into();
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("working in pkg/app/"), "{text}");
        let branch = git(r.path(), &["branch", "--list", "relay/*"])
            .trim()
            .trim_start_matches(['*', '+', ' '])
            .to_string();
        assert_eq!(
            git(r.path(), &["show", &format!("{branch}:pkg/app/state.txt")]).trim(),
            "fixed"
        );
        // the root file was not the one that changed
        assert_eq!(
            git(r.path(), &["show", &format!("{branch}:state.txt")]).trim(),
            "broken"
        );
    }

    #[test]
    fn a_chain_entry_can_name_the_model_for_that_agent() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            &format!(
                "echo \"$@\" > {}/args.txt; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(
                r.path(),
                &["agy:gemini-helium-high"],
                Duration::from_secs(20),
            ),
        );
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
        let args = std::fs::read_to_string(rec.path().join("args.txt")).unwrap();
        assert!(args.contains("--model gemini-helium-high"), "{args}");
        // without a model the flag is not sent
        let rec2 = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            &format!(
                "echo \"$@\" > {}/args.txt; echo fixed > state.txt",
                rec2.path().display()
            ),
        );
        let r2 = repo();
        let mut out = Vec::new();
        run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r2.path(), &["agy"], Duration::from_secs(20)),
        );
        let args = std::fs::read_to_string(rec2.path().join("args.txt")).unwrap();
        assert!(!args.contains("--model"), "{args}");
    }

    #[test]
    fn a_failed_run_shows_the_end_of_the_acceptance_output() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo changed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(10));
        o.accept = "echo 'MISSING: the-thing' >&2; exit 1".into();
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("last output") && text.contains("| MISSING: the-thing"),
            "{text}"
        );
    }

    #[test]
    fn an_acceptance_that_already_passes_or_cannot_run_is_called_out_up_front() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo changed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(10));
        o.accept = "true".into();
        let mut out = Vec::new();
        run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("already passes before any agent ran"),
            "{text}"
        );

        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(10));
        o.accept = "no-such-command-xyz".into();
        let mut out = Vec::new();
        run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("could not run (exit 127)"), "{text}");

        // an ordinary failing check says nothing extra
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(10));
        o.accept = "grep -q fixed state.txt".into();
        let mut out = Vec::new();
        run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert!(
            !text.contains("before any agent ran") && !text.contains("could not run"),
            "{text}"
        );
    }

    #[test]
    fn link_makes_untracked_dependencies_visible_without_committing_them() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "cat deps/x > state.txt");
        let r = repo();
        std::fs::create_dir_all(r.path().join("deps")).unwrap();
        std::fs::write(r.path().join("deps/x"), "fixed").unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.link = vec!["deps".into()];
        let mut out = Vec::new();
        assert_eq!(
            run(&mut out, bin.path().as_os_str(), &o),
            0,
            "{}",
            String::from_utf8_lossy(&out)
        );
        let branch = git(r.path(), &["branch", "--list", "relay/*"])
            .trim()
            .trim_start_matches(['*', '+', ' '])
            .to_string();
        let files = git(r.path(), &["ls-tree", "-r", "--name-only", &branch]);
        assert!(
            !files.contains("deps"),
            "the link must not be committed: {files}"
        );
        // refused: outside the repository, or missing
        for bad in ["../x", "/etc", "nope"] {
            let r = repo();
            let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
            o.link = vec![bad.into()];
            let mut out = Vec::new();
            assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 2, "{bad}");
            assert!(String::from_utf8(out).unwrap().contains("--link"), "{bad}");
            assert!(
                git(r.path(), &["branch", "--list", "relay/*"])
                    .trim()
                    .is_empty(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_task_too_long_for_a_command_line_is_refused_with_a_reason() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(10));
        o.task = "x".repeat(MAX_TASK_BYTES + 1);
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 2);
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("command-line argument"));
        assert!(git(r.path(), &["branch", "--list", "relay/*"])
            .trim()
            .is_empty());
    }

    #[test]
    fn things_to_look_at_before_merging_are_called_out() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "echo fixed > state.txt; head -c 11000000 /dev/zero > big.bin; ln -s /etc/passwd leak; mkdir sub; (cd sub; git init -q; echo a > f; git add f; git -c user.email=a@a -c user.name=a commit -qm x)",
        );
        let r = repo();
        let mut out = Vec::new();
        let o = opts(r.path(), &["agy"], Duration::from_secs(30));
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("big.bin is 10 MB"), "{text}");
        assert!(text.contains("leak is a symlink to /etc/passwd"), "{text}");
        assert!(
            text.contains("sub is a git repository inside the project"),
            "{text}"
        );
    }

    #[test]
    fn an_agent_that_deletes_its_git_folder_is_named_not_blamed_on_the_commit() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt; rm -rf .git");
        let r = repo();
        let mut out = Vec::new();
        let o = opts(r.path(), &["agy"], Duration::from_secs(30));
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("deleted its worktree"), "{text}");
        assert!(!text.contains("fatal:"), "{text}");
    }

    #[test]
    fn passing_acceptance_with_no_change_is_called_out() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "true");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(10));
        o.accept = "true".into();
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("the agent changed nothing"), "{text}");
        assert_eq!(crate::relay_log::runs(logs.path())[0]["vacuous"], true);
    }

    #[test]
    fn the_packet_leads_with_the_task_and_keeps_only_the_end_of_long_output() {
        let long = format!("{}END", "x".repeat(5000));
        let p = handoff_packet("T", "agy", 2, " a.py | 2 +-", &long, Some("claim"));
        assert!(p.starts_with("T\n"));
        assert!(p.contains("a.py | 2 +-") && p.contains("END") && p.len() < 4500);
    }

    /// One JSON line the real agents print. `/bin/echo` flushes before it exits, so a later `sleep`
    /// is not hidden behind a full stdio buffer.
    fn echo_json(line: &str) -> String {
        format!("/bin/echo '{line}'")
    }

    #[test]
    fn json_events_become_readable_text_in_the_log_and_the_hand_off() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let readable = "relay-readable-verdict-9f3a";
        let raw = "not-the-answer-9f3a";
        let lines = [
            format!(
                r#"{{"type":"system","subtype":"init","model":"test-model","session_id":"{raw}"}}"#
            ),
            format!(
                r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"{readable}"}}]}}}}"#
            ),
            format!(
                r#"{{"type":"tool_call","subtype":"started","call_id":"c1","tool_call":{{"shellToolCall":{{"args":{{"command":"cargo test"}}}}}}}}"#
            ),
            format!(
                r#"{{"type":"tool_call","subtype":"completed","call_id":"c1","tool_call":{{"shellToolCall":{{"args":{{"command":"cargo test"}}}}}}}}"#
            ),
            format!(
                r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"tool_use","id":"t1","name":"Bash","input":{{"command":"cargo test"}}}}]}}}}"#
            ),
            format!(
                r#"{{"type":"result","subtype":"success","is_error":false,"result":"{readable}","session_id":"{raw}"}}"#
            ),
            format!(
                r#"{{"event":"init","conversation_id":"{raw}","init":{{"model":"test-model"}}}}"#
            ),
            format!(
                r#"{{"event":"step_update","step_update":{{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"{readable}"}}}}"#
            ),
            format!(
                r#"{{"event":"step_update","step_update":{{"step_index":2,"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{{"name":"run_command","parameters":{{"CommandLine":"cargo test"}}}}}}}}"#
            ),
            format!(
                r#"{{"event":"result","result":{{"status":"SUCCESS","response":"{readable}","conversation_id":"{raw}"}}}}"#
            ),
        ];
        let body = lines
            .iter()
            .map(|l| echo_json(l))
            .collect::<Vec<_>>()
            .join("\n");
        script(bin.path(), "agy", &body);
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "echo \"$2\" > {}/prompt2.txt; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        let prompt = std::fs::read_to_string(rec.path().join("prompt2.txt")).unwrap();
        assert!(
            prompt.contains(readable) && !prompt.contains(raw),
            "hand-off should carry the words, not the event stream: {prompt}"
        );
        let run = &crate::relay_log::runs(logs.path())[0];
        let dir = logs.path().join(run["id"].as_str().unwrap());
        let agent_log = std::fs::read_to_string(dir.join("stage1.agent.log")).unwrap();
        assert!(
            agent_log.contains(readable) && !agent_log.contains(raw),
            "stage log: {agent_log}"
        );
        assert!(run["stages"][0]["tool_calls"].is_number());
        assert!(run["stages"][0]["stalled"].is_boolean());
        assert!(run["stages"][0].get("last_action").is_some());
    }

    #[test]
    fn a_silent_agent_is_stopped_by_the_idle_limit_and_handed_on() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "sleep 30");
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "echo \"$2\" > {}/p.txt; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(
            r.path(),
            &["agy", "cursor-agent"],
            Duration::from_secs(8),
        );
        o.idle_timeout = Some(Duration::from_secs(1));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("stopped: no activity for 1s"), "{text}");
        assert!(!text.contains("trying it once more"), "{text}");
        assert!(text.contains("stage 2") && text.contains("acceptance: PASSED"), "{text}");
        let prompt = std::fs::read_to_string(rec.path().join("p.txt")).unwrap();
        assert!(prompt.contains("did not finish normally"), "{prompt}");
        let run = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run["stages"][0]["stalled"], true);
        assert_eq!(run["stages"][0]["tool_calls"], 0);
        assert!(run["stages"][0]["last_action"].is_null());
    }

    #[test]
    fn a_silent_last_agent_is_retried_once_and_only_once() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let saw = rec.path().join("saw");
        script(
            bin.path(),
            "agy",
            &format!(
                "if [ -f {saw} ]; then echo \"$2\" > {rec}/second.txt; else touch {saw}; fi; echo go >> {rec}/starts.txt; sleep 30",
                saw = saw.display(),
                rec = rec.path().display(),
            ),
        );
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(8));
        o.idle_timeout = Some(Duration::from_secs(1));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        let starts = std::fs::read_to_string(rec.path().join("starts.txt")).unwrap();
        assert_eq!(starts.lines().count(), 2, "{text}\n{starts}");
        assert_eq!(text.matches("trying it once more").count(), 1, "{text}");
        assert!(text.contains("note: agy went silent; trying it once more"), "{text}");
        assert!(text.contains("stage 1") && text.contains("stage 2"), "{text}");
        assert!(!text.contains("stage 3"), "{text}");
        let second = std::fs::read_to_string(rec.path().join("second.txt")).unwrap();
        assert!(
            second.contains("did not finish normally") && second.contains("stage 2"),
            "{second}"
        );
    }

    #[test]
    fn an_agent_waiting_on_its_own_tool_is_not_stopped_by_the_idle_limit() {
        let bin = tempfile::tempdir().unwrap();
        let starts = [
            r#"{"type":"tool_call","subtype":"started","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"cargo test"}}}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo test"}}]}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"cargo test"}}}}"#,
        ];
        let body = starts
            .iter()
            .map(|l| echo_json(l))
            .collect::<Vec<_>>()
            .join("\n");
        script(
            bin.path(),
            "agy",
            &format!("{body}\nsleep 2\necho fixed > state.txt"),
        );
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(8));
        o.idle_timeout = Some(Duration::from_secs(1));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("finished") && text.contains("acceptance: PASSED"), "{text}");
        assert!(!text.contains("no activity"), "{text}");
        assert!(!text.contains("time limit"), "{text}");
    }

    #[test]
    fn a_timed_out_stage_that_already_passed_prints_and_stores_the_caution() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt; sleep 30");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_millis(1500));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("acceptance: PASSED"), "{text}");
        assert!(text.contains("stopped at the time limit"), "{text}");
        assert!(!text.contains("trying it once more"), "{text}");
        assert!(text.contains("Accepted, but check these first:"), "{text}");
        assert!(
            text.contains("the agent was still working, so the task may be unfinished"),
            "{text}"
        );
        assert!(!text.contains("Accepted. Review:"), "{text}");
        let run = &crate::relay_log::runs(logs.path())[0];
        let cautions = run["cautions"].as_array().unwrap();
        assert!(
            cautions.iter().any(|c| c.as_str().unwrap().contains("may be unfinished")),
            "{cautions:?}"
        );
        assert_eq!(run["stages"][0]["timed_out"], true);
        assert_eq!(run["stages"][0]["stalled"], false);
    }

    #[test]
    fn an_acceptance_that_already_passes_is_a_caution_on_the_verdict() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(10));
        o.accept = "true".into();
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Accepted, but check these first:"), "{text}");
        assert!(
            text.contains(
                "  - the acceptance command already passes before any agent ran, so a pass will not show the task was done"
            ),
            "{text}"
        );
        assert!(text.contains("acceptance: PASSED"), "{text}");
        assert!(!text.contains("the agent changed nothing"), "{text}");
        let run = &crate::relay_log::runs(logs.path())[0];
        assert!(run["cautions"][0]
            .as_str()
            .unwrap()
            .contains("already passes before any agent ran"));
    }

    #[test]
    fn a_time_limit_or_an_ordinary_failure_is_not_retried() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "sleep 30");
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["agy"], Duration::from_millis(1200)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("stopped at the time limit"), "{text}");
        assert!(!text.contains("trying it once more"), "{text}");
        assert!(!text.contains("stage 2"), "{text}");

        script(bin.path(), "agy", "exit 1");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(5));
        o.idle_timeout = Some(Duration::from_secs(1));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("exit 1"), "{text}");
        assert!(!text.contains("trying it once more"), "{text}");
        assert!(!text.contains("stage 2"), "{text}");
    }
}
