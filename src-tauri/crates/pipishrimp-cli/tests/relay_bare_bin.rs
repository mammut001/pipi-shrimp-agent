//! Black-box tests for bare `pipishrimp relay "<task>"` calls using the real binary
//! and stand-in shell scripts as agents.

#![cfg(unix)]

use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

struct Env {
    bin: tempfile::TempDir,
    home: tempfile::TempDir,
    tmp: tempfile::TempDir,
    cfg: tempfile::TempDir,
    data: tempfile::TempDir,
    repo: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let e = Self {
            bin: tempfile::tempdir().unwrap(),
            home: tempfile::tempdir().unwrap(),
            tmp: tempfile::tempdir().unwrap(),
            cfg: tempfile::tempdir().unwrap(),
            data: tempfile::tempdir().unwrap(),
            repo: tempfile::tempdir().unwrap(),
        };
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(e.repo.path())
                .env("HOME", e.home.path())
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "test"]);
        git(&["config", "user.email", "test@example.com"]);
        std::fs::write(e.repo.path().join("state.txt"), "broken\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "base"]);
        e
    }

    fn stand_in(&self, name: &str, body: &str) {
        let p = self.bin.path().join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_pipishrimp"));
        c.args(args)
            .current_dir(self.repo.path())
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.bin.path().display()),
            )
            .env("HOME", self.home.path())
            .env("TMPDIR", self.tmp.path())
            .env("PIPISHRIMP_CONFIG_DIR", self.cfg.path())
            .env("PIPI_SHRIMP_DATA_DIR", self.data.path())
            .env_remove("PIPISHRIMP_IN_RELAY")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let out = self.cmd(args).output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn latest_run_json(&self) -> Value {
        let root = self.data.path().join("relay-runs");
        let mut dirs: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        dirs.sort_by_key(|p| {
            let text = std::fs::read_to_string(p.join("run.json")).unwrap_or_default();
            let v: Value = serde_json::from_str(&text).unwrap_or_default();
            let id_nums: Vec<u64> = v["id"]
                .as_str()
                .unwrap_or("")
                .split('-')
                .filter_map(|s| s.parse().ok())
                .collect();
            (v["started"].as_u64().unwrap_or(0), id_nums)
        });
        let last = dirs.last().expect("no relay run recorded");
        serde_json::from_str(&std::fs::read_to_string(last.join("run.json")).unwrap()).unwrap()
    }
}

fn find_id(text: &str) -> &str {
    text.lines()
        .find_map(|l| l.strip_prefix("run:"))
        .map(str::trim)
        .expect("missing run: line")
}

#[test]
fn bare_call_picks_agents_runs_unchecked_and_exits_3() {
    let e = Env::new();
    let rec = tempfile::tempdir().unwrap();
    e.stand_in(
        "agy",
        &format!(
            "echo fixed > state.txt; printf '%s' \"$PIPISHRIMP_IN_RELAY\" > {}/in_relay; echo 'done making fix'",
            rec.path().display()
        ),
    );
    e.stand_in("cursor-agent", "exit 0");

    let (code, out, err) = e.run(&["relay", "fix state.txt to say fixed", "--foreground"]);
    assert_eq!(code, 3, "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains("relay on branch relay/"), "{out}");
    assert!(out.contains("run:    relay-"), "{out}");
    assert!(
        out.contains(
            "agents: agy (installed), then cursor-agent (installed)   change: --chain a,b"
        ),
        "{out}"
    );
    assert!(
        out.contains("check:  none given; you review the diff and run the tests at the end"),
        "{out}"
    );
    assert!(
        out.contains("limits: 2400s per agent, 600s of silence"),
        "{out}"
    );
    assert!(out.contains("agy started (stage 1)"), "{out}");
    assert!(out.contains("acceptance: not checked"), "{out}");
    assert!(
        out.contains("Finished, NOT CHECKED: agy ended normally; 1 file(s) differ. Nothing has shown yet that the work is right."),
        "{out}"
    );
    assert!(
        out.contains("agy said (its own claim):\n  | done making fix"),
        "{out}"
    );
    assert!(out.contains("Review:  git diff "), "{out}");
    assert!(
        out.contains("Test it: run the project's tests in "),
        "{out}"
    );
    assert!(
        out.contains("If a test fails:  pipishrimp relay --resume ")
            && out.contains(" --detach --accept '<that test command>'"),
        "{out}"
    );
    assert!(
        out.contains("When it is right: git merge --no-edit "),
        "{out}"
    );
    assert!(!out.contains("Accepted"), "{out}");
    assert_eq!(
        std::fs::read_to_string(rec.path().join("in_relay")).unwrap(),
        "1"
    );

    let run_rec = e.latest_run_json();
    assert_eq!(run_rec["chain_from"], "picked");
    assert!(run_rec["accept"].is_null());
    assert_eq!(run_rec["unchecked"], true);
    assert_eq!(run_rec["not_checked"], true);
    assert_eq!(run_rec["accepted"], false);
    assert_eq!(run_rec["stages"][0]["accepted"], false);
    assert_eq!(run_rec["stages"][0]["not_checked"], true);

    let id = find_id(&out);
    let (lcode, lout, lerr) = e.run(&["relay-log", id]);
    assert_eq!(lcode, 0, "{lerr}");
    assert!(lout.contains("(not checked)"), "{lout}");
    assert!(lout.contains("accept   (none)"), "{lout}");
    assert!(lout.contains("acceptance: not checked"), "{lout}");

    let (scode, sout, serr) = e.run(&["relay-status", id]);
    assert_eq!(scode, 0, "{serr}");
    assert!(sout.contains("doing    finished, not checked"), "{sout}");
}

#[test]
fn bare_call_with_no_agents_exits_2() {
    let e = Env::new();
    let (code, _out, err) = e.run(&["relay", "fix the failing test"]);
    assert_eq!(code, 2, "{err}");
    assert!(
        err.contains(
            "relay: none of the agents it can start is on PATH (agy, cursor-agent, grok, claude). Install one, sign in to it, and run the same command again."
        ),
        "{err}"
    );
}

#[test]
fn bare_call_refuses_review_and_accept_host_without_accept() {
    let e = Env::new();
    let (code, _out, err) = e.run(&["relay", "fix the bug", "--review", "agy"]);
    assert_eq!(code, 2, "{err}");
    assert!(
        err.contains(
            "relay: --review needs --accept '<command>' (a review follows a passed check)"
        ),
        "{err}"
    );
    let (code, _out, err) = e.run(&["relay", "fix the bug", "--accept-host", "host:/repo"]);
    assert_eq!(code, 2, "{err}");
    assert!(
        err.contains(
            "relay: --accept-host needs --accept '<command>' (the command to run on that host)"
        ),
        "{err}"
    );
}

#[test]
fn bare_call_input_guards_nested_env_and_cjk() {
    let e = Env::new();
    e.stand_in("agy", "echo fixed > state.txt");
    std::fs::write(e.repo.path().join("task.md"), "do the thing").unwrap();

    // No task with empty stdin (immediate EOF).
    let (code, _out, err) = e.run(&["relay"]);
    assert_eq!(code, 2, "{err}");
    assert!(
        err.contains(
            "relay: no task given. Type: pipishrimp relay \"<task>\"   or: pipishrimp relay - < task.md"
        ),
        "{err}"
    );

    // File name guard.
    let (code, _out, err) = e.run(&["relay", "task.md"]);
    assert_eq!(code, 2, "{err}");
    assert!(
        err.contains(
            "relay: \"task.md\" is a file name, not a task. Type: pipishrimp relay - < task.md"
        ),
        "{err}"
    );

    // Subcommand guess guards.
    for (word, expected) in [
        ("status", "pipishrimp relay-status"),
        ("wait", "pipishrimp relay-wait"),
        ("stop", "pipishrimp relay-stop"),
        ("log", "pipishrimp relay-log"),
        ("clean", "pipishrimp relay-clean"),
    ] {
        let (code, _out, err) = e.run(&["relay", word]);
        assert_eq!(code, 2, "{word}: {err}");
        assert!(
            err.contains(&format!("relay: did you mean: {expected}")),
            "{word}: {err}"
        );
    }

    // One-word ASCII guard.
    let (code, _out, err) = e.run(&["relay", "fix"]);
    assert_eq!(code, 2, "{err}");
    assert!(
        err.contains("relay: \"fix\" is one word. Say what to change and where."),
        "{err}"
    );

    // Nested bare call refused; explicit --chain and --accept allowed.
    let nested = e
        .cmd(&["relay", "fix the bug"])
        .env("PIPISHRIMP_IN_RELAY", "1")
        .output()
        .unwrap();
    assert_eq!(nested.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&nested.stderr).contains(
            "relay: you are already working inside a relay run. Do the task yourself in this directory."
        )
    );
    let nested_explicit = e
        .cmd(&[
            "relay",
            "fix the bug",
            "--chain",
            "agy",
            "--accept",
            "grep -q fixed state.txt",
        ])
        .env("PIPISHRIMP_IN_RELAY", "1")
        .output()
        .unwrap();
    assert_eq!(
        nested_explicit.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&nested_explicit.stdout)
    );

    // CJK task with no whitespace works on a bare call.
    let (code, out, err) = e.run(&["relay", "修复测试", "--foreground"]);
    assert_eq!(code, 3, "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains("Finished, NOT CHECKED:"), "{out}");

    // Prompt arg ignores piped stdin.
    let mut child = e
        .cmd(&["relay", "fix the bug", "--foreground"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().unwrap();
        stdin.write_all(b"SHOULD_NOT_BE_USED").unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(e.latest_run_json()["task"], "fix the bug");
}

#[test]
fn relay_help_and_top_level_examples_show_bare_start() {
    let e = Env::new();
    let (code, out, err) = e.run(&["relay", "--help"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.starts_with(
            "Start:   pipishrimp relay \"<task>\"      long task: pipishrimp relay - < task.md\n\
             Then:    pipishrimp relay-wait <id>     until it prints a result\n\
             Better:  add --accept '<command that passes only when the task is done>'\n\
             Note:    exit 0 of a detached start means \"started\", not finished (use relay-wait for the verdict)"
        ),
        "{out}"
    );

    let (code, out, err) = e.run(&["--help"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("pipishrimp relay \"<task>\"      long task: pipishrimp relay - < task.md"),
        "{out}"
    );
}

#[test]
fn resume_unchecked_without_and_with_accept() {
    let e = Env::new();
    e.stand_in("agy", "echo fixed > state.txt");

    let (code, out, err) = e.run(&["relay", "fix state.txt", "--foreground"]);
    assert_eq!(code, 3, "stdout:\n{out}\nstderr:\n{err}");
    let id = find_id(&out).to_string();

    // Resume without --accept stays unchecked and copies chain_from: "picked".
    let (code2, out2, err2) = e.run(&["relay", "--resume", &id]);
    assert_eq!(code2, 3, "stdout:\n{out2}\nstderr:\n{err2}");
    let rec2 = e.latest_run_json();
    assert_eq!(rec2["chain_from"], "picked");
    assert_eq!(rec2["unchecked"], true);
    assert_eq!(rec2["not_checked"], true);
    assert!(rec2["accept"].is_null());

    // Resume with --accept becomes a checked run. The check already passes on the carried-over
    // work and never ran without it, so the verdict says so.
    let (code3, out3, err3) = e.run(&[
        "relay",
        "--resume",
        &id,
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code3, 0, "stdout:\n{out3}\nstderr:\n{err3}");
    assert!(
        out3.contains("Accepted, but check these first:")
            && out3.contains("was never run without the change"),
        "{out3}"
    );
    let rec3 = e.latest_run_json();
    assert_eq!(rec3["accepted"], true);
    assert_eq!(rec3["accept"], "grep -q fixed state.txt");
    assert!(rec3.get("unchecked").is_none());
}

#[test]
fn bare_call_exits_1_when_no_file_changed_or_agent_cut_off() {
    let e = Env::new();
    e.stand_in("agy", "echo 'nothing changed'");
    let (code, out, err) = e.run(&["relay", "fix state.txt", "--foreground"]);
    assert_eq!(code, 1, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        out.contains("No agent changed a file, so there is nothing to review."),
        "{out}"
    );
    assert!(
        out.contains("Continue:  pipishrimp relay --resume "),
        "{out}"
    );

    e.stand_in("agy", "echo wip > state.txt; exit 1");
    let (code2, out2, err2) = e.run(&["relay", "fix state.txt", "--foreground"]);
    assert_eq!(code2, 1, "stdout:\n{out2}\nstderr:\n{err2}");
    assert!(
        out2.contains("Not finished: agy exit 1. Its work is on relay/"),
        "{out2}"
    );
    assert!(out2.contains(", not checked."), "{out2}");
    assert!(
        out2.contains("Continue:  pipishrimp relay --resume "),
        "{out2}"
    );
}

#[test]
fn detached_start_duplicate_guard_wait_and_output_log() {
    let e = Env::new();
    let ctrl = tempfile::tempdir().unwrap();
    let release = ctrl.path().join("release");
    e.stand_in(
        "agy",
        &format!(
            "while [ ! -f '{}' ]; do sleep 0.1; done; echo fixed > state.txt; echo 'done detached'",
            release.display()
        ),
    );

    let (code, out, err) = e.run(&["relay", "fix state.txt detached"]);
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    let id = find_id(&out).to_string();
    assert!(
        out.contains(&format!(
            "Started: {id} is still running and goes on when this command ends. Do not start it again."
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "Wait:  pipishrimp relay-wait {id}     (returns within 100 s; repeat until it prints a result)"
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!("Stop:  pipishrimp relay-stop {id}")),
        "{out}"
    );

    let run_dir = e.data.path().join("relay-runs").join(&id);
    let output_log = run_dir.join("output.log");
    assert!(output_log.is_file(), "output.log missing");
    assert_eq!(
        std::fs::metadata(&output_log).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(e.latest_run_json()["detached"], true);

    // Same bare task twice exits 2 with wait and stop commands.
    let (dcode, _dout, derr) = e.run(&["relay", "fix state.txt detached"]);
    assert_eq!(dcode, 2, "{derr}");
    assert!(
        derr.contains(&format!(
            "relay: this task is already running as {id}. Wait: pipishrimp relay-wait {id}   Stop it first to start again: pipishrimp relay-stop {id}"
        )),
        "{derr}"
    );

    // relay-wait without RUN picks the single running relay and returns 4 at --max 1.
    let (wcode, wout, werr) = e.run(&["relay-wait", "--max", "1"]);
    assert_eq!(wcode, 4, "stdout:\n{wout}\nstderr:\n{werr}");
    assert!(
        wout.contains(&format!(
            "Still running. Run again: pipishrimp relay-wait {id}"
        )),
        "{wout}"
    );

    // Release the agent and wait for completion.
    std::fs::write(&release, "go").unwrap();
    let (fcode, fout, ferr) = e.run(&["relay-wait", &id, "--max", "30"]);
    assert_eq!(fcode, 3, "stdout:\n{fout}\nstderr:\n{ferr}");
    assert!(fout.contains("Finished, NOT CHECKED:"), "{fout}");
    assert!(fout.contains("done detached"), "{fout}");

    // relay-wait with no running relay exits 2 naming the newest run.
    let (ncode, _nout, nerr) = e.run(&["relay-wait"]);
    assert_eq!(ncode, 2, "{nerr}");
    assert!(
        nerr.contains(&format!(
            "relay-wait: no relay is running for this repository; the newest is {id} (not checked). Name a run."
        )),
        "{nerr}"
    );
}

#[test]
fn detached_stop_and_stdin_pipe() {
    let e = Env::new();
    let ctrl = tempfile::tempdir().unwrap();
    let release = ctrl.path().join("release");
    e.stand_in(
        "agy",
        &format!(
            "while [ ! -f '{}' ]; do sleep 0.1; done; echo fixed > state.txt",
            release.display()
        ),
    );

    // Start via stdin `-` so the parent forwards the task over a pipe.
    let mut child = e
        .cmd(&["relay", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"fix state.txt from stdin")
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let id = find_id(&stdout).to_string();
    assert_eq!(e.latest_run_json()["task"], "fix state.txt from stdin");

    let (scode, sout, serr) = e.run(&["relay-stop", &id]);
    assert_eq!(scode, 0, "stdout:\n{sout}\nstderr:\n{serr}");
    assert!(
        sout.contains(&format!("Stopped {id}. Its work is kept on relay/")),
        "{sout}"
    );
    assert!(
        sout.contains(&format!(
            "Continue:  pipishrimp relay --resume {id} --detach"
        )),
        "{sout}"
    );

    // Calling stop again reports it has already ended.
    let (scode2, sout2, serr2) = e.run(&["relay-stop", &id]);
    assert_eq!(scode2, 0, "stdout:\n{sout2}\nstderr:\n{serr2}");
    assert!(
        sout2.contains(&format!(
            "{id} has already ended (interrupted); nothing to stop."
        )),
        "{sout2}"
    );
    std::fs::write(&release, "go").unwrap();
}

#[test]
fn two_simultaneous_bare_starts_run_one_agent() {
    let e = Env::new();
    let ctrl = tempfile::tempdir().unwrap();
    let started_file = ctrl.path().join("started");
    let release = ctrl.path().join("release");
    e.stand_in(
        "agy",
        &format!(
            "printf 'x\\n' >> '{}'; while [ ! -f '{}' ]; do sleep 0.1; done; echo fixed > state.txt",
            started_file.display(),
            release.display()
        ),
    );

    let spawn = || {
        e.cmd(&["relay", "fix state.txt together"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let c1 = spawn();
    let c2 = spawn();
    let results: Vec<(i32, String, String)> = [c1, c2]
        .into_iter()
        .map(|c| {
            let out = c.wait_with_output().unwrap();
            (
                out.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        })
        .collect();
    let started: Vec<_> = results.iter().filter(|(code, _, _)| *code == 0).collect();
    let refused: Vec<_> = results.iter().filter(|(code, _, _)| *code == 2).collect();
    assert_eq!(started.len(), 1, "results: {results:?}");
    assert_eq!(refused.len(), 1, "results: {results:?}");

    let id = find_id(&started[0].1).to_string();
    assert!(
        refused[0]
            .2
            .contains(&format!("relay: this task is already running as {id}.")),
        "refused stderr:\n{}",
        refused[0].2
    );

    std::fs::write(&release, "go").unwrap();
    let (wcode, wout, werr) = e.run(&["relay-wait", &id, "--max", "30"]);
    assert_eq!(wcode, 3, "stdout:\n{wout}\nstderr:\n{werr}");
    assert_eq!(
        std::fs::read_to_string(&started_file)
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn work_not_taken_reports_not_finished_and_worktree() {
    let e = Env::new();
    e.stand_in(
        "agy",
        "echo fixed > state.txt; git checkout -q --orphan elsewhere; git add -A; git commit -q -m elsewhere",
    );

    let (code, out, err) = e.run(&["relay", "fix state.txt", "--foreground"]);
    assert_eq!(code, 1, "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains("but its work is not on relay/"), "{out}");
    assert!(out.contains("Look in the worktree: "), "{out}");
    assert!(!out.contains("No agent changed a file"), "{out}");
    assert!(!out.contains("Its work is on"), "{out}");
}

#[test]
fn submodule_only_edit_reports_nothing_on_branch() {
    let e = Env::new();
    let head = String::from_utf8(
        Command::new("git")
            .current_dir(e.repo.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let link = format!("160000,{},sub", head.trim());
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .current_dir(e.repo.path())
            .env("HOME", e.home.path())
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["update-index", "--add", "--cacheinfo", &link]);
    git(&["commit", "-q", "-m", "add submodule"]);

    e.stand_in("agy", "echo inner > sub/file.txt");

    let (code, out, err) = e.run(&["relay", "update submodule file", "--foreground"]);
    assert_eq!(code, 1, "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains("Nothing is on relay/"), "{out}");
    assert!(out.contains("(a submodule or nested repository)"), "{out}");
    assert!(!out.contains("No agent changed a file"), "{out}");
    assert!(!out.contains("acceptance command"), "{out}");
}

#[test]
fn two_signed_out_agents_name_untried_installed_agent() {
    let e = Env::new();
    let rec = tempfile::tempdir().unwrap();
    let claude_ran = rec.path().join("claude_ran");
    e.stand_in("agy", "echo 'Error: not logged in' >&2; exit 1");
    e.stand_in("cursor-agent", "echo 'Error: not logged in' >&2; exit 1");
    e.stand_in(
        "claude",
        &format!("touch '{}'; exit 0", claude_ran.display()),
    );

    let (code, out, err) = e.run(&["relay", "fix state.txt", "--foreground"]);
    assert_eq!(code, 1, "stdout:\n{out}\nstderr:\n{err}");
    let id = find_id(&out);
    assert!(
        out.contains(&format!(
            "Not tried: claude is installed too. Go on with it: pipishrimp relay --resume {id} --detach --chain claude"
        )),
        "{out}"
    );
    assert!(!claude_ran.exists(), "claude should not have been tried");

    let run_rec = e.latest_run_json();
    let stages = run_rec["stages"].as_array().unwrap();
    assert_eq!(stages.len(), 2, "{run_rec}");
    assert_eq!(stages[0]["needs_sign_in"], true, "{run_rec}");
    assert_eq!(stages[1]["needs_sign_in"], true, "{run_rec}");
}

#[test]
fn from_unchecked_carries_across_resumes() {
    let e = Env::new();

    // Run A: no --accept, leaves a change and exits 3.
    e.stand_in("agy", "echo fixed > state.txt");
    let (code_a, out_a, err_a) = e.run(&["relay", "fix state.txt", "--foreground"]);
    assert_eq!(code_a, 3, "stdout:\n{out_a}\nstderr:\n{err_a}");
    let id_a = find_id(&out_a).to_string();

    // Run B: resumes A with --accept; check already passes on carried-over work, agent exits 1.
    e.stand_in("agy", "exit 1");
    let (code_b, out_b, err_b) = e.run(&[
        "relay",
        "--resume",
        &id_a,
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code_b, 1, "stdout:\n{out_b}\nstderr:\n{err_b}");
    let rec_b = e.latest_run_json();
    assert_eq!(rec_b["from_unchecked"], true, "{rec_b}");
    let id_b = find_id(&out_b).to_string();

    // Run C: resumes B with --accept; agent ends normally, caution must still appear.
    e.stand_in("agy", "exit 0");
    let (code_c, out_c, err_c) = e.run(&[
        "relay",
        "--resume",
        &id_b,
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code_c, 0, "stdout:\n{out_c}\nstderr:\n{err_c}");
    assert!(
        out_c.contains("Accepted, but check these first:")
            && out_c.contains("was never run without the change"),
        "{out_c}"
    );
    let rec_c = e.latest_run_json();
    assert_eq!(rec_c["from_unchecked"], true, "{rec_c}");
    assert_eq!(rec_c["accepted"], true, "{rec_c}");
}

#[test]
fn unchecked_left_aside_last_stage_exits_1_as_not_finished() {
    let e = Env::new();
    e.stand_in("agy", "echo first > state.txt; exit 1");
    e.stand_in(
        "cursor-agent",
        "git checkout -q -b other HEAD~1; echo second > other.txt; git add other.txt; git commit -q -m other",
    );

    let (code, out, err) = e.run(&["relay", "fix state.txt", "--foreground"]);
    assert_eq!(code, 1, "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains("Not finished: "), "{out}");
    assert!(
        out.contains("git log -p ") && out.contains("..other"),
        "{out}"
    );
    assert!(
        out.contains("Review:  git diff ") && out.contains("(what the stages before it left)"),
        "{out}"
    );
    assert!(!out.contains("Finished, NOT CHECKED:"), "{out}");
}

#[test]
fn followup_on_accepted_run_carries_work_prompt_and_caution() {
    let e = Env::new();
    let rec = tempfile::tempdir().unwrap();
    let prompt_file = rec.path().join("prompt.txt");
    let seen_file = rec.path().join("seen.txt");
    e.stand_in("agy", "echo fixed > state.txt");

    let (code1, out1, err1) = e.run(&[
        "relay",
        "fix state.txt to say fixed",
        "--chain",
        "agy",
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code1, 0, "stdout:\n{out1}\nstderr:\n{err1}");
    let id1 = find_id(&out1).to_string();
    assert!(
        out1.contains(&format!(
            "Change it:  pipishrimp relay --resume {id1} \"<what is still wrong>\""
        )),
        "{out1}"
    );

    // Plain --resume without a text still refuses an accepted run and teaches the follow-up.
    let (rcode, rout, rerr) = e.run(&["relay", "--resume", &id1]);
    assert_eq!(rcode, 2, "stdout:\n{rout}\nstderr:\n{rerr}");
    assert!(
        rout.contains(&format!(
            "To change it further: pipishrimp relay --resume {id1} \"<what to change>\""
        )),
        "{rout}"
    );

    // Empty follow-up text is refused with exit 2.
    let (ecode, eout, eerr) = e.run(&["relay", "--resume", &id1, "   "]);
    assert_eq!(ecode, 2, "stdout:\n{eout}\nstderr:\n{eerr}");
    assert!(eerr.contains("the task is empty"), "{eerr}");

    // Single-word follow-up is allowed; file-name and subcommand guards still apply.
    let (scode, _sout, serr) = e.run(&["relay", "--resume", &id1, "status"]);
    assert_eq!(scode, 2, "{serr}");
    assert!(serr.contains("pipishrimp relay-status"), "{serr}");

    // Follow-up runs an agent even though --accept already passes on the carried-over work.
    e.stand_in(
        "agy",
        &format!(
            "printf '%s' \"$2\" > '{}'; cat state.txt > '{}'; echo accents > extra.txt",
            prompt_file.display(),
            seen_file.display()
        ),
    );
    let (code2, out2, err2) = e.run(&[
        "relay",
        "--resume",
        &id1,
        "accented letters get lost",
        "--foreground",
    ]);
    assert_eq!(code2, 0, "stdout:\n{out2}\nstderr:\n{err2}");
    let id2 = find_id(&out2).to_string();
    assert!(!out2.contains("Accepted without another agent"), "{out2}");
    assert!(out2.contains("Accepted, but check these first:"), "{out2}");
    assert!(
        out2.contains("already passed on the carried-over work"),
        "{out2}"
    );
    assert!(
        out2.contains(&format!(
            "Change it:  pipishrimp relay --resume {id2} \"<what is still wrong>\""
        )),
        "{out2}"
    );
    assert_eq!(std::fs::read_to_string(&seen_file).unwrap().trim(), "fixed");
    let prompt2 = std::fs::read_to_string(&prompt_file).unwrap();
    assert!(prompt2.contains("fix state.txt to say fixed"), "{prompt2}");
    assert!(
        prompt2
            .contains("## Asked for after looking at the work so far\naccented letters get lost"),
        "{prompt2}"
    );
    let rec2 = e.latest_run_json();
    assert_eq!(
        rec2["task"],
        "fix state.txt to say fixed\n\n## Asked for after looking at the work so far\naccented letters get lost"
    );

    // A second follow-up via stdin `-` keeps all prior sections.
    let mut child = e
        .cmd(&["relay", "--resume", &id2, "-", "--foreground"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"keep newlines too\n")
            .unwrap();
    }
    let out3 = child.wait_with_output().unwrap();
    assert_eq!(
        out3.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out3.stdout),
        String::from_utf8_lossy(&out3.stderr)
    );
    let prompt3 = std::fs::read_to_string(&prompt_file).unwrap();
    assert!(prompt3.contains("fix state.txt to say fixed"), "{prompt3}");
    assert!(prompt3.contains("accented letters get lost"), "{prompt3}");
    assert!(prompt3.contains("keep newlines too"), "{prompt3}");
    assert_eq!(
        e.latest_run_json()["task"],
        "fix state.txt to say fixed\n\n## Asked for after looking at the work so far\naccented letters get lost\n\n## Asked for after looking at the work so far\nkeep newlines too"
    );
}

#[test]
fn followup_on_not_checked_run_keeps_work_and_both_texts() {
    let e = Env::new();
    let rec = tempfile::tempdir().unwrap();
    let prompt_file = rec.path().join("prompt.txt");
    e.stand_in("agy", "echo fixed > state.txt");

    let (code1, out1, err1) = e.run(&["relay", "fix state.txt", "--foreground"]);
    assert_eq!(code1, 3, "stdout:\n{out1}\nstderr:\n{err1}");
    let id1 = find_id(&out1).to_string();
    assert!(
        out1.contains(&format!(
            "Change it:  pipishrimp relay --resume {id1} \"<what is still wrong>\""
        )),
        "{out1}"
    );

    e.stand_in(
        "agy",
        &format!(
            "printf '%s' \"$2\" > '{}'; grep -q fixed state.txt && echo more >> state.txt",
            prompt_file.display()
        ),
    );
    let (code2, out2, err2) = e.run(&[
        "relay",
        "--resume",
        &id1,
        "add more to state.txt",
        "--foreground",
    ]);
    assert_eq!(code2, 3, "stdout:\n{out2}\nstderr:\n{err2}");
    let id2 = find_id(&out2).to_string();
    assert!(
        out2.contains(&format!(
            "Change it:  pipishrimp relay --resume {id2} \"<what is still wrong>\""
        )),
        "{out2}"
    );
    let prompt = std::fs::read_to_string(&prompt_file).unwrap();
    assert!(prompt.contains("fix state.txt"), "{prompt}");
    assert!(
        prompt.contains("## Asked for after looking at the work so far\nadd more to state.txt"),
        "{prompt}"
    );
    assert_eq!(e.latest_run_json()["unchecked"], true);
}

#[test]
fn followup_with_no_file_change_is_not_accepted_when_check_already_passes() {
    let e = Env::new();
    e.stand_in("agy", "echo fixed > state.txt");
    let (code1, out1, err1) = e.run(&[
        "relay",
        "fix state.txt",
        "--chain",
        "agy",
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code1, 0, "stdout:\n{out1}\nstderr:\n{err1}");
    let id1 = find_id(&out1).to_string();

    // Agent exits 0 without changing any file since the follow-up.
    e.stand_in("agy", "echo 'nothing to do'");
    let (code2, out2, err2) = e.run(&[
        "relay",
        "--resume",
        &id1,
        "accented letters get lost",
        "--foreground",
    ]);
    assert_eq!(code2, 1, "stdout:\n{out2}\nstderr:\n{err2}");
    assert!(out2.contains("Not finished:"), "{out2}");
    assert!(
        out2.contains("it also passed on the carried-over work"),
        "{out2}"
    );
    let rec2 = e.latest_run_json();
    assert_eq!(rec2["accepted"], false, "{rec2}");
    assert!(rec2["unproven"].is_object(), "{rec2}");
}

#[test]
fn followup_without_branch_exits_2_telling_to_start_new_relay() {
    let e = Env::new();
    e.stand_in("agy", "echo fixed > state.txt");
    let (code1, out1, err1) = e.run(&[
        "relay",
        "fix state.txt",
        "--chain",
        "agy",
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code1, 0, "stdout:\n{out1}\nstderr:\n{err1}");
    let id1 = find_id(&out1).to_string();
    let branch = e.latest_run_json()["branch"].as_str().unwrap().to_string();

    let status = Command::new("git")
        .current_dir(e.repo.path())
        .env("HOME", e.home.path())
        .args(["branch", "-D", &branch])
        .status()
        .unwrap();
    assert!(status.success());

    let (code2, out2, err2) = e.run(&["relay", "--resume", &id1, "more work", "--foreground"]);
    assert_eq!(code2, 2, "stdout:\n{out2}\nstderr:\n{err2}");
    assert!(out2.contains("no longer exists"), "{out2}");
    assert!(out2.contains("merged or removed"), "{out2}");
    assert!(
        out2.contains("start a new relay with the whole task"),
        "{out2}"
    );
}

#[test]
fn picked_chain_with_accept_gets_one_repair_round_and_typed_chain_gets_none() {
    let e = Env::new();
    let agent = "if grep -q attempt1 state.txt; then echo fixed > state.txt; else echo attempt1 > state.txt; fi";
    e.stand_in("agy", agent);

    // Picked chain + --accept without --repair defaults to repair = 1.
    let (code1, out1, err1) = e.run(&[
        "relay",
        "fix state.txt",
        "--accept",
        "grep -q fixed state.txt",
        "--foreground",
    ]);
    assert_eq!(code1, 0, "stdout:\n{out1}\nstderr:\n{err1}");
    assert!(out1.contains("repair 1/1"), "{out1}");
    let rec1 = e.latest_run_json();
    assert_eq!(rec1["chain_from"], "picked");
    assert_eq!(rec1["repair"], 1);
    assert_eq!(rec1["stages"].as_array().unwrap().len(), 2);
    assert_eq!(rec1["stages"][1]["repair"], 1);

    // --repair 0 turns it off for a picked chain.
    let (code2, out2, err2) = e.run(&[
        "relay",
        "fix state.txt",
        "--accept",
        "grep -q fixed state.txt",
        "--repair",
        "0",
        "--foreground",
    ]);
    assert_eq!(code2, 1, "stdout:\n{out2}\nstderr:\n{err2}");
    let rec2 = e.latest_run_json();
    assert_eq!(rec2["repair"], 0);
    assert_eq!(rec2["stages"].as_array().unwrap().len(), 1);
    assert!(
        out2.contains(&format!(
            "Change it:  pipishrimp relay --resume {} \"<what is still wrong>\"",
            find_id(&out2)
        )),
        "{out2}"
    );

    // Typed --chain keeps repair = 0.
    let (code3, out3, err3) = e.run(&[
        "relay",
        "fix state.txt",
        "--chain",
        "agy",
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code3, 1, "stdout:\n{out3}\nstderr:\n{err3}");
    let rec3 = e.latest_run_json();
    assert_eq!(rec3["chain_from"], "typed");
    assert_eq!(rec3["repair"], 0);
    assert_eq!(rec3["stages"].as_array().unwrap().len(), 1);
}

#[test]
fn relay_clean_takes_lineage_respecting_dirty_and_refused_named_run() {
    let e = Env::new();
    e.stand_in("agy", "echo fixed > state.txt");
    let (code1, out1, err1) = e.run(&[
        "relay",
        "fix state.txt",
        "--chain",
        "agy",
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code1, 0, "stdout:\n{out1}\nstderr:\n{err1}");
    let id1 = find_id(&out1).to_string();
    let rec1 = e.latest_run_json();
    let wt1 = std::path::PathBuf::from(rec1["worktree"].as_str().unwrap());

    e.stand_in("agy", "echo more > extra.txt");
    let (code2, out2, err2) = e.run(&["relay", "--resume", &id1, "add extra.txt", "--foreground"]);
    assert_eq!(code2, 0, "stdout:\n{out2}\nstderr:\n{err2}");
    let id2 = find_id(&out2).to_string();
    let rec2 = e.latest_run_json();
    let wt2 = std::path::PathBuf::from(rec2["worktree"].as_str().unwrap());
    let branch2 = rec2["branch"].as_str().unwrap().to_string();

    let status = Command::new("git")
        .current_dir(e.repo.path())
        .env("HOME", e.home.path())
        .args(["merge", "--no-edit", &branch2])
        .status()
        .unwrap();
    assert!(status.success());

    // Preview lists both runs and leaves both worktrees on disk.
    let (pcode, pout, perr) = e.run(&["relay-clean", &id2]);
    assert_eq!(pcode, 0, "stdout:\n{pout}\nstderr:\n{perr}");
    assert!(pout.contains(&id2) && pout.contains(&id1), "{pout}");
    assert!(wt1.exists() && wt2.exists());

    // With --yes, both worktrees are removed.
    let (ccode, cout, cerr) = e.run(&["relay-clean", &id2, "--yes"]);
    assert_eq!(ccode, 0, "stdout:\n{cout}\nstderr:\n{cerr}");
    assert!(!wt1.exists() && !wt2.exists(), "{cout}");

    // Dirty ancestor is kept with reason while child is cleaned; refused named run touches nothing.
    e.stand_in("agy", "echo again > state.txt");
    let (code3, out3, err3) = e.run(&["relay", "third task", "--foreground"]);
    assert_eq!(code3, 3, "stdout:\n{out3}\nstderr:\n{err3}");
    let id3 = find_id(&out3).to_string();
    let wt3 = std::path::PathBuf::from(e.latest_run_json()["worktree"].as_str().unwrap());

    e.stand_in("agy", "echo fourth > fourth.txt");
    let (code4, out4, err4) = e.run(&["relay", "--resume", &id3, "add fourth.txt", "--foreground"]);
    assert_eq!(code4, 3, "stdout:\n{out4}\nstderr:\n{err4}");
    let id4 = find_id(&out4).to_string();
    let wt4 = std::path::PathBuf::from(e.latest_run_json()["worktree"].as_str().unwrap());

    std::fs::write(wt3.join("dirty.txt"), "keep me\n").unwrap();

    // Mark id4 as unfinished without a pid so relay-clean refuses it.
    let run4_path = e.data.path().join("relay-runs").join(&id4).join("run.json");
    let mut run4: Value =
        serde_json::from_str(&std::fs::read_to_string(&run4_path).unwrap()).unwrap();
    run4["finished"] = Value::Bool(false);
    run4.as_object_mut().unwrap().remove("pid");
    std::fs::write(&run4_path, run4.to_string()).unwrap();

    let (fcode, fout, ferr) = e.run(&["relay-clean", &id4, "--yes"]);
    assert_eq!(fcode, 1, "stdout:\n{fout}\nstderr:\n{ferr}");
    assert!(
        wt3.exists() && wt4.exists(),
        "refused named run must touch nothing"
    );

    // Once id4 is finished again, id4 is cleaned and dirty id3 is kept with the reason.
    run4["finished"] = Value::Bool(true);
    std::fs::write(&run4_path, run4.to_string()).unwrap();
    let (gcode, gout, gerr) = e.run(&["relay-clean", &id4, "--yes"]);
    assert_eq!(gcode, 0, "stdout:\n{gout}\nstderr:\n{gerr}");
    assert!(!wt4.exists(), "{gout}");
    assert!(
        wt3.exists() && gout.contains("uncommitted changes"),
        "{gout}"
    );
}
