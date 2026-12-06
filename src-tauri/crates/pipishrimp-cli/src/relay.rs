//! `pipishrimp relay`: run a task through a chain of other coding agents, verifying after each one.
//!
//! The first agent works in an isolated git worktree on a new branch. When it stops, THIS process runs
//! the acceptance command (what the agent says about its own work is never taken as the result). If it
//! passes, the relay is done; if not, the next agent gets a handoff packet made of facts (the files the
//! previous one changed according to git, and the real acceptance output) plus the previous agent's last
//! words, labelled as an unverified claim. The result is left on a branch for the user to review; nothing
//! is applied to the user's own checkout.

use pipishrimp_core::external::{
    clean_command, git, run_limited, scan, tail, unattended_argv, Found, Outcome, Worktree,
};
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
    pub repo: PathBuf,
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

fn resolve_chain<'a>(chain: &[String], found: &'a [Found]) -> Result<Vec<&'a Found>, String> {
    let mut out = Vec::new();
    for name in chain {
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
        out.push(f);
    }
    if out.is_empty() {
        return Err("the chain is empty".to_string());
    }
    Ok(out)
}

/// `pipishrimp relay`. Returns 0 when some stage passed the acceptance command, 1 when none did,
/// 2 when it could not start.
pub fn run<W: Write>(w: &mut W, path_var: &OsStr, opts: &RelayOptions) -> i32 {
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
    let _ = writeln!(w, "relay on branch {} in {}", wt.branch, wt.path.display());

    let mut previous: Option<(String, Outcome)> = None;
    let mut accepted = false;
    let mut acceptance_output = String::new();
    let never = AtomicBool::new(false);
    for (i, f) in chain.iter().enumerate() {
        let stage = i + 1;
        let prompt = match &previous {
            None => opts.task.clone(),
            Some((name, outcome)) => {
                let claim = (outcome.exit == Some(0) && !outcome.timed_out)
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
            .current_dir(&wt.path)
            .args(unattended_argv(f.agent, &prompt));
        let started = Instant::now();
        let outcome = run_limited(command, opts.stage_timeout, Some(&never)).unwrap_or(Outcome {
            exit: None,
            stdout: "could not start".to_string(),
            stderr: String::new(),
            timed_out: false,
            cancelled: false,
        });
        wt.checkpoint(&format!("relay stage {stage}: {}", f.agent.binary));
        let files = git(&wt.path, &["diff", "--name-only", "HEAD~1", "HEAD"])
            .lines()
            .count();
        let mut accept = Command::new("sh");
        accept.current_dir(&wt.path).args(["-c", &opts.accept]);
        let verdict = run_limited(accept, Duration::from_secs(600), None);
        accepted = matches!(&verdict, Ok(o) if o.exit == Some(0));
        acceptance_output = verdict.map(|o| o.output()).unwrap_or_default();
        let how = match (outcome.timed_out, outcome.exit) {
            (true, _) => "stopped at the time limit".to_string(),
            (false, Some(0)) => "finished".to_string(),
            (false, Some(c)) => format!("exit {c}"),
            (false, None) => "did not run".to_string(),
        };
        let _ = writeln!(
            w,
            "stage {stage}  {:<13} {how}, {}s, {files} file(s) changed, acceptance: {}",
            f.agent.binary,
            started.elapsed().as_secs(),
            if accepted { "PASSED" } else { "FAILED" }
        );
        if accepted {
            break;
        }
        previous = Some((f.agent.binary.to_string(), outcome));
    }
    let (base, branch, work) = (&wt.base, &wt.branch, wt.path.display());
    if accepted {
        let _ = writeln!(
            w,
            "\nAccepted. Review:  git diff {base}..{branch}\nKeep it:  git merge {branch}   (worktree: {work})"
        );
        0
    } else {
        let _ = writeln!(
            w,
            "\nNo stage passed `{}`. The work so far is on {branch} ({work}) for you to inspect.",
            opts.accept
        );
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
            repo: repo.to_path_buf(),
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
    fn the_packet_leads_with_the_task_and_keeps_only_the_end_of_long_output() {
        let long = format!("{}END", "x".repeat(5000));
        let p = handoff_packet("T", "agy", 2, " a.py | 2 +-", &long, Some("claim"));
        assert!(p.starts_with("T\n"));
        assert!(p.contains("a.py | 2 +-") && p.contains("END") && p.len() < 4500);
    }
}
