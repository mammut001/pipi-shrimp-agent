//! `pipishrimp relay --review <AGENT[:MODEL]>`: after the check passes, another agent reads the
//! change. The check decides, a review never does: it can cause one more round and leave a caution,
//! never turn an accepted run into a failed one.

use super::{
    failure_reason, last_lines, note_restored_stash, note_stdout_line, printable, stage_text,
    start_to_line_end, stash_entries, stashed_since, RelayOptions, StopFlag, TailText,
    CLOSING_FAILING, CLOSING_PASSED, STASH_NOTE,
};
use crate::relay_log::{self, RunLog};
use pipishrimp_core::external::{
    clean_command, git, git_checked, run_watched_until_result, unattended_argv_with_model, Found,
    Outcome, Worktree,
};
use serde_json::{json, Value};
use std::cell::Cell;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

/// Of the findings passed on, and of the author's answer, at most this many characters.
const FINDINGS_CHARS: usize = 8000;
const ANSWER_CHARS: usize = 4000;

/// An earlier review of this run: what it found, and the commit it read.
struct Earlier {
    findings: String,
    commit: String,
}

fn cut(text: &str, max: usize) -> &str {
    start_to_line_end(text.trim(), max)
}

/// `earlier` is the earlier review and the author's answer to it.
fn review_prompt(base: &str, task: &str, earlier: Option<(&Earlier, &str)>) -> String {
    let block = earlier.map_or_else(String::new, |(earlier, answer)| {
        let answer = match cut(answer, ANSWER_CHARS) {
            "" => "(no report)",
            text => text,
        };
        format!(
            "An earlier review found the points below, and the author has worked on them since (`git diff {commit} HEAD`). Check that each is really repaired and that the repair broke nothing. Do not repeat a point the author refuted, unless you can show that the author is wrong.\n\
             \n\
             {findings}\n\
             \n\
             The author's answer:\n\
             {answer}\n",
            commit = earlier.commit,
            findings = cut(&earlier.findings, FINDINGS_CHARS),
        )
    });
    format!(
        "You are reviewing a finished change in this repository. Another agent wrote it, and its acceptance command already passes: look for what that command cannot see.\n\
         \n\
         The change: `git diff {base} HEAD`. The task it was written for is at the end of this message.\n\
         \n\
         How to review:\n\
         - Read the whole diff, then the code around it and the callers of what changed.\n\
         - Look for: a point of the task that is missing or was done differently; an input or state for which the new code gives a wrong result, loses data, crashes or hangs; behaviour that worked before and is broken now; a new test that would still pass if the change were wrong.\n\
         - Follow each suspicion through the code until you can name the input or state and the wrong outcome. Small experiments in a temporary directory are fine. Leave out style, naming, wording, and anything you could not confirm.\n\
         - Do not change, commit or push anything here: edits you make are thrown away.\n\
         {block}\
         Answer with a numbered list, the worst first, one entry per defect:\n\
         <n>. <file>:<line> - <input or state> -> <wrong outcome>. <how you confirmed it, in one sentence>\n\
         Then end with exactly one line: `REVIEW: PASS` when you found no defect, else `REVIEW: CHANGES`.\n\
         \n\
         --- The task the change was written for (its rules were for the writer; those about what not to run hold for you too) ---\n\
         \n\
         {task}"
    )
}

/// The section of a prompt of the round after a review.
pub(crate) fn findings_section(reviewer: &str, findings: &str) -> String {
    format!(
        "Another agent ({reviewer}) then reviewed all changes. Its findings:\n{}\n\n",
        cut(findings, FINDINGS_CHARS)
    )
}

const REVIEW_CLOSING: &str = "Check each point against the code first: a reviewer can be wrong. Repair what is real, each with a test that fails without the repair where that is possible, and change nothing else. The acceptance command must still pass. End with one line per point: what you did, or why it is no defect.";

/// Put `section` before the closing sentence of a hand-off packet. After a passing check the
/// sentence is replaced too.
pub(crate) fn add_findings(packet: String, section: &str) -> String {
    if let Some(head) = packet.strip_suffix(CLOSING_PASSED) {
        return format!("{head}{section}{REVIEW_CLOSING}");
    }
    match packet.strip_suffix(CLOSING_FAILING) {
        Some(head) => format!("{head}{section}{CLOSING_FAILING}"),
        None => format!("{packet}\n\n{section}"),
    }
}

/// The verdict a line gives: `Some(true)` for CHANGES.
fn verdict_on(line: &str) -> Option<bool> {
    let line = line.replace(['*', '`', '#', '>'], "");
    let pass = line.rfind("REVIEW: PASS");
    let changes = line.rfind("REVIEW: CHANGES");
    (pass.is_some() || changes.is_some()).then_some(changes > pass)
}

/// The verdict of a review: the last line that gives one.
fn verdict(answer: &str) -> Option<bool> {
    answer.lines().rev().find_map(verdict_on)
}

/// The findings alone: the answer without its verdict line.
fn without_verdict(answer: &str) -> String {
    let lines: Vec<&str> = answer.lines().collect();
    let verdict_line = lines.iter().rposition(|l| verdict_on(l).is_some());
    lines
        .into_iter()
        .enumerate()
        .filter(|(i, _)| Some(*i) != verdict_line)
        .map(|(_, l)| l)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// The lines that start a finding: `<number>. `.
fn numbered(answer: &str) -> Vec<&str> {
    answer
        .lines()
        .filter(|line| {
            let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
            rest.len() < line.len() && rest.starts_with(". ")
        })
        .collect()
}

/// What is shown of the findings on a terminal.
pub(crate) fn first_lines(answer: &str) -> Vec<String> {
    numbered(&printable(answer))
        .into_iter()
        .take(8)
        .map(|line| format!("  {}", line.chars().take(160).collect::<String>()))
        .collect()
}

/// The answer in a review's log, without the findings' verdict and the stderr part.
pub(crate) fn logged_findings(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let answer = text
        .split_once("\n--- stderr ---\n")
        .map_or(text.as_str(), |(out, _)| out);
    Some(without_verdict(answer))
}

/// The line of one review, from its record.
pub(crate) fn line(review: &Value) -> String {
    let text = |key: &str| {
        review[key]
            .as_str()
            .map(|s| relay_log::one_line(&printable(s), 300))
    };
    let secs = review["secs"].as_u64().unwrap_or(0);
    let time = match secs / 60 {
        0 => format!("{secs}s"),
        minutes => format!("{minutes}m {}s", secs % 60),
    };
    let how = text("how").unwrap_or_default();
    let said = match review["verdict"].as_str() {
        Some("pass") => "no defect found".to_string(),
        Some(_) => {
            let found = review["findings"].as_u64().unwrap_or(0);
            let to = text("sent_to")
                .map(|to| format!(", sent back to {to}"))
                .unwrap_or_default();
            format!("{found} finding(s){to}")
        }
        None => match text("why") {
            Some(why) => format!("could not work ({why})"),
            None if how.starts_with("interrupted") => how,
            None => "no verdict".to_string(),
        },
    };
    format!(
        "review {} {:<13} {time}: {said}",
        review["n"],
        text("agent").unwrap_or_else(|| "?".to_string()),
    )
}

/// Whether `last` review's findings were sent back and no later stage has been accepted yet.
pub(crate) fn review_is_pending(run: &Value, last: &Value) -> bool {
    if last["sent_back"].as_bool() != Some(true) {
        return false;
    }
    let after_stage = last["after_stage"].as_u64();
    let review_n = last["n"].as_u64();
    !run["stages"].as_array().is_some_and(|stages| {
        stages.iter().any(|s| {
            s["accepted"].as_bool() == Some(true)
                && ((review_n.is_some() && s["after_review"].as_u64() == review_n)
                    || (after_stage.is_some() && s["n"].as_u64() > after_stage))
        })
    })
}

/// The findings a stopped run had sent back and had not seen accepted: the reviewer and the text.
/// `runs` are the run being resumed, then the one its stages come from.
pub(crate) fn pending_findings(root: &Path, runs: [&Value; 2]) -> Option<(String, String)> {
    for run in runs {
        if let Some(last) = run["reviews"].as_array().and_then(|r| r.last()) {
            if !review_is_pending(run, last) {
                return None;
            }
            let log = root.join(run["id"].as_str()?).join(last["log"].as_str()?);
            return Some((last["agent"].as_str()?.to_string(), logged_findings(&log)?));
        }
        if run["stages"]
            .as_array()
            .is_some_and(|stages| stages.iter().any(|s| s["accepted"].as_bool() == Some(true)))
        {
            return None;
        }
        let carried = &run["from_review"];
        if let (Some(agent), Some(findings)) =
            (carried["agent"].as_str(), carried["findings"].as_str())
        {
            return Some((agent.to_string(), findings.to_string()));
        }
    }
    None
}

fn branch_ref(wt: &Worktree) -> String {
    format!("refs/heads/{}", wt.branch)
}

fn rev(dir: &Path, name: &str) -> Option<String> {
    git_checked(dir, &["rev-parse", "--verify", "-q", name]).map(|s| s.trim().to_string())
}

fn on_our_branch(wt: &Worktree) -> bool {
    git_checked(&wt.path, &["symbolic-ref", "-q", "HEAD"])
        .is_some_and(|head| head.trim() == branch_ref(wt))
}

/// What a worktree held before a review.
struct Before {
    commit: String,
    status: Vec<String>,
    untracked: Vec<String>,
}

impl Before {
    fn take(wt: &Worktree) -> Self {
        Self {
            commit: rev(&wt.path, &branch_ref(wt)).unwrap_or_default(),
            status: wt.status_lines(),
            untracked: wt.untracked_paths(),
        }
    }

    /// Put the worktree and the relay branch back as they were; ignored files stay. Returns
    /// whether anything had to be undone.
    fn undo(&self, wt: &Worktree) -> bool {
        let branch = branch_ref(wt);
        // Without its `.git`, git would look for a repository further up.
        if !wt.path.join(".git").exists() {
            git(&wt.repo, &["update-ref", &branch, &self.commit]);
            return true;
        }
        // A reviewer killed during a commit leaves the lock behind.
        if let Some(lock) = git_checked(&wt.path, &["rev-parse", "--git-path", "index.lock"]) {
            let _ = std::fs::remove_file(wt.path.join(lock.trim()));
        }
        if on_our_branch(wt)
            && rev(&wt.path, &branch).as_deref() == Some(self.commit.as_str())
            && wt.status_lines() == self.status
        {
            return false;
        }
        git(&wt.path, &["rebase", "--quit"]);
        // Moves HEAD only: the files and the branch it was on stay as they are.
        git(&wt.path, &["symbolic-ref", "HEAD", &branch]);
        git(&wt.path, &["update-ref", &branch, &self.commit]);
        wt.restore_after_check(&self.untracked);
        true
    }
}

/// Make the relay branch hold the files of `commit` again, with one more commit. Edits that could
/// not be committed stay in the worktree.
pub(crate) fn go_back(wt: &Worktree, commit: &str, stage: usize) -> Result<(), String> {
    let here = wt.path.join(".git").exists();
    let dir = if here { &wt.path } else { &wt.repo };
    let branch = branch_ref(wt);
    let failed = || format!("git could not put {} back", wt.branch);
    const NO_HOOKS: [&str; 2] = ["-c", "core.hooksPath=/dev/null"];
    let Some(tip) = rev(dir, &branch) else {
        let args = [&NO_HOOKS[..], &["update-ref", &branch, commit]].concat();
        return git_checked(dir, &args).map(drop).ok_or_else(failed);
    };
    let tree = rev(dir, &format!("{commit}^{{tree}}")).ok_or_else(failed)?;
    if rev(dir, &format!("{tip}^{{tree}}")).as_ref() == Some(&tree) {
        return Ok(());
    }
    let message = format!(
        "relay: back to the accepted work (stage {stage}); the changes after its review did not pass"
    );
    let new = git_checked(
        dir,
        &[
            "-c",
            "user.name=pipishrimp-relay",
            "-c",
            "user.email=relay@localhost",
            "-c",
            "commit.gpgsign=false",
            "commit-tree",
            &tree,
            "-p",
            &tip,
            "-m",
            &message,
        ],
    )
    .ok_or_else(failed)?;
    let new = new.trim();
    let on = here && on_our_branch(wt);
    let keep = [&NO_HOOKS[..], &["reset", "-q", "--keep", new]].concat();
    if on && git_checked(dir, &keep).is_some() {
        return Ok(());
    }
    let update = [&NO_HOOKS[..], &["update-ref", &branch, new, &tip]].concat();
    git_checked(dir, &update).ok_or_else(failed)?;
    if on {
        // An uncommitted edit is in the way: the index follows the branch, the files stay.
        git(dir, &["reset", "-q"]);
    }
    Ok(())
}

/// How one reviewing agent ended.
struct Answer {
    /// Its final answer.
    text: String,
    stderr: String,
    how: String,
    secs: u64,
    stopped: bool,
    /// Why it could not work: for the review line, and for the caution.
    failed: Option<(String, String)>,
}

/// Where a review happens.
pub(crate) struct Scene<'a> {
    pub wt: &'a Worktree,
    pub work_dir: &'a Path,
    pub opts: &'a RelayOptions,
    pub stop: &'a StopFlag,
}

pub(crate) enum Step {
    /// No round follows.
    Done,
    /// Give the findings, as this section of a prompt, to the writer. The number of the review.
    SendBack(String, usize),
    Stopped(i32),
}

/// The reviews of one run.
pub(crate) struct Reviews<'a> {
    agent: &'a Found,
    model: Option<String>,
    n: usize,
    /// The stage whose work the last review read.
    after_stage: usize,
    rounds_used: usize,
    earlier: Option<Earlier>,
    /// How many points the findings sent back last had, and where they are.
    sent: (usize, String),
    /// The one caution the reviews leave on the result.
    pub caution: Option<String>,
}

impl<'a> Reviews<'a> {
    pub(crate) fn new(agent: &'a Found, model: Option<String>) -> Self {
        Self {
            agent,
            model,
            n: 0,
            after_stage: 0,
            rounds_used: 0,
            earlier: None,
            sent: (0, String::new()),
            caution: None,
        }
    }

    pub(crate) fn after_stage(&self) -> usize {
        self.after_stage
    }

    /// The round after the last review did not end in an accepted stage.
    pub(crate) fn round_failed(&mut self) {
        let (found, path) = &self.sent;
        self.caution = Some(format!(
            "the review by {} found {found} point(s); the attempt to fix them did not pass, so this is the work from before it{path}",
            self.agent.agent.binary
        ));
    }

    /// Review the accepted work of stage `stage`. `writer` gets the findings, `report` is what the
    /// last stage said.
    pub(crate) fn step<W: Write>(
        &mut self,
        w: &mut W,
        scene: &Scene<'_>,
        log: &mut Option<RunLog>,
        stage: usize,
        writer: &str,
        report: &str,
    ) -> Step {
        let Scene { wt, opts, stop, .. } = *scene;
        if let Some(code) = stop.exit_code() {
            return Step::Stopped(code);
        }
        self.n += 1;
        self.after_stage = stage;
        self.caution = None;
        let n = self.n;
        let name = self.agent.agent.binary;
        let prompt = review_prompt(
            &wt.base,
            &opts.task,
            self.earlier.as_ref().map(|e| (e, report)),
        );
        let before = Before::take(wt);
        let stash_before = stash_entries(&wt.repo);
        let answer = self.ask(scene, &format!("{prompt}\n\n{STASH_NOTE}"), log, stage);
        let undone = before.undo(wt);
        note_restored_stash(w, &wt.repo, &stash_before, name, false);
        for sha in stashed_since(&wt.repo, &stash_before, &wt.branch) {
            let _ = writeln!(
                w,
                "note: {name} left work in git stash: git stash show -p {sha}"
            );
        }
        let changes = verdict(&answer.text).filter(|_| !answer.stopped && answer.failed.is_none());
        let findings = without_verdict(&answer.text);
        let found = match changes {
            Some(true) => numbered(&findings).len().max(1),
            _ => 0,
        };
        let send = changes == Some(true)
            && self.rounds_used < opts.review_rounds
            && wt.path.join(".git").exists();
        let file = format!("review{n}.log");
        let path = log
            .as_ref()
            .map(|l| format!(": {}", l.dir().join(&file).display()))
            .unwrap_or_default();
        let record = json!({
            "n": n,
            "after_stage": stage,
            "agent": name,
            "model": self.model,
            "commit": before.commit,
            "how": answer.how,
            "why": answer.failed.as_ref().map(|(line, _)| line),
            "secs": answer.secs,
            "verdict": changes.map(|c| if c { "changes" } else { "pass" }),
            "findings": found,
            "sent_back": send,
            "sent_to": send.then_some(writer),
            "log": file,
        });
        let _ = writeln!(w, "{}", line(&record));
        if changes == Some(true) {
            for first in first_lines(&findings) {
                let _ = writeln!(w, "{first}");
            }
        }
        if undone {
            let _ = writeln!(
                w,
                "note: {name} changed files during its review; they were restored"
            );
        }
        if let Some(log) = log.as_mut() {
            log.review(n, &answer.text, &answer.stderr, record);
        }
        let _ = w.flush();
        if answer.stopped {
            return Step::Stopped(stop.exit_code().unwrap_or(130));
        }
        match changes {
            None => {
                let why = answer
                    .failed
                    .map_or_else(|| "gave no verdict".to_string(), |(_, why)| why);
                self.caution = Some(format!("the work was not reviewed: {name} {why}"));
                Step::Done
            }
            Some(false) => Step::Done,
            Some(true) if send => {
                self.rounds_used += 1;
                self.sent = (found, path);
                let section = findings_section(name, &findings);
                self.earlier = Some(Earlier {
                    findings,
                    commit: before.commit,
                });
                Step::SendBack(section, n)
            }
            Some(true) => {
                self.caution = Some(format!(
                    "the review by {name} found {found} point(s) that nobody has worked on{path}"
                ));
                Step::Done
            }
        }
    }

    /// Run the reviewing agent the way a stage runs one.
    fn ask(
        &self,
        scene: &Scene<'_>,
        prompt: &str,
        log: &mut Option<RunLog>,
        stage: usize,
    ) -> Answer {
        let Scene {
            wt,
            work_dir,
            opts,
            stop,
        } = *scene;
        let agent = self.agent.agent;
        let model = self.model.as_deref();
        let mut command = clean_command(&self.agent.path);
        command
            .current_dir(work_dir)
            .env("RELAY_BASE", &wt.base)
            .env("PIPISHRIMP_IN_RELAY", "1")
            .args(unattended_argv_with_model(agent, prompt, model));
        if let Some(extra) = agent.stream_args {
            command.args(extra);
        }
        super::codex_add_worktree_dir(&mut command, agent.binary, work_dir, &wt.path);
        let idle = agent.stream_args.and(opts.idle_timeout);
        let streams = agent.stream_args.is_some();
        let started = Instant::now();
        let mut state = super::state_in(&wt.path);
        let mut spoken = TailText::default();
        let mut plain_lines = TailText::default();
        let result_seen = Cell::new(false);
        let idle_held = Cell::new(Duration::ZERO);
        let watched = {
            let mut live = log
                .as_mut()
                .map(|l| l.start_review(self.n, stage, agent.binary, model));
            if let Some(live) = &live {
                live.watch_next_spawn();
            }
            run_watched_until_result(
                command,
                opts.stage_timeout,
                idle,
                Some(stop.as_cancel()),
                (&result_seen, opts.result_grace, &idle_held),
                &mut |line| {
                    state.push_line(line);
                    let waiting = state.background_running();
                    result_seen.set(streams && state.finished().is_some() && !waiting);
                    if let Some(live) = live.as_mut() {
                        live.doing(state.doing());
                        live.line(line, state.last_action(), state.tool_calls());
                    }
                    if !state.raw_piece() {
                        note_stdout_line(&mut spoken, &mut plain_lines, line);
                    }
                    super::busy(&state, &idle_held) || waiting
                },
            )
        };
        let secs = started.elapsed().as_secs();
        let (mut outcome, lingered) = match watched {
            Ok(pair) => pair,
            Err(e) => (
                Outcome {
                    exit: None,
                    stdout: String::new(),
                    stderr: format!("could not start: {e}"),
                    timed_out: false,
                    cancelled: false,
                    stalled: false,
                },
                false,
            ),
        };
        let stopped = outcome.cancelled || stop.is_requested();
        if streams
            && state.finished().is_some()
            && (lingered || (outcome.timed_out && !state.background_running()))
            && !outcome.cancelled
        {
            outcome.exit = Some(0);
            outcome.timed_out = false;
        }
        let left = super::left_a_command(agent.binary, streams, &state, &mut outcome);
        let plain = plain_lines.into_string();
        let text = if state.saw_events() {
            stage_text(&state.final_text(), &plain)
        } else {
            outcome.stdout
        };
        let unfinished = state.saw_events() && state.finished().is_none() && left.is_none();
        let clean = outcome.exit == Some(0)
            && !outcome.stalled
            && !outcome.timed_out
            && !unfinished
            && state.finished() != Some(false);
        let limit = (!clean)
            .then(|| {
                state.usage_limit().map(str::to_string).or_else(|| {
                    [
                        state.error_result_text(),
                        state.last_retry(),
                        Some(outcome.stderr.as_str()),
                        Some(plain.as_str()),
                    ]
                    .into_iter()
                    .flatten()
                    .find_map(|t| relay_log::usage_limit_line(&last_lines(t)))
                })
            })
            .flatten();
        let limit = limit.map(|m| relay_log::one_line(&printable(&m), 200));
        let at_limit = if outcome.stalled {
            let secs = idle.map_or(secs, |d| d.as_secs());
            Some(format!("stopped: no activity for {secs}s"))
        } else if outcome.timed_out {
            let limit = opts.stage_timeout.as_secs();
            Some(format!("stopped at the {limit}s limit"))
        } else {
            None
        };
        let failed =
            if clean || stopped {
                None
            } else if let Some(message) = limit {
                Some((
                    format!("out of usage: {message}"),
                    format!("ran out of usage ({message})"),
                ))
            } else if let Some(stopped) = &at_limit {
                Some((stopped.clone(), format!("was {stopped}")))
            } else {
                let reason = failure_reason(&outcome.stderr, state.error_result_text())
                    .unwrap_or_else(|| match outcome.exit {
                        Some(0) => "ended without a final answer".to_string(),
                        Some(code) => format!("exit {code}"),
                        None => "killed by a signal".to_string(),
                    });
                let reason = printable(&reason);
                Some((reason.clone(), format!("could not work ({reason})")))
            };
        let how = match (stopped, at_limit) {
            (true, _) => super::signal_name(stop.exit_code().unwrap_or(130)).to_string(),
            (false, Some(how)) => how,
            (false, None) if clean => "finished".to_string(),
            (false, None) => outcome
                .exit
                .map_or_else(|| "did not run".to_string(), |c| format!("exit {c}")),
        };
        Answer {
            text,
            stderr: outcome.stderr,
            how,
            secs,
            stopped,
            failed,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{run, run_resume, run_with_stop, ResumeOptions, RESULT_GRACE};
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    const FINDING: &str =
        "echo '1. state.txt:1 - empty input -> wrong. Read it.'; echo '**REVIEW: CHANGES**'";

    /// A repository, the stand-in agents, and a place for what they note.
    struct Setup {
        repo: tempfile::TempDir,
        bin: tempfile::TempDir,
        rec: tempfile::TempDir,
        logs: tempfile::TempDir,
    }

    impl Setup {
        /// Each script gets `$REC` and `$n`, the number of its call.
        fn new(writer: &str, reviewer: &str) -> Self {
            pipishrimp_core::external::keep_worktrees_in_temp();
            let s = Setup {
                repo: tempfile::tempdir().unwrap(),
                bin: tempfile::tempdir().unwrap(),
                rec: tempfile::tempdir().unwrap(),
                logs: tempfile::tempdir().unwrap(),
            };
            std::fs::write(s.repo.path().join("state.txt"), "broken\n").unwrap();
            git(s.repo.path(), &["init", "-q"]);
            git(s.repo.path(), &["add", "-A"]);
            git(s.repo.path(), &["commit", "-q", "-m", "base"]);
            for (name, body) in [("agy", writer), ("cursor-agent", reviewer)] {
                let path = s.bin.path().join(name);
                let head = format!(
                    "#!/bin/sh\nREC={}\necho x >> $REC/{name}\nn=$(($(wc -l < $REC/{name})))\nprintf '%s' \"$2\" > $REC/{name}.$n\n",
                    s.rec.path().display()
                );
                std::fs::write(&path, format!("{head}{body}\n")).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            s
        }

        fn opts(&self) -> RelayOptions {
            RelayOptions {
                task: "make state.txt say fixed".into(),
                chain: vec!["agy".into()],
                accept: "grep -q fixed state.txt".into(),
                unchecked: false,
                chain_from: None,
                picked_note: None,
                codex_note: None,
                agy_note: None,
                accept_host: None,
                accept_timeout: Duration::from_secs(600),
                stage_timeout: Duration::from_secs(120),
                repair: 0,
                idle_timeout: None,
                result_grace: RESULT_GRACE,
                repo: self.repo.path().to_path_buf(),
                log_root: Some(self.logs.path().to_path_buf()),
                link: Vec::new(),
                wait_for_limit: None,
                review: Some("cursor-agent".into()),
                review_rounds: 1,
                detached: false,
            }
        }

        fn run(&self, opts: &RelayOptions) -> (i32, String) {
            let mut out = Vec::new();
            let code = run(&mut out, self.bin.path().as_os_str(), opts);
            (code, String::from_utf8(out).unwrap())
        }

        /// Run, and stop once a script has written `$REC/pid`.
        fn run_and_stop(&self) -> (i32, String) {
            let stop = StopFlag::new();
            let mut out = Vec::new();
            let pid = self.rec.path().join("pid");
            let code = std::thread::scope(|s| {
                s.spawn(|| {
                    let deadline = Instant::now() + Duration::from_secs(60);
                    while !pid.exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    stop.request(130);
                });
                run_with_stop(&mut out, self.bin.path().as_os_str(), &self.opts(), &stop)
            });
            (code, String::from_utf8(out).unwrap())
        }

        fn resume(&self) -> (i32, String) {
            let req = ResumeOptions {
                run: self.record()["id"].as_str().unwrap().to_string(),
                cwd: self.repo.path().to_path_buf(),
                log_root: Some(self.logs.path().to_path_buf()),
                ..ResumeOptions::default()
            };
            let mut out = Vec::new();
            let code = run_resume(&mut out, self.bin.path().as_os_str(), &req);
            (code, String::from_utf8(out).unwrap())
        }

        fn record(&self) -> Value {
            relay_log::runs(self.logs.path())[0].clone()
        }

        fn noted(&self, name: &str) -> String {
            std::fs::read_to_string(self.rec.path().join(name)).unwrap_or_default()
        }

        fn shown(&self, rev_path: &str) -> String {
            let branch = self.record()["branch"].as_str().unwrap().to_string();
            git(self.repo.path(), &["show", &format!("{branch}:{rev_path}")])
        }
    }

    #[test]
    fn the_verdict_is_the_last_line_that_gives_one() {
        assert_eq!(
            verdict("REVIEW: CHANGES\n> **REVIEW: PASS**\nbye"),
            Some(false)
        );
        assert_eq!(verdict("## `REVIEW:` CHANGES"), Some(true));
        assert_eq!(verdict("all good"), None);
    }

    #[test]
    fn findings_are_the_numbered_lines() {
        let text = "Found:\n1. a\n   more\n12. b\n1.5 is not\n- 3. nor this";
        assert_eq!(numbered(text), ["1. a", "12. b"]);
        let long = format!("1. {}", "x".repeat(300));
        assert_eq!(first_lines(&long)[0].len(), 162);
    }

    #[test]
    fn a_review_that_passes_at_once_leaves_no_caution() {
        let s = Setup::new("echo fixed > state.txt", "echo 'REVIEW: PASS'");
        let (code, text) = s.run(&s.opts());
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("review 1 cursor-agent"), "{text}");
        assert!(text.contains(": no defect found"), "{text}");
        assert!(text.contains("\nAccepted. Review:"), "{text}");
        assert_eq!(s.noted("agy").lines().count(), 1);
        let prompt = s.noted("cursor-agent.1");
        assert!(prompt.starts_with("You are reviewing a finished change"));
        assert!(!prompt.contains("An earlier review"), "{prompt}");
        let run = s.record();
        assert_eq!(run["reviews"][0]["verdict"], "pass");
        assert!(run["accepted_commit"].is_string());
    }

    #[test]
    fn findings_go_back_and_the_change_is_reviewed_again() {
        let s = Setup::new(
            "echo fixed > state.txt; echo $n > extra.txt; echo did-$n",
            &format!("if [ $n = 1 ]; then {FINDING}; else echo 'REVIEW: PASS'; fi"),
        );
        let (code, text) = s.run(&s.opts());
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("1 finding(s), sent back to agy"), "{text}");
        assert!(text.contains("  1. state.txt:1"), "{text}");
        assert!(text.contains("(after review 1)"), "{text}");
        assert!(text.contains("\nAccepted. Review:"), "{text}");
        let prompt = s.noted("agy.2");
        assert!(prompt.contains("Another agent (cursor-agent) then reviewed all changes."));
        assert!(
            prompt.contains("Check each point against the code first"),
            "{prompt}"
        );
        assert!(!prompt.contains(CLOSING_PASSED), "{prompt}");
        let again = s.noted("cursor-agent.2");
        assert!(again.contains("An earlier review found"), "{again}");
        assert!(again.contains("The author's answer:\ndid-2"), "{again}");
    }

    #[test]
    fn findings_left_when_the_rounds_are_used_up_are_a_caution() {
        let s = Setup::new("echo fixed > state.txt; echo $n > extra.txt", FINDING);
        let (code, text) = s.run(&s.opts());
        assert_eq!(code, 0, "{text}");
        assert_eq!(s.noted("agy").lines().count(), 2, "{text}");
        assert_eq!(s.noted("cursor-agent").lines().count(), 2, "{text}");
        assert!(
            text.contains("found 1 point(s) that nobody has worked on: "),
            "{text}"
        );
        assert!(text.contains("review2.log"), "{text}");
    }

    #[test]
    fn a_round_that_fails_leaves_the_accepted_work_on_the_branch() {
        let s = Setup::new(
            "if [ $n = 1 ]; then echo fixed > state.txt; else echo worse > state.txt; fi",
            FINDING,
        );
        let (code, text) = s.run(&s.opts());
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("the attempt to fix them did not pass"),
            "{text}"
        );
        assert_eq!(s.shown("state.txt").trim(), "fixed");
        let run = s.record();
        assert_eq!(run["accepted"], true);
        let worktree = Path::new(run["worktree"].as_str().unwrap());
        assert_eq!(git(worktree, &["status", "--porcelain"]).trim(), "");
        let subject = git(worktree, &["log", "-1", "--format=%s"]);
        assert!(subject.starts_with("relay: back to the accepted work (stage 1)"));
    }

    #[test]
    fn with_no_rounds_the_findings_are_only_reported() {
        let s = Setup::new("echo fixed > state.txt", FINDING);
        let mut o = s.opts();
        o.review_rounds = 0;
        let (code, text) = s.run(&o);
        assert_eq!(code, 0, "{text}");
        assert_eq!(s.noted("agy").lines().count(), 1, "{text}");
        assert!(text.contains("nobody has worked on"), "{text}");
    }

    #[test]
    fn an_answer_without_a_verdict_means_not_reviewed() {
        let s = Setup::new("echo fixed > state.txt", "echo 'looks fine'");
        let (code, text) = s.run(&s.opts());
        assert_eq!(code, 0, "{text}");
        assert!(text.contains(": no verdict"), "{text}");
        assert!(
            text.contains("the work was not reviewed: cursor-agent gave no verdict"),
            "{text}"
        );
    }

    #[test]
    fn a_reviewer_out_of_usage_does_not_fail_the_run() {
        let s = Setup::new(
            "echo fixed > state.txt",
            "echo 'Error: you have reached your usage limit.' >&2; exit 1",
        );
        let (code, text) = s.run(&s.opts());
        assert_eq!(code, 0, "{text}");
        assert!(text.contains(": could not work (out of usage: "), "{text}");
        assert!(
            text.contains("the work was not reviewed: cursor-agent ran out of usage"),
            "{text}"
        );
    }

    #[test]
    fn what_a_reviewer_does_to_the_worktree_is_undone() {
        let s = Setup::new(
            "echo fixed > state.txt",
            "git checkout -q -b theirs; echo x > state.txt; git -c user.name=a -c user.email=a@b commit -qam x; echo y > new.txt; echo 'REVIEW: PASS'",
        );
        let (code, text) = s.run(&s.opts());
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("note: cursor-agent changed files during its review"),
            "{text}"
        );
        let run = s.record();
        let worktree = Path::new(run["worktree"].as_str().unwrap());
        let head = git(worktree, &["symbolic-ref", "HEAD"]);
        assert_eq!(
            head.trim(),
            format!("refs/heads/{}", run["branch"].as_str().unwrap())
        );
        assert_eq!(
            git(worktree, &["rev-parse", "HEAD"]).trim(),
            run["accepted_commit"].as_str().unwrap()
        );
        assert_eq!(git(worktree, &["status", "--porcelain"]).trim(), "");
    }

    #[test]
    fn what_a_reviewer_does_to_the_repository_is_said_and_the_stash_put_back() {
        let s = Setup::new(
            "echo fixed > state.txt",
            "echo \"$RELAY_BASE\" > $REC/base; git stash pop -q; git config core.pager less; echo 'REVIEW: PASS'",
        );
        let repo = s.repo.path();
        std::fs::write(repo.join("notes.txt"), "notes\n").unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", "notes"]);
        std::fs::write(repo.join("notes.txt"), "mine\n").unwrap();
        git(repo, &["stash", "push", "-q", "-m", "my work"]);
        let stash = git(repo, &["stash", "list", "--format=%H"]);
        assert_eq!(stash.lines().count(), 1);
        let (code, text) = s.run(&s.opts());
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("your git stash disappeared while cursor-agent ran; it was put back: ")
                && text.contains("my work"),
            "{text}"
        );
        assert_eq!(git(repo, &["stash", "list", "--format=%H"]), stash);
        assert!(
            text.contains("changed during this review (core.pager)"),
            "{text}"
        );
        assert!(text.contains("changed during this run"), "{text}");
        assert_eq!(
            s.noted("base").trim(),
            git(repo, &["rev-parse", "HEAD"]).trim()
        );
    }

    #[test]
    fn a_stop_during_a_review_is_resumed_with_the_review() {
        let s = Setup::new(
            "echo fixed > state.txt",
            "if [ $n = 1 ]; then echo junk > junk.txt; echo $$ > $REC/pid; exec sleep 120; fi; echo 'REVIEW: PASS'",
        );
        let (code, text) = s.run_and_stop();
        assert_eq!(code, 130, "{text}");
        assert!(text.contains("The check had already passed on "), "{text}");
        let (code, text) = s.resume();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("Accepted without another agent"), "{text}");
        assert!(text.contains(": no defect found"), "{text}");
        assert_eq!(s.noted("agy").lines().count(), 1, "{text}");
        assert!(!text.contains("carried over"), "{text}");
    }

    #[test]
    fn a_stop_in_the_round_after_a_review_is_resumed_with_its_findings() {
        let s = Setup::new(
            "if [ $n = 1 ]; then echo fixed > state.txt; elif [ $n = 2 ]; then echo wip > state.txt; echo $$ > $REC/pid; exec sleep 120; else echo fixed > state.txt; echo done > extra.txt; fi",
            &format!("if [ $n = 1 ]; then {FINDING}; else echo 'REVIEW: PASS'; fi"),
        );
        let (code, text) = s.run_and_stop();
        assert_eq!(code, 130, "{text}");
        assert!(
            text.contains("to take that work: git merge --no-edit "),
            "{text}"
        );
        let (code, text) = s.resume();
        assert_eq!(code, 0, "{text}");
        let prompt = s.noted("agy.3");
        assert!(prompt.contains("1. state.txt:1"), "{prompt}");
        assert!(text.contains(": no defect found"), "{text}");
    }

    #[test]
    fn without_review_nothing_is_added() {
        let s = Setup::new("echo fixed > state.txt", FINDING);
        let mut o = s.opts();
        o.review = None;
        let (code, text) = s.run(&o);
        assert_eq!(code, 0, "{text}");
        assert!(!text.contains("review "), "{text}");
        assert_eq!(s.noted("cursor-agent"), "");
        let run = s.record();
        for key in ["review", "review_rounds", "reviews", "accepted_commit"] {
            assert!(run.get(key).is_none(), "{key}: {run}");
        }
    }

    #[test]
    fn go_back_uses_relay_identity_under_use_config_only() {
        let s = Setup::new(
            "if [ $n = 1 ]; then echo fixed > state.txt; else echo worse > state.txt; fi",
            FINDING,
        );
        git(s.repo.path(), &["config", "user.useConfigOnly", "true"]);
        let (code, text) = s.run(&s.opts());
        assert_eq!(code, 0, "{text}");
        assert_eq!(s.shown("state.txt").trim(), "fixed");
        let run = s.record();
        let worktree = Path::new(run["worktree"].as_str().unwrap());
        let subject = git(worktree, &["log", "-1", "--format=%s"]);
        assert!(subject.starts_with("relay: back to the accepted work (stage 1)"));
        let author = git(worktree, &["log", "-1", "--format=%an <%ae>"]);
        assert_eq!(author.trim(), "pipishrimp-relay <relay@localhost>");
    }

    #[test]
    fn a_stop_after_sending_findings_back_does_not_accept_without_an_agent() {
        let s = Setup::new(
            "echo fixed > state.txt; echo $n > extra.txt",
            "echo 'REVIEW: PASS'",
        );
        let base = git(s.repo.path(), &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        git(s.repo.path(), &["checkout", "-q", "-b", "relay/sent-back"]);
        std::fs::write(s.repo.path().join("state.txt"), "fixed\n").unwrap();
        git(s.repo.path(), &["commit", "-q", "-am", "fix"]);
        let tip = git(s.repo.path(), &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        git(s.repo.path(), &["checkout", "-q", "-"]);

        let mut old = RunLog::create(
            s.logs.path(),
            "relay/sent-back",
            json!({
                "task": "make state.txt say fixed",
                "chain": ["agy"],
                "accept": "grep -q fixed state.txt",
                "repo": s.repo.path().display().to_string(),
                "base": base,
                "branch": "relay/sent-back",
                "worktree": "/no/such/wt",
                "review": "cursor-agent",
                "review_rounds": 1,
                "accepted_commit": tip,
                "interrupted": true,
            }),
        )
        .unwrap();
        old.stage(
            1,
            "did-1",
            "",
            "ok",
            json!({"agent": "agy", "how": "finished", "exit": 0, "accepted": true, "files": 1, "secs": 1}),
        );
        old.review(
            1,
            "1. state.txt:1 - missing check -> wrong. Read it.\nREVIEW: CHANGES",
            "",
            json!({
                "n": 1,
                "after_stage": 1,
                "agent": "cursor-agent",
                "model": null,
                "commit": tip,
                "how": "finished",
                "why": null,
                "secs": 1,
                "verdict": "changes",
                "findings": 1,
                "sent_back": true,
                "sent_to": "agy",
                "log": "review1.log",
            }),
        );

        let (code, text) = s.resume();
        assert_eq!(code, 0, "{text}");
        assert!(!text.contains("Accepted without another agent"), "{text}");
        assert_eq!(s.noted("agy").lines().count(), 1, "{text}");
        let prompt = s.noted("agy.1");
        assert!(
            prompt.contains("1. state.txt:1 - missing check -> wrong."),
            "{prompt}"
        );
        assert!(text.contains(": no defect found"), "{text}");
    }

    #[test]
    fn pending_findings_ignores_a_review_followed_by_an_accepted_stage() {
        let logs = tempfile::tempdir().unwrap();
        let mut old = RunLog::create(
            logs.path(),
            "relay/after-fix",
            json!({
                "task": "task",
                "chain": ["agy"],
                "accept": "true",
                "repo": "/repo",
                "branch": "relay/after-fix",
                "base": "abc",
                "worktree": "/no/such/wt",
            }),
        )
        .unwrap();
        old.stage(
            1,
            "",
            "",
            "",
            json!({"agent": "agy", "how": "finished", "exit": 0, "accepted": true, "files": 1, "secs": 1}),
        );
        old.review(
            1,
            "1. a.rs:1 - old bug -> wrong. Read it.\nREVIEW: CHANGES",
            "",
            json!({
                "n": 1,
                "after_stage": 1,
                "agent": "cursor-agent",
                "model": null,
                "commit": "def",
                "how": "finished",
                "why": null,
                "secs": 1,
                "verdict": "changes",
                "findings": 1,
                "sent_back": true,
                "sent_to": "agy",
                "log": "review1.log",
            }),
        );
        old.stage(
            2,
            "",
            "",
            "",
            json!({"agent": "agy", "how": "finished", "exit": 0, "accepted": false, "after_review": 1, "files": 1, "secs": 1}),
        );
        let run = relay_log::runs(logs.path())[0].clone();
        assert!(pending_findings(logs.path(), [&run, &run]).is_some());

        let mut fixed = RunLog::create(
            logs.path(),
            "relay/after-fix-ok",
            json!({
                "task": "task",
                "chain": ["agy"],
                "accept": "true",
                "repo": "/repo",
                "branch": "relay/after-fix-ok",
                "base": "abc",
                "worktree": "/no/such/wt",
            }),
        )
        .unwrap();
        fixed.stage(
            1,
            "",
            "",
            "",
            json!({"agent": "agy", "how": "finished", "exit": 0, "accepted": true, "files": 1, "secs": 1}),
        );
        fixed.review(
            1,
            "1. a.rs:1 - old bug -> wrong. Read it.\nREVIEW: CHANGES",
            "",
            json!({
                "n": 1,
                "after_stage": 1,
                "agent": "cursor-agent",
                "model": null,
                "commit": "def",
                "how": "finished",
                "why": null,
                "secs": 1,
                "verdict": "changes",
                "findings": 1,
                "sent_back": true,
                "sent_to": "agy",
                "log": "review1.log",
            }),
        );
        fixed.stage(
            2,
            "",
            "",
            "",
            json!({"agent": "agy", "how": "finished", "exit": 0, "accepted": true, "after_review": 1, "files": 1, "secs": 1}),
        );
        let run_fixed = relay_log::runs(logs.path())
            .into_iter()
            .find(|r| r["id"] == "relay-after-fix-ok")
            .unwrap();
        assert!(pending_findings(logs.path(), [&run_fixed, &run_fixed]).is_none());

        let mut carried = RunLog::create(
            logs.path(),
            "relay/after-carried-ok",
            json!({
                "task": "task",
                "chain": ["agy"],
                "accept": "true",
                "repo": "/repo",
                "branch": "relay/after-carried-ok",
                "base": "abc",
                "worktree": "/no/such/wt",
                "from_review": {"agent": "cursor-agent", "findings": "1. old"},
            }),
        )
        .unwrap();
        carried.stage(
            1,
            "",
            "",
            "",
            json!({"agent": "agy", "how": "finished", "exit": 0, "accepted": true, "files": 1, "secs": 1}),
        );
        let run_carried = relay_log::runs(logs.path())
            .into_iter()
            .find(|r| r["id"] == "relay-after-carried-ok")
            .unwrap();
        assert!(pending_findings(logs.path(), [&run_carried, &run_carried]).is_none());
    }

    #[test]
    fn without_verdict_keeps_findings_that_quote_a_verdict_marker() {
        let answer = "1. relay_review.rs:111 - `REVIEW: PASS` inside a finding -> dropped. Read it.\n\
                      2. relay_review.rs:112 - `REVIEW: CHANGES` inside a finding -> dropped. Read it.\n\
                      **REVIEW: CHANGES**";
        let findings = without_verdict(answer);
        assert_eq!(verdict(answer), Some(true));
        assert_eq!(numbered(&findings).len(), 2, "{findings}");
        assert!(findings.contains("REVIEW: PASS"), "{findings}");
        assert!(findings.contains("REVIEW: CHANGES"), "{findings}");
    }

    #[test]
    fn a_stop_during_a_review_records_interrupted_without_a_failure_reason() {
        let s = Setup::new(
            "echo fixed > state.txt",
            "echo $$ > $REC/pid; exec sleep 120",
        );
        let (code, text) = s.run_and_stop();
        assert_eq!(code, 130, "{text}");
        assert!(text.contains("interrupted (SIGINT)"), "{text}");
        assert!(!text.contains("could not work"), "{text}");
        let run = s.record();
        assert!(run["reviews"][0]["why"].is_null(), "{run}");
        assert_eq!(run["reviews"][0]["how"], "interrupted (SIGINT)");
    }

    #[test]
    fn resume_after_accepted_without_agent_skips_exhausted_first_agent() {
        let s = Setup::new(
            "exit 1",
            &format!("if [ $n = 1 ]; then {FINDING}; else echo 'REVIEW: PASS'; fi"),
        );
        let claude = s.bin.path().join("claude");
        std::fs::write(
            &claude,
            format!(
                "#!/bin/sh\necho x >> {}/claude\necho fixed > state.txt\necho claude > extra.txt\n",
                s.rec.path().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let base = git(s.repo.path(), &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        git(s.repo.path(), &["checkout", "-q", "-b", "relay/ex-review"]);
        std::fs::write(s.repo.path().join("state.txt"), "fixed\n").unwrap();
        git(s.repo.path(), &["commit", "-q", "-am", "fix"]);
        let tip = git(s.repo.path(), &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        git(s.repo.path(), &["checkout", "-q", "-"]);

        let future = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + 3600;
        let mut old = RunLog::create(
            s.logs.path(),
            "relay/ex-review",
            json!({
                "task": "make state.txt say fixed",
                "chain": ["agy", "claude"],
                "accept": "grep -q fixed state.txt",
                "repo": s.repo.path().display().to_string(),
                "base": base,
                "branch": "relay/ex-review",
                "worktree": "/no/such/wt",
                "review": "cursor-agent",
                "review_rounds": 1,
                "accepted_commit": tip,
                "exhausted": {"agy": future},
                "interrupted": true,
            }),
        )
        .unwrap();
        old.stage(
            1,
            "",
            "usage limit reached",
            "",
            json!({
                "agent": "agy",
                "how": "exit 1",
                "exit": 1,
                "out_of_usage": true,
                "usage_limit": "usage limit reached",
                "resets_at": future,
                "accepted": false,
                "files": 0,
                "secs": 1,
            }),
        );
        old.stage(
            2,
            "did-2",
            "",
            "ok",
            json!({"agent": "claude", "how": "finished", "exit": 0, "accepted": true, "files": 1, "secs": 1}),
        );

        let (code, text) = s.resume();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("Accepted without another agent"), "{text}");
        assert!(text.contains("skipping agy"), "{text}");
        assert_eq!(s.noted("agy"), "", "{text}");
        assert_eq!(s.noted("claude").lines().count(), 1, "{text}");
        assert!(text.contains(": no defect found"), "{text}");
    }
}
