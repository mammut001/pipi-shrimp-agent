//! Black-box tests for bare `pipishrimp relay "<task>"` calls using the real binary
//! and stand-in shell scripts as agents.

#![cfg(unix)]

use pipishrimp_core::external::KNOWN;
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

struct Env {
    bin: tempfile::TempDir,
    home: tempfile::TempDir,
    tmp: tempfile::TempDir,
    cfg: tempfile::TempDir,
    data: tempfile::TempDir,
    repo: tempfile::TempDir,
}

/// The commands of `/usr/bin` and `/bin` without any coding agent, so that an agent installed there
/// is never started by a test.
fn system_bin() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("system-bin");
        std::fs::create_dir_all(&dir).unwrap();
        for from in ["/usr/bin", "/bin"] {
            for entry in std::fs::read_dir(from).unwrap().flatten() {
                let name = entry.file_name();
                if KNOWN.iter().any(|a| name == a.binary) {
                    continue;
                }
                match std::os::unix::fs::symlink(entry.path(), dir.join(&name)) {
                    Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                        panic!("link {name:?}: {e}")
                    }
                    _ => {}
                }
            }
        }
        dir
    })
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
                format!("{}:{}", self.bin.path().display(), system_bin().display()),
            )
            .env("HOME", self.home.path())
            .env("TMPDIR", self.tmp.path())
            .env("PIPISHRIMP_CONFIG_DIR", self.cfg.path())
            .env("PIPI_SHRIMP_DATA_DIR", self.data.path())
            .env_remove("PIPISHRIMP_IN_RELAY")
            .env_remove("CODEX_API_KEY")
            .env_remove("CODEX_HOME")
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
            "if [ \"$1\" = models ]; then exit 0; fi\necho fixed > state.txt; printf '%s' \"$PIPISHRIMP_IN_RELAY\" > {}/in_relay; echo 'done making fix'",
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
            "relay: none of the agents it can start is on PATH (agy, cursor-agent, grok, codex, claude). Install one, sign in to it, and run the same command again."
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
    e.stand_in(
        "agy",
        "if [ \"$1\" = models ]; then exit 0; fi; echo fixed > state.txt",
    );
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
    e.stand_in(
        "agy",
        "if [ \"$1\" = models ]; then exit 0; fi; echo fixed > state.txt",
    );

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
        out.contains("Ask again, more exactly:  pipishrimp relay --resume "),
        "{out}"
    );

    e.stand_in(
        "agy",
        "if [ \"$1\" = models ]; then exit 0; fi; echo wip > state.txt; exit 1",
    );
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
            "if [ \"$1\" = models ]; then exit 0; fi\nwhile [ ! -f '{}' ]; do sleep 0.1; done; echo fixed > state.txt; echo 'done detached'",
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

    // relay-wait with no running relay shows the newest ended run from the last 24 hours.
    let (ncode, nout, nerr) = e.run(&["relay-wait"]);
    assert_eq!(ncode, 3, "stdout:\n{nout}\nstderr:\n{nerr}");
    assert!(
        nout.starts_with(&format!(
            "no relay is running here now; this is the newest one, {id}:\n"
        )),
        "{nout}"
    );
    assert!(nout.contains("Finished, NOT CHECKED:"), "{nout}");
    assert!(nout.contains("done detached"), "{nout}");
}

#[test]
fn detached_stop_and_stdin_pipe() {
    let e = Env::new();
    let ctrl = tempfile::tempdir().unwrap();
    let release = ctrl.path().join("release");
    e.stand_in(
        "agy",
        &format!(
            "if [ \"$1\" = models ]; then exit 0; fi\nwhile [ ! -f '{}' ]; do sleep 0.1; done; echo fixed > state.txt",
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
        sout.contains(&format!("Stopped {id}. It had changed nothing yet.")),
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
            "if [ \"$1\" = models ]; then exit 0; fi\nprintf 'x\\n' >> '{}'; while [ ! -f '{}' ]; do sleep 0.1; done; echo fixed > state.txt",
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
        "if [ \"$1\" = models ]; then exit 0; fi; echo fixed > state.txt; git checkout -q --orphan elsewhere; git add -A; git commit -q -m elsewhere",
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

    e.stand_in(
        "agy",
        "if [ \"$1\" = models ]; then exit 0; fi; echo inner > sub/file.txt",
    );

    let (code, out, err) = e.run(&["relay", "update submodule file", "--foreground"]);
    assert_eq!(code, 1, "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains("Nothing is on relay/"), "{out}");
    assert!(out.contains("(a submodule or nested repository)"), "{out}");
    assert!(!out.contains("No agent changed a file"), "{out}");
    assert!(!out.contains("acceptance command"), "{out}");
}

#[test]
fn two_signed_out_agents_go_on_with_next_installed_agent() {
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
    assert!(
        out.contains(
            "note: agy and cursor-agent could not work; going on with claude (installed too)"
        ),
        "{out}"
    );
    assert!(!out.contains("Not tried:"), "{out}");
    assert!(claude_ran.exists(), "claude should have been tried");

    let run_rec = e.latest_run_json();
    assert_eq!(
        run_rec["chain"],
        serde_json::json!(["agy", "cursor-agent", "claude"]),
        "{run_rec}"
    );
    let stages = run_rec["stages"].as_array().unwrap();
    assert_eq!(stages.len(), 3, "{run_rec}");
    assert_eq!(stages[0]["needs_sign_in"], true, "{run_rec}");
    assert_eq!(stages[1]["needs_sign_in"], true, "{run_rec}");
}

#[test]
fn from_unchecked_carries_across_resumes() {
    let e = Env::new();

    // Run A: no --accept, leaves a change and exits 3.
    e.stand_in(
        "agy",
        "if [ \"$1\" = models ]; then exit 0; fi; echo fixed > state.txt",
    );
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
    e.stand_in(
        "agy",
        "if [ \"$1\" = models ]; then exit 0; fi; echo first > state.txt; exit 1",
    );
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
    assert!(!out1.contains("removes the earlier rounds"), "{out1}");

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
            "printf '%s' \"$2\" > '{}'; cat state.txt > '{}'; echo accents >> extra.txt",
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
    assert!(
        out2.contains(&format!(
            "After merging:  pipishrimp relay-clean {id2} --yes\n(that relay-clean also removes the earlier rounds)\n"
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
    e.stand_in(
        "agy",
        "if [ \"$1\" = models ]; then exit 0; fi; echo fixed > state.txt",
    );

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
    let rec1 = e.latest_run_json();
    let (branch, worktree) = (
        rec1["branch"].as_str().unwrap(),
        rec1["worktree"].as_str().unwrap(),
    );
    for args in [
        &["worktree", "remove", "--force", worktree][..],
        &["branch", "-D", branch],
    ] {
        let status = Command::new("git")
            .current_dir(e.repo.path())
            .env("HOME", e.home.path())
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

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
    let agent =
        "if [ \"$1\" = models ]; then exit 0; fi\nif grep -q attempt1 state.txt; then echo fixed > state.txt; else echo attempt1 > state.txt; fi";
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
    e.stand_in(
        "agy",
        "if [ \"$1\" = models ]; then exit 0; fi; echo again > state.txt",
    );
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

fn current_branch(repo: &std::path::Path) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .args(["symbolic-ref", "--short", "HEAD"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn broken_check_reports_before_agent_and_same_output_note() {
    let e = Env::new();
    let ctrl = tempfile::tempdir().unwrap();
    let count = ctrl.path().join("count");
    let count2 = ctrl.path().join("count2");

    // Same failure text apart from durations and trailing blanks.
    e.stand_in(
        "same-check",
        &format!(
            "n=$(cat '{0}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{0}'; printf 'failed in %s.03s   \\nModuleNotFoundError: No module named slug  \\n\\n' \"$n\" >&2; exit 1",
            count.display()
        ),
    );
    e.stand_in("agy", "echo first >> state.txt");
    e.stand_in("cursor-agent", "echo second >> state.txt");

    let (code, out, err) = e.run(&[
        "relay",
        "fix state.txt",
        "--chain",
        "agy,cursor-agent",
        "--accept",
        "same-check",
    ]);
    assert_eq!(code, 1, "stdout:\n{out}\nstderr:\n{err}");
    let check_line = "check:  fails now, as expected before the work; it says: ModuleNotFoundError: No module named slug";
    let same_note = "note: the check says the same as before any agent worked. Read the change to see which it is: the work misses something, or the check is wrong: ModuleNotFoundError: No module named slug";
    let check_pos = out.find(check_line).expect(&out);
    let stage1_pos = out.find("stage 1").expect(&out);
    assert!(check_pos < stage1_pos, "{out}");
    // Printed once, in the ending.
    assert_eq!(out.matches(same_note).count(), 1, "{out}");
    let end_pos = out.find("No stage passed").expect(&out);
    assert!(out[end_pos..].contains(same_note), "{out}");

    // A check that prints nothing gets the short line and never the "same" note.
    e.stand_in("quiet-check", "exit 1");
    let (qcode, qout, qerr) = e.run(&[
        "relay",
        "fix state.txt quietly",
        "--chain",
        "agy",
        "--accept",
        "quiet-check",
    ]);
    assert_eq!(qcode, 1, "stdout:\n{qout}\nstderr:\n{qerr}");
    assert!(
        qout.contains("check:  fails now, as expected before the work\n"),
        "{qout}"
    );
    assert!(
        !qout.contains("the check says the same as before"),
        "{qout}"
    );

    // Different output on the last check: no note at all.
    e.stand_in(
        "diff-last-check",
        &format!(
            "n=$(cat '{0}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{0}'; if [ \"$n\" -le 2 ]; then echo 'ModuleNotFoundError: No module named slug'; else echo 'AssertionError: almost'; fi; exit 1",
            count2.display()
        ),
    );
    let (dcode, dout, derr) = e.run(&[
        "relay",
        "fix state.txt diff last",
        "--chain",
        "agy,cursor-agent",
        "--accept",
        "diff-last-check",
    ]);
    assert_eq!(dcode, 1, "stdout:\n{dout}\nstderr:\n{derr}");
    assert!(dout.contains("No stage passed"), "{dout}");
    assert!(
        !dout.contains("the check says the same as before"),
        "{dout}"
    );

    // Changed failure counts do NOT count as the same output.
    let count3 = ctrl.path().join("count3");
    e.stand_in(
        "count-check",
        &format!(
            "n=$(cat '{0}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{0}'; printf '%s tests failed\\n' \"$n\" >&2; exit 1",
            count3.display()
        ),
    );
    let (ccode, cout, cerr) = e.run(&[
        "relay",
        "fix state.txt counts",
        "--chain",
        "agy",
        "--accept",
        "count-check",
    ]);
    assert_eq!(ccode, 1, "stdout:\n{cout}\nstderr:\n{cerr}");
    assert!(
        !cout.contains("the check says the same as before"),
        "{cout}"
    );
}

#[test]
fn an_ending_with_a_merge_line_says_what_to_do_when_it_conflicts() {
    let e = Env::new();
    e.stand_in("agy", "echo fixed > state.txt");
    for accept in [&["--accept", "grep -q fixed state.txt"][..], &[]] {
        let mut args = vec!["relay", "fix state.txt", "--chain", "agy", "--foreground"];
        args.extend(accept);
        let (_, out, err) = e.run(&args);
        assert!(
            out.contains("git merge --no-edit "),
            "stdout:\n{out}\nstderr:\n{err}"
        );
        let id = find_id(&out);
        assert!(
            out.contains(&format!(
                "If the merge conflicts:  git merge --abort, then: pipishrimp relay --resume {id} \"keep both changes\""
            )),
            "{out}"
        );
    }
}

#[test]
fn merge_target_notes_user_commit_uncommitted_and_switch() {
    let e = Env::new();
    let start_branch = current_branch(e.repo.path());
    let repo = e.repo.path().display().to_string();

    // While the agent runs, make a commit touching state.txt on the user's branch plus an
    // uncommitted edit to state.txt, an unrelated dirty file, and an untracked added.txt.
    e.stand_in(
        "agy",
        &format!(
            "echo fixed > state.txt; echo new > added.txt; \
             echo user-commit > '{repo}/state.txt'; \
             git -C '{repo}' add state.txt; \
             git -C '{repo}' commit -q -m 'user edit'; \
             echo user-dirty > '{repo}/state.txt'; \
             echo unrelated > '{repo}/other.txt'; \
             echo collide > '{repo}/added.txt'"
        ),
    );
    let (code, out, err) = e.run(&[
        "relay",
        "fix state.txt",
        "--chain",
        "agy",
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    let id = find_id(&out);
    assert_eq!(
        e.latest_run_json()["started_on"].as_str(),
        Some(start_branch.as_str())
    );
    assert!(
        out.contains(&format!(
            "note: {start_branch} has 1 new commit(s) since the relay started; it also changed state.txt, so the merge may conflict. If it does: git merge --abort, then: pipishrimp relay --resume {id} \"keep both changes\""
        )),
        "{out}"
    );
    assert!(!out.contains("If the merge conflicts:"), "{out}");
    assert!(
        out.contains(
            "note: your checkout has uncommitted changes in state.txt; git merge will refuse until they are committed or stashed"
        ),
        "{out}"
    );
    assert!(
        out.contains(
            "note: untracked files in your checkout are in the way: added.txt; git merge will refuse until they are moved"
        ),
        "{out}"
    );
    assert!(!out.contains("other.txt"), "{out}");

    // Clean checkout, switch branch during an unchecked run, then verify --resume keeps started_on.
    let e2 = Env::new();
    let branch2 = current_branch(e2.repo.path());
    let repo2 = e2.repo.path().display().to_string();
    e2.stand_in(
        "agy",
        &format!(
            "if [ \"$1\" = models ]; then exit 0; fi; echo fixed > state.txt; git -C '{repo2}' checkout -q -b moved"
        ),
    );
    let (code2, out2, err2) = e2.run(&["relay", "fix state.txt switched", "--foreground"]);
    assert_eq!(code2, 3, "stdout:\n{out2}\nstderr:\n{err2}");
    assert_eq!(
        e2.latest_run_json()["started_on"].as_str(),
        Some(branch2.as_str())
    );
    assert!(
        out2.contains(&format!(
            "note: your checkout is on moved now; the relay started from {branch2}. Switch back before you merge: git switch {branch2}"
        )),
        "{out2}"
    );
    assert!(!out2.contains("keep both changes"), "{out2}");
    let id2 = find_id(&out2).to_string();

    e2.stand_in(
        "agy",
        "if [ \"$1\" = models ]; then exit 0; fi; echo fixed-again > state.txt",
    );
    let (code3, out3, err3) = e2.run(&["relay", "--resume", &id2]);
    assert_eq!(code3, 3, "stdout:\n{out3}\nstderr:\n{err3}");
    assert_eq!(
        e2.latest_run_json()["started_on"].as_str(),
        Some(branch2.as_str())
    );
    assert!(
        out3.contains(&format!(
            "note: your checkout is on moved now; the relay started from {branch2}. Switch back before you merge: git switch {branch2}"
        )),
        "{out3}"
    );
    assert!(!out3.contains("keep both changes"), "{out3}");
}

#[test]
fn unfinished_user_operation_replaces_abort_advice_except_for_relay_merge() {
    let cases = [
        ("MERGE_HEAD", "a merge", "git merge --abort"),
        ("rebase-merge", "a rebase", "git rebase --abort"),
        ("rebase-apply", "a rebase", "git rebase --abort"),
        (
            "CHERRY_PICK_HEAD",
            "a cherry-pick",
            "git cherry-pick --abort",
        ),
        ("REVERT_HEAD", "a revert", "git revert --abort"),
    ];
    for (marker, noun, abort_cmd) in cases {
        let e = Env::new();
        let repo = e.repo.path().display().to_string();
        let git_dir = e
            .repo
            .path()
            .join(git_out(e.repo.path(), &["rev-parse", "--git-dir"]));
        let head = git_out(e.repo.path(), &["rev-parse", "HEAD"]);
        let create = if marker == "rebase-merge" || marker == "rebase-apply" {
            format!("mkdir -p '{}/{}'", git_dir.display(), marker)
        } else {
            format!("echo '{head}' > '{}/{}'", git_dir.display(), marker)
        };
        e.stand_in(
            "agy",
            &format!(
                "echo fixed > state.txt; \
                 echo user > '{repo}/state.txt'; \
                 git -C '{repo}' add state.txt; \
                 git -C '{repo}' commit -q -m 'user edit'; \
                 {create}"
            ),
        );
        let (code, out, err) = e.run(&[
            "relay",
            "fix state.txt",
            "--chain",
            "agy",
            "--accept",
            "grep -q fixed state.txt",
        ]);
        assert_eq!(code, 0, "marker={marker}\nstdout:\n{out}\nstderr:\n{err}");
        let expected = format!(
            "note: {noun} of your own is not finished in your checkout; finish it before you merge relay's work ({abort_cmd} would throw it away)"
        );
        assert!(out.contains(&expected), "marker={marker}\n{out}");
        assert!(
            !out.contains("If the merge conflicts:"),
            "marker={marker}\n{out}"
        );
        assert!(
            !out.contains(". If it does: git merge --abort"),
            "marker={marker}\n{out}"
        );
    }

    // MERGE_HEAD pointing at a relay/* branch tip is relay's own merge: keep today's text.
    let e = Env::new();
    let git_dir = e
        .repo
        .path()
        .join(git_out(e.repo.path(), &["rev-parse", "--git-dir"]));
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
    let relay_branch = e.latest_run_json()["branch"].as_str().unwrap().to_string();
    let relay_tip = git_out(e.repo.path(), &["rev-parse", &relay_branch]);
    e.stand_in(
        "agy",
        &format!(
            "echo fixed > state.txt; echo '{relay_tip}' > '{}/MERGE_HEAD'",
            git_dir.display()
        ),
    );
    let (code2, out2, err2) = e.run(&[
        "relay",
        "fix state.txt again",
        "--chain",
        "agy",
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code2, 0, "stdout:\n{out2}\nstderr:\n{err2}");
    assert!(out2.contains("If the merge conflicts:"), "{out2}");
    assert!(!out2.contains("a merge of your own"), "{out2}");
}

#[test]
fn amended_start_commit_warns_and_prints_compare_line() {
    let e = Env::new();
    let branch = current_branch(e.repo.path());
    std::fs::write(e.repo.path().join("secret.txt"), "top-secret\n").unwrap();
    git_out(e.repo.path(), &["add", "secret.txt"]);
    git_out(e.repo.path(), &["commit", "-q", "-m", "add secret"]);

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
    let run1 = e.latest_run_json();
    let id1 = find_id(&out1).to_string();
    let origin_base = run1["base"].as_str().unwrap().to_string();
    assert_eq!(run1["origin_base"].as_str(), Some(origin_base.as_str()));

    git_out(e.repo.path(), &["rm", "-q", "secret.txt"]);
    std::fs::write(e.repo.path().join("more.txt"), "more\n").unwrap();
    git_out(e.repo.path(), &["add", "more.txt"]);
    git_out(e.repo.path(), &["commit", "-q", "--amend", "--no-edit"]);

    e.stand_in("agy", "echo done > note.txt");
    let (code2, out2, err2) = e.run(&[
        "relay",
        "--resume",
        &id1,
        "add note",
        "--foreground",
        "--accept",
        "grep -q done note.txt",
    ]);
    assert_eq!(code2, 0, "stdout:\n{out2}\nstderr:\n{err2}");
    let run2 = e.latest_run_json();
    let relay_branch = run2["branch"].as_str().unwrap().to_string();
    assert_eq!(run2["origin_base"].as_str(), Some(origin_base.as_str()));
    let short7 = &origin_base[..7];
    let caution = format!(
        "{branch} no longer contains {short7}, the commit relay started from (amended, rebased or reset); merging brings it back: secret.txt"
    );
    assert!(out2.contains(&caution), "{out2}");
    let compare = format!("Compare with {branch}:  git diff {branch}..{relay_branch}");
    let review_pos = out2.find("Review:  git diff ").expect(&out2);
    let compare_pos = out2.find(&compare).expect(&out2);
    assert!(compare_pos > review_pos, "{out2}");
}

#[test]
fn missing_started_on_falls_back_to_checked_out_branch_or_reports_missing() {
    // Renamed branch checked out now: bring it in and record it as the new started_on.
    let e = Env::new();
    let branch = current_branch(e.repo.path());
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

    git_out(e.repo.path(), &["branch", "-m", &branch, "trunk"]);
    std::fs::write(e.repo.path().join("extra.txt"), "on trunk\n").unwrap();
    git_out(e.repo.path(), &["add", "extra.txt"]);
    git_out(e.repo.path(), &["commit", "-q", "-m", "trunk commit"]);

    e.stand_in("agy", "echo done > note.txt");
    let (code2, out2, err2) = e.run(&[
        "relay",
        "--resume",
        &id1,
        "keep both changes",
        "--foreground",
        "--accept",
        "grep -q done note.txt && test -f extra.txt",
    ]);
    assert_eq!(code2, 0, "stdout:\n{out2}\nstderr:\n{err2}");
    assert!(
        out2.contains("note: brought in 1 new commit(s) of trunk"),
        "{out2}"
    );
    assert_eq!(e.latest_run_json()["started_on"].as_str(), Some("trunk"));

    // Deleted branch with an unrelated branch checked out: report missing and drop advice.
    let e2 = Env::new();
    let branch2 = current_branch(e2.repo.path());
    e2.stand_in("agy", "echo fixed > state.txt");
    let (code3, out3, err3) = e2.run(&[
        "relay",
        "fix state.txt",
        "--chain",
        "agy",
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code3, 0, "stdout:\n{out3}\nstderr:\n{err3}");
    let id3 = find_id(&out3).to_string();

    git_out(e2.repo.path(), &["checkout", "-q", "--orphan", "other"]);
    std::fs::write(e2.repo.path().join("unrelated.txt"), "x\n").unwrap();
    git_out(e2.repo.path(), &["add", "unrelated.txt"]);
    git_out(e2.repo.path(), &["commit", "-q", "-m", "other root"]);
    git_out(e2.repo.path(), &["branch", "-D", &branch2]);

    e2.stand_in("agy", "echo done > note.txt");
    let (code4, out4, err4) = e2.run(&[
        "relay",
        "--resume",
        &id3,
        "keep both changes",
        "--foreground",
        "--accept",
        "grep -q done note.txt",
    ]);
    assert_eq!(code4, 0, "stdout:\n{out4}\nstderr:\n{err4}");
    assert!(
        out4.contains(&format!(
            "note: {branch2} no longer exists, so no new commits were brought in"
        )),
        "{out4}"
    );
    assert!(!out4.contains("If the merge conflicts:"), "{out4}");
}

#[test]
fn switched_checkout_suggests_switch_and_counts_missing_commits() {
    let e = Env::new();
    let branch = current_branch(e.repo.path());
    let repo = e.repo.path().display().to_string();
    e.stand_in(
        "agy",
        &format!(
            "echo fixed > state.txt; \
             git -C '{repo}' branch feat; \
             echo user > '{repo}/state.txt'; \
             git -C '{repo}' add state.txt; \
             git -C '{repo}' commit -q -m 'main ahead'; \
             git -C '{repo}' checkout -q feat"
        ),
    );
    let (code, out, err) = e.run(&[
        "relay",
        "fix state.txt",
        "--chain",
        "agy",
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    let expected = format!(
        "note: your checkout is on feat now; the relay started from {branch}. Switch back before you merge: git switch {branch} (merging into feat would also bring in 1 commit(s) of {branch})"
    );
    assert!(out.contains(&expected), "{out}");
    assert!(!out.contains("keep both changes"), "{out}");
}

#[test]
fn failed_bring_in_prints_merge_by_hand_without_conflict_advice() {
    let e = Env::new();
    let branch = current_branch(e.repo.path());
    let sub = tempfile::tempdir().unwrap();
    git_out(sub.path(), &["init", "-q"]);
    std::fs::write(sub.path().join("f.txt"), "1\n").unwrap();
    git_out(sub.path(), &["add", "."]);
    git_out(sub.path(), &["commit", "-q", "-m", "c1"]);
    let c1 = git_out(sub.path(), &["rev-parse", "HEAD"]);
    std::fs::write(sub.path().join("f.txt"), "2\n").unwrap();
    git_out(sub.path(), &["add", "."]);
    git_out(sub.path(), &["commit", "-q", "-m", "c2"]);
    let c2 = git_out(sub.path(), &["rev-parse", "HEAD"]);
    std::fs::write(sub.path().join("f.txt"), "3\n").unwrap();
    git_out(sub.path(), &["add", "."]);
    git_out(sub.path(), &["commit", "-q", "-m", "c3"]);
    let c3 = git_out(sub.path(), &["rev-parse", "HEAD"]);

    git_out(
        e.repo.path(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{c1},sub"),
        ],
    );
    git_out(e.repo.path(), &["commit", "-q", "-m", "add sub"]);

    e.stand_in(
        "agy",
        &format!("echo fixed > state.txt; git update-index --cacheinfo 160000,{c2},sub"),
    );
    let (code1, out1, err1) = e.run(&[
        "relay",
        "bump sub",
        "--chain",
        "agy",
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code1, 0, "stdout:\n{out1}\nstderr:\n{err1}");
    let id1 = find_id(&out1).to_string();

    git_out(
        e.repo.path(),
        &["update-index", "--cacheinfo", &format!("160000,{c3},sub")],
    );
    std::fs::write(e.repo.path().join("state.txt"), "user\n").unwrap();
    git_out(e.repo.path(), &["add", "state.txt"]);
    git_out(e.repo.path(), &["commit", "-q", "-m", "user bump sub"]);

    e.stand_in("agy", "echo done > note.txt");
    let (code2, out2, err2) = e.run(&[
        "relay",
        "--resume",
        &id1,
        "keep both changes",
        "--foreground",
        "--accept",
        "grep -q done note.txt",
    ]);
    assert_eq!(code2, 0, "stdout:\n{out2}\nstderr:\n{err2}");
    assert!(
        out2.contains(&format!(
            "note: could not bring in the new commits of {branch}: submodule conflict"
        )),
        "{out2}"
    );
    assert!(
        out2.contains(&format!(
            "note: {branch} has 1 new commit(s) that relay could not bring in; merge by hand"
        )),
        "{out2}"
    );
    assert!(!out2.contains("If the merge conflicts:"), "{out2}");
    assert!(
        !out2.contains("the merge may conflict. If it does:"),
        "{out2}"
    );
}

#[test]
fn reverted_relay_work_warns_in_note_prompt_and_caution() {
    let e = Env::new();
    let branch = current_branch(e.repo.path());
    let rec = tempfile::tempdir().unwrap();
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
    let relay_branch = e.latest_run_json()["branch"].as_str().unwrap().to_string();

    git_out(
        e.repo.path(),
        &["merge", "-q", "--no-ff", "--no-edit", &relay_branch],
    );
    git_out(e.repo.path(), &["revert", "-m", "1", "--no-edit", "HEAD"]);

    e.stand_in(
        "agy",
        &format!(
            "printf '%s' \"$2\" > '{0}/prompt.txt'; echo done > note.txt",
            rec.path().display()
        ),
    );
    let (code2, out2, err2) = e.run(&[
        "relay",
        "--resume",
        &id1,
        "add note",
        "--foreground",
        "--accept",
        "grep -q done note.txt",
    ]);
    assert_eq!(code2, 0, "stdout:\n{out2}\nstderr:\n{err2}");
    assert!(
        out2.contains(&format!(
            "note: {branch} contains the earlier work but has undone it in: state.txt"
        )),
        "{out2}"
    );
    let prompt = std::fs::read_to_string(rec.path().join("prompt.txt")).unwrap();
    assert!(
        prompt.contains(&format!(
            "{branch} has undone the earlier work in: state.txt. This round starts without it; put back what is still wanted."
        )),
        "{prompt}"
    );
    assert!(out2.contains("Accepted, but check these first:"), "{out2}");
    assert!(
        out2.contains(&format!(
            "{branch} has undone the earlier work in: state.txt; this round started without it"
        )),
        "{out2}"
    );
}

#[test]
fn pycache_and_tool_caches_print_no_ignored_note() {
    let e = Env::new();
    std::fs::write(
        e.repo.path().join(".gitignore"),
        "__pycache__/\n.pytest_cache/\n.mypy_cache/\n.ruff_cache/\n*.pyc\nout/\n",
    )
    .unwrap();
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .current_dir(e.repo.path())
            .env("HOME", e.home.path())
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "gitignore"]);

    e.stand_in(
        "agy",
        "echo fixed > state.txt; mkdir -p pkg/__pycache__ .pytest_cache .mypy_cache .ruff_cache; \
         echo x > pkg/m.py; echo x > pkg/__pycache__/m.cpython-311.pyc; echo x > .pytest_cache/a; \
         echo x > .mypy_cache/b; echo x > .ruff_cache/c; echo x > stray.pyc",
    );
    let (code, out, err) = e.run(&[
        "relay",
        "fix state.txt",
        "--chain",
        "agy",
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(!out.contains("ignored by .gitignore"), "{out}");
    assert!(!out.contains("check these first"), "{out}");

    // Real ignored output still prints, without the cache directories.
    e.stand_in(
        "agy",
        "echo fixed > state.txt; mkdir -p pkg/__pycache__ out; echo x > pkg/m.py; echo x > pkg/__pycache__/m.pyc; echo doc > out/notes.md",
    );
    let (code2, out2, err2) = e.run(&[
        "relay",
        "fix state.txt with out",
        "--chain",
        "agy",
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code2, 0, "stdout:\n{out2}\nstderr:\n{err2}");
    assert!(
        out2.contains("1 new path is ignored by .gitignore (out/)"),
        "{out2}"
    );
    assert!(!out2.contains("__pycache__"), "{out2}");
}

#[test]
fn outdated_skill_warns_on_new_run_and_detached_not_resume() {
    let e = Env::new();
    let claude_skill = e
        .home
        .path()
        .join(".claude")
        .join("skills")
        .join("pipishrimp-relay")
        .join("SKILL.md");
    std::fs::create_dir_all(claude_skill.parent().unwrap()).unwrap();

    // User-owned file without marker stays silent.
    std::fs::write(&claude_skill, "custom user skill").unwrap();
    e.stand_in(
        "agy",
        "if [ \"$1\" = models ]; then exit 0; fi; echo fixed > state.txt",
    );
    let (ucode, uout, uerr) = e.run(&["relay", "fix state.txt user skill", "--foreground"]);
    assert_eq!(ucode, 3, "stdout:\n{uout}\nstderr:\n{uerr}");
    assert!(!uout.contains("the relay skill in "), "{uout}");

    // Managed outdated skill warns once on a new run and is never overwritten.
    std::fs::write(&claude_skill, "pipishrimp-managed old\n").unwrap();
    let (code, out, err) = e.run(&["relay", "fix state.txt outdated", "--foreground"]);
    assert_eq!(code, 3, "stdout:\n{out}\nstderr:\n{err}");
    let expected = format!(
        "note: the relay skill in {} is from another version of pipishrimp; refresh it with: pipishrimp skill install",
        claude_skill.display()
    );
    assert_eq!(out.matches(&expected).count(), 1, "{out}");
    assert_eq!(
        std::fs::read_to_string(&claude_skill).unwrap(),
        "pipishrimp-managed old\n"
    );

    // Resume does not print the warning.
    let id = find_id(&out).to_string();
    let (rcode, rout, rerr) = e.run(&["relay", "--resume", &id]);
    assert_eq!(rcode, 3, "stdout:\n{rout}\nstderr:\n{rerr}");
    assert!(!rout.contains("the relay skill in "), "{rout}");

    // Detached new run prints the warning once in the parent's start output.
    let ctrl = tempfile::tempdir().unwrap();
    let release = ctrl.path().join("release");
    e.stand_in(
        "agy",
        &format!(
            "if [ \"$1\" = models ]; then exit 0; fi\nwhile [ ! -f '{}' ]; do sleep 0.1; done; echo fixed > state.txt",
            release.display()
        ),
    );
    let (dcode, dout, derr) = e.run(&["relay", "fix state.txt detached skill"]);
    assert_eq!(dcode, 0, "stdout:\n{dout}\nstderr:\n{derr}");
    assert_eq!(dout.matches(&expected).count(), 1, "{dout}");
    let did = find_id(&dout).to_string();
    std::fs::write(&release, "go").unwrap();
    let (wcode, wout, werr) = e.run(&["relay-wait", &did, "--max", "30"]);
    assert_eq!(wcode, 3, "stdout:\n{wout}\nstderr:\n{werr}");
}

#[test]
fn unchecked_followup_without_changes_warns_and_plain_resume_keeps_followup() {
    // Item 1: unchecked follow-up with no file change warns under Check these first:.
    let e = Env::new();
    e.stand_in(
        "agy",
        "if [ \"$1\" = models ]; then exit 0; fi; echo fixed > state.txt",
    );
    let (code1, out1, err1) = e.run(&["relay", "fix state.txt", "--foreground"]);
    assert_eq!(code1, 3, "stdout:\n{out1}\nstderr:\n{err1}");
    assert!(
        !out1.contains("no file changed since you asked for more"),
        "{out1}"
    );
    let id1 = find_id(&out1).to_string();

    e.stand_in("agy", "echo 'nothing to do'");
    let (code2, out2, err2) = e.run(&["relay", "--resume", &id1, "also handle X", "--foreground"]);
    assert_eq!(code2, 3, "stdout:\n{out2}\nstderr:\n{err2}");
    let expected_caution =
        "no file changed since you asked for more, so the follow-up is probably not done";
    assert!(out2.contains("Check these first:"), "{out2}");
    assert!(out2.contains(expected_caution), "{out2}");
    let rec2 = e.latest_run_json();
    assert!(
        rec2["cautions"]
            .as_array()
            .is_some_and(|c| c.iter().any(|v| v.as_str() == Some(expected_caution))),
        "{rec2}"
    );
    assert!(rec2["followup_from"].as_str().is_some(), "{rec2}");

    // Item 4: accepted run A -> follow-up B with no file change -> plain resume C with no file
    // change stays a follow-up and is NOT reported as a bare Accepted.
    let e2 = Env::new();
    e2.stand_in("agy", "echo fixed > state.txt");
    let (acode, aout, aerr) = e2.run(&[
        "relay",
        "fix state.txt",
        "--chain",
        "agy",
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(acode, 0, "stdout:\n{aout}\nstderr:\n{aerr}");
    let aid = find_id(&aout).to_string();

    e2.stand_in("agy", "echo 'nothing to do'");
    let (bcode, bout, berr) = e2.run(&["relay", "--resume", &aid, "also handle X", "--foreground"]);
    assert_eq!(bcode, 1, "stdout:\n{bout}\nstderr:\n{berr}");
    let bid = find_id(&bout).to_string();
    let brec = e2.latest_run_json();
    let followup_from = brec["followup_from"].as_str().unwrap().to_string();

    let (ccode, cout, cerr) = e2.run(&["relay", "--resume", &bid]);
    assert_eq!(ccode, 1, "stdout:\n{cout}\nstderr:\n{cerr}");
    assert!(cout.contains("Not finished:"), "{cout}");
    assert!(!cout.contains("Accepted."), "{cout}");
    let crec = e2.latest_run_json();
    assert_eq!(crec["followup_from"].as_str(), Some(followup_from.as_str()));
}

fn git_out(dir: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn followup_brings_in_conflict_agent_resolves_and_fast_forwards() {
    let e = Env::new();
    let branch = current_branch(e.repo.path());
    let rec = tempfile::tempdir().unwrap();

    e.stand_in("agy", "echo relay > state.txt");
    let (code1, out1, err1) = e.run(&[
        "relay",
        "change state.txt to relay",
        "--chain",
        "agy",
        "--accept",
        "grep -q relay state.txt",
    ]);
    assert_eq!(code1, 0, "stdout:\n{out1}\nstderr:\n{err1}");
    let id1 = find_id(&out1).to_string();

    // Advance the user's branch with a conflicting commit, plus dirty tracked and untracked files.
    std::fs::write(e.repo.path().join("state.txt"), "user\n").unwrap();
    git_out(e.repo.path(), &["add", "state.txt"]);
    git_out(e.repo.path(), &["commit", "-q", "-m", "user change"]);
    let user_tip = git_out(e.repo.path(), &["rev-parse", "HEAD"]);
    std::fs::write(e.repo.path().join("state.txt"), "user-dirty\n").unwrap();
    std::fs::write(e.repo.path().join("staged.txt"), "staged\n").unwrap();
    git_out(e.repo.path(), &["add", "staged.txt"]);
    std::fs::write(e.repo.path().join("untracked.txt"), "keep me\n").unwrap();
    let status_before = git_out(e.repo.path(), &["status", "--porcelain"]);

    // Follow-up agent records prompt & RELAY_BASE, then resolves conflict keeping both changes.
    e.stand_in(
        "agy",
        &format!(
            "printf '%s' \"$2\" > '{0}/prompt.txt'; \
             printf '%s' \"$RELAY_BASE\" > '{0}/base.txt'; \
             cat state.txt > '{0}/before.txt'; \
             printf 'user\\nrelay\\n' > state.txt",
            rec.path().display()
        ),
    );
    let (code2, out2, err2) = e.run(&[
        "relay",
        "--resume",
        &id1,
        "keep both changes",
        "--foreground",
        "--accept",
        "grep -q user state.txt && grep -q relay state.txt",
    ]);
    assert_eq!(code2, 0, "stdout:\n{out2}\nstderr:\n{err2}");
    assert!(
        out2.contains(&format!(
            "note: brought in 1 new commit(s) of {branch}; conflicts in state.txt are left for the agent to resolve"
        )),
        "{out2}"
    );
    assert!(!out2.contains("conflict markers are still in"), "{out2}");

    let prompt = std::fs::read_to_string(rec.path().join("prompt.txt")).unwrap();
    assert!(
        prompt.contains(&format!(
            "The relay merged 1 new commit(s) of {branch} into this branch before you started."
        )),
        "{prompt}"
    );
    assert!(
        prompt.contains(
            "They conflict in: state.txt. Resolve every conflict block (<<<<<<<, =======, >>>>>>>) in these files so that both changes stay, and remove the markers."
        ),
        "{prompt}"
    );
    let before = std::fs::read_to_string(rec.path().join("before.txt")).unwrap();
    assert!(
        before.contains("<<<<<<<") && before.contains(">>>>>>>"),
        "{before}"
    );
    assert_eq!(
        std::fs::read_to_string(rec.path().join("base.txt"))
            .unwrap()
            .trim(),
        user_tip
    );

    let run2 = e.latest_run_json();
    let new_branch = run2["branch"].as_str().unwrap().to_string();
    assert_eq!(run2["base"].as_str(), Some(user_tip.as_str()));
    assert!(run2["base_passes"].is_null(), "{run2}");
    assert_eq!(run2["brought_in"]["branch"].as_str(), Some(branch.as_str()));
    assert_eq!(
        run2["brought_in"]["commit"].as_str(),
        Some(user_tip.as_str())
    );
    assert_eq!(run2["brought_in"]["commits"].as_u64(), Some(1));
    assert_eq!(
        run2["brought_in"]["conflicts"],
        serde_json::json!(["state.txt"])
    );

    // User's checkout, index, and working tree were completely untouched.
    assert_eq!(git_out(e.repo.path(), &["rev-parse", "HEAD"]), user_tip);
    assert_eq!(
        git_out(e.repo.path(), &["status", "--porcelain"]),
        status_before
    );
    assert_eq!(
        std::fs::read_to_string(e.repo.path().join("state.txt")).unwrap(),
        "user-dirty\n"
    );
    assert_eq!(
        std::fs::read_to_string(e.repo.path().join("untracked.txt")).unwrap(),
        "keep me\n"
    );

    // Base diff shows only relay's change on top of user's commit.
    let diff = git_out(
        e.repo.path(),
        &["diff", &format!("{user_tip}..{new_branch}")],
    );
    assert!(diff.contains("state.txt"), "{diff}");
    assert!(diff.contains("+relay"), "{diff}");
    assert!(!diff.contains("-user"), "{diff}");

    // Once user's checkout is clean, git merge is a fast-forward.
    git_out(e.repo.path(), &["reset", "--hard", "-q"]);
    git_out(e.repo.path(), &["clean", "-fd", "-q"]);
    let ff = Command::new("git")
        .current_dir(e.repo.path())
        .args(["merge", "--ff-only", "-q", &new_branch])
        .status()
        .unwrap();
    assert!(ff.success(), "expected fast-forward merge to succeed");
}

#[test]
fn followup_brings_in_no_conflict_and_nothing_new() {
    let e = Env::new();
    let branch = current_branch(e.repo.path());
    let base_sha = git_out(e.repo.path(), &["rev-parse", "HEAD"]);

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

    // Nothing new on main: follow-up prints no brought-in note and keeps original base.
    e.stand_in("agy", "echo extra > extra.txt");
    let (code2, out2, err2) = e.run(&["relay", "--resume", &id1, "add extra", "--foreground"]);
    assert_eq!(code2, 0, "stdout:\n{out2}\nstderr:\n{err2}");
    assert!(!out2.contains("brought in"), "{out2}");
    let run2 = e.latest_run_json();
    let id2 = run2["id"].as_str().unwrap().to_string();
    assert_eq!(run2["base"].as_str(), Some(base_sha.as_str()));
    assert!(run2["brought_in"].is_null(), "{run2}");

    // Non-conflicting commit on main: follow-up brings it in; agent makes no change -> accepted with caution.
    std::fs::write(e.repo.path().join("other.txt"), "hello\n").unwrap();
    git_out(e.repo.path(), &["add", "other.txt"]);
    git_out(e.repo.path(), &["commit", "-q", "-m", "add other"]);
    let user_tip = git_out(e.repo.path(), &["rev-parse", "HEAD"]);

    e.stand_in("agy", "exit 0");
    let (code3, out3, err3) = e.run(&["relay", "--resume", &id2, "bring in main", "--foreground"]);
    assert_eq!(code3, 0, "stdout:\n{out3}\nstderr:\n{err3}");
    assert!(
        out3.contains(&format!("note: brought in 1 new commit(s) of {branch}")),
        "{out3}"
    );
    assert!(out3.contains("Accepted, but check these first:"), "{out3}");
    assert!(
        out3.contains(&format!(
            "no file changed since you asked for more; only the new commits of {branch} came in"
        )),
        "{out3}"
    );
    let run3 = e.latest_run_json();
    assert_eq!(run3["base"].as_str(), Some(user_tip.as_str()));
    assert_eq!(run3["brought_in"]["conflicts"], serde_json::json!([]));
}

#[test]
fn followup_markers_left_warns_and_plain_resume_keeps_them_without_merging() {
    let e = Env::new();
    let branch = current_branch(e.repo.path());
    let rec = tempfile::tempdir().unwrap();

    e.stand_in("agy", "echo relay > state.txt");
    let (code1, out1, err1) = e.run(&[
        "relay",
        "change state.txt",
        "--chain",
        "agy",
        "--accept",
        "grep -q relay state.txt",
    ]);
    assert_eq!(code1, 0, "stdout:\n{out1}\nstderr:\n{err1}");
    let id1 = find_id(&out1).to_string();

    std::fs::write(e.repo.path().join("state.txt"), "user\n").unwrap();
    git_out(e.repo.path(), &["add", "state.txt"]);
    git_out(e.repo.path(), &["commit", "-q", "-m", "user edit"]);
    let user_tip1 = git_out(e.repo.path(), &["rev-parse", "HEAD"]);

    // Agent edits an unrelated file and leaves conflict markers in state.txt: the round fails
    // although the check itself passes.
    e.stand_in("agy", "echo touched > note.txt");
    let (code2, out2, err2) = e.run(&[
        "relay",
        "--resume",
        &id1,
        "keep both",
        "--foreground",
        "--accept",
        "grep -q relay state.txt",
    ]);
    assert_eq!(code2, 1, "stdout:\n{out2}\nstderr:\n{err2}");
    assert!(!out2.contains("Accepted"), "{out2}");
    assert!(
        out2.contains("conflict markers are still in state.txt"),
        "{out2}"
    );
    let id2 = find_id(&out2).to_string();

    // Advance user branch again, then do a plain --resume (no text):
    // must bring nothing in, keep telling the agent about markers, and fail again.
    std::fs::write(e.repo.path().join("extra.txt"), "later\n").unwrap();
    git_out(e.repo.path(), &["add", "extra.txt"]);
    git_out(e.repo.path(), &["commit", "-q", "-m", "later commit"]);

    e.stand_in(
        "agy",
        &format!(
            "printf '%s' \"$2\" > '{0}/resume_prompt.txt'; exit 0",
            rec.path().display()
        ),
    );
    let (code3, out3, err3) = e.run(&[
        "relay",
        "--resume",
        &id2,
        "--accept",
        "grep -q relay state.txt",
    ]);
    assert_eq!(code3, 1, "stdout:\n{out3}\nstderr:\n{err3}");
    assert!(!out3.contains("brought in"), "{out3}");
    assert!(!out3.contains("Accepted"), "{out3}");
    assert!(
        out3.contains("conflict markers are still in state.txt"),
        "{out3}"
    );
    let run3 = e.latest_run_json();
    assert_eq!(run3["base"].as_str(), Some(user_tip1.as_str()));
    assert!(run3["brought_in"].is_null(), "{run3}");
    let resume_prompt = std::fs::read_to_string(rec.path().join("resume_prompt.txt")).unwrap();
    assert!(
        resume_prompt.contains("state.txt")
            && resume_prompt.contains("<<<<<<<")
            && resume_prompt.contains(">>>>>>>"),
        "{resume_prompt}"
    );
    assert!(
        !resume_prompt.contains(&format!(
            "The relay merged 1 new commit(s) of {branch} into this branch before you started."
        )),
        "{resume_prompt}"
    );
}

#[test]
fn followup_binary_conflict_ignored_warns_and_resolved_clears() {
    let run_case = |resolve: bool| {
        let e = Env::new();
        let branch = current_branch(e.repo.path());
        let rec = tempfile::tempdir().unwrap();

        std::fs::write(e.repo.path().join("logo.png"), b"\x89PNG\x00base").unwrap();
        git_out(e.repo.path(), &["add", "logo.png"]);
        git_out(e.repo.path(), &["commit", "-q", "-m", "add logo"]);

        e.stand_in(
            "agy",
            "printf 'PNG\\000relay' > logo.png; echo fixed > state.txt",
        );
        let (code1, out1, err1) = e.run(&[
            "relay",
            "update logo and state",
            "--chain",
            "agy",
            "--accept",
            "grep -q fixed state.txt",
        ]);
        assert_eq!(code1, 0, "stdout:\n{out1}\nstderr:\n{err1}");
        let id1 = find_id(&out1).to_string();

        std::fs::write(e.repo.path().join("logo.png"), b"\x89PNG\x00main").unwrap();
        git_out(e.repo.path(), &["add", "logo.png"]);
        git_out(e.repo.path(), &["commit", "-q", "-m", "main logo"]);

        let agent_script = if resolve {
            format!(
                "printf '%s' \"$2\" > '{0}/prompt.txt'; printf 'PNG\\000merged' > logo.png; echo done > note.txt",
                rec.path().display()
            )
        } else {
            format!(
                "printf '%s' \"$2\" > '{0}/prompt.txt'; echo done > note.txt",
                rec.path().display()
            )
        };
        e.stand_in("agy", &agent_script);
        let (code2, out2, err2) = e.run(&[
            "relay",
            "--resume",
            &id1,
            "finish notes",
            "--foreground",
            "--accept",
            "grep -q done note.txt",
        ]);
        assert_eq!(code2, 0, "stdout:\n{out2}\nstderr:\n{err2}");
        let prompt = std::fs::read_to_string(rec.path().join("prompt.txt")).unwrap();
        assert!(
            prompt.contains(&format!(
                "Check these too, git could not merge them: logo.png (relay's version is in place; {branch} also changed it)."
            )),
            "{prompt}"
        );
        let run2 = e.latest_run_json();
        (branch, out2, run2)
    };

    let (branch, out_ignored, run_ignored) = run_case(false);
    let caution = format!(
        "{branch} also changed logo.png, but relay's version replaces it: compare them before merging"
    );
    assert!(
        out_ignored.contains("Accepted, but check these first:"),
        "{out_ignored}"
    );
    assert!(out_ignored.contains(&caution), "{out_ignored}");
    let open = run_ignored["open_conflicts"].as_array().unwrap();
    assert_eq!(open.len(), 1, "{run_ignored}");
    assert_eq!(open[0]["path"], "logo.png");
    assert_eq!(open[0]["kind"], "both_changed");
    assert_eq!(open[0]["branch"], branch);
    assert!(open[0]["left"].as_str().is_some(), "{run_ignored}");

    let (_branch2, out_resolved, run_resolved) = run_case(true);
    assert!(
        !out_resolved.contains("also changed logo.png"),
        "{out_resolved}"
    );
    assert!(
        !out_resolved.contains("check these first"),
        "{out_resolved}"
    );
    assert_eq!(run_resolved["open_conflicts"], serde_json::json!([]));
}

#[test]
fn followup_delete_modify_conflicts_warn_and_record_open_conflicts() {
    let e = Env::new();
    let branch = current_branch(e.repo.path());
    let rec = tempfile::tempdir().unwrap();

    std::fs::write(e.repo.path().join("old.txt"), "base\n").unwrap();
    std::fs::write(e.repo.path().join("x.txt"), "base\n").unwrap();
    git_out(e.repo.path(), &["add", "old.txt", "x.txt"]);
    git_out(e.repo.path(), &["commit", "-q", "-m", "add old and x"]);

    e.stand_in(
        "agy",
        "echo relay-old > old.txt; rm x.txt; echo fixed > state.txt",
    );
    let (code1, out1, err1) = e.run(&[
        "relay",
        "edit old and delete x",
        "--chain",
        "agy",
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code1, 0, "stdout:\n{out1}\nstderr:\n{err1}");
    let id1 = find_id(&out1).to_string();

    git_out(e.repo.path(), &["rm", "-q", "old.txt"]);
    std::fs::write(e.repo.path().join("x.txt"), "main-x\n").unwrap();
    git_out(e.repo.path(), &["add", "x.txt"]);
    git_out(e.repo.path(), &["commit", "-q", "-m", "delete old edit x"]);

    e.stand_in(
        "agy",
        &format!(
            "printf '%s' \"$2\" > '{0}/prompt.txt'; echo done > note.txt",
            rec.path().display()
        ),
    );
    let (code2, out2, err2) = e.run(&[
        "relay",
        "--resume",
        &id1,
        "finish notes",
        "--foreground",
        "--accept",
        "grep -q done note.txt",
    ]);
    assert_eq!(code2, 0, "stdout:\n{out2}\nstderr:\n{err2}");
    let prompt = std::fs::read_to_string(rec.path().join("prompt.txt")).unwrap();
    assert!(
        prompt.contains(&format!(
            "Check these too, git could not merge them: old.txt ({branch} deleted it; relay's version is in place), x.txt (relay had deleted it; {branch}'s version is in place)."
        )),
        "{prompt}"
    );
    assert!(out2.contains("Accepted, but check these first:"), "{out2}");
    assert!(
        out2.contains(&format!(
            "{branch} deleted old.txt, but it is back with relay's version"
        )),
        "{out2}"
    );
    assert!(
        out2.contains(&format!(
            "relay had deleted x.txt, but {branch}'s version is in place"
        )),
        "{out2}"
    );
    let run2 = e.latest_run_json();
    let open = run2["open_conflicts"].as_array().unwrap();
    assert_eq!(open.len(), 2, "{run2}");
    assert_eq!(open[0]["path"], "old.txt");
    assert_eq!(open[0]["kind"], "deleted_there");
    assert_eq!(open[0]["branch"], branch);
    assert!(open[0]["left"].as_str().is_some(), "{run2}");
    assert_eq!(open[1]["path"], "x.txt");
    assert_eq!(open[1]["kind"], "deleted_here");
    assert_eq!(open[1]["branch"], branch);
    assert!(open[1]["left"].as_str().is_some(), "{run2}");
}

#[test]
fn followup_conflict_persists_across_plain_resumes_b_c_d() {
    let e = Env::new();
    let branch = current_branch(e.repo.path());
    let rec = tempfile::tempdir().unwrap();

    e.stand_in("agy", "echo relay > state.txt");
    let (code_a, out_a, err_a) = e.run(&[
        "relay",
        "change state.txt",
        "--chain",
        "agy",
        "--accept",
        "grep -q relay state.txt",
    ]);
    assert_eq!(code_a, 0, "stdout:\n{out_a}\nstderr:\n{err_a}");
    let id_a = find_id(&out_a).to_string();

    std::fs::write(e.repo.path().join("state.txt"), "user\n").unwrap();
    git_out(e.repo.path(), &["add", "state.txt"]);
    git_out(e.repo.path(), &["commit", "-q", "-m", "user edit"]);

    // Run B: merge with markers, agent exits 1 (not finished).
    e.stand_in("agy", "exit 1");
    let (code_b, out_b, err_b) = e.run(&[
        "relay",
        "--resume",
        &id_a,
        "keep both",
        "--foreground",
        "--accept",
        "grep -q relay state.txt",
    ]);
    assert_eq!(code_b, 1, "stdout:\n{out_b}\nstderr:\n{err_b}");
    let id_b = find_id(&out_b).to_string();
    let run_b = e.latest_run_json();
    let open_b = run_b["open_conflicts"].as_array().unwrap();
    assert_eq!(open_b.len(), 1, "{run_b}");
    assert_eq!(open_b[0]["path"], "state.txt");
    assert_eq!(open_b[0]["kind"], "markers");
    assert_eq!(open_b[0]["branch"], branch);

    // Run C: plain resume, brought nothing in, still exits 1 (not finished).
    let (code_c, out_c, err_c) = e.run(&[
        "relay",
        "--resume",
        &id_b,
        "--accept",
        "grep -q relay state.txt",
    ]);
    assert_eq!(code_c, 1, "stdout:\n{out_c}\nstderr:\n{err_c}");
    let id_c = find_id(&out_c).to_string();
    let run_c = e.latest_run_json();
    assert!(run_c["brought_in"].is_null(), "{run_c}");
    let open_c = run_c["open_conflicts"].as_array().unwrap();
    assert_eq!(open_c.len(), 1, "{run_c}");
    assert_eq!(open_c[0]["path"], "state.txt");
    assert_eq!(open_c[0]["kind"], "markers");
    assert_eq!(open_c[0]["branch"], branch);

    // Run D: plain resume, still names state.txt in the prompt; the markers left there fail it.
    e.stand_in(
        "agy",
        &format!(
            "printf '%s' \"$2\" > '{0}/prompt_d.txt'; echo touched > note.txt",
            rec.path().display()
        ),
    );
    let (code_d, out_d, err_d) = e.run(&[
        "relay",
        "--resume",
        &id_c,
        "--accept",
        "grep -q relay state.txt",
    ]);
    assert_eq!(code_d, 1, "stdout:\n{out_d}\nstderr:\n{err_d}");
    assert!(!out_d.contains("Accepted"), "{out_d}");
    assert!(
        out_d.contains("conflict markers are still in state.txt"),
        "{out_d}"
    );
    let prompt_d = std::fs::read_to_string(rec.path().join("prompt_d.txt")).unwrap();
    assert!(
        prompt_d.contains("state.txt")
            && prompt_d.contains("<<<<<<<")
            && prompt_d.contains(">>>>>>>"),
        "{prompt_d}"
    );
    let run_d = e.latest_run_json();
    assert!(run_d["brought_in"].is_null(), "{run_d}");
    assert_eq!(run_d["open_conflicts"][0]["path"], "state.txt");
    assert_eq!(run_d["open_conflicts"][0]["kind"], "markers");
}

#[test]
fn followup_ignores_rerere_with_autoupdate() {
    let e = Env::new();
    let branch = current_branch(e.repo.path());
    let rec = tempfile::tempdir().unwrap();

    git_out(e.repo.path(), &["config", "rerere.enabled", "true"]);
    git_out(e.repo.path(), &["config", "rerere.autoupdate", "true"]);

    e.stand_in("agy", "echo relay > state.txt");
    let (code1, out1, err1) = e.run(&[
        "relay",
        "change state.txt to relay",
        "--chain",
        "agy",
        "--accept",
        "grep -q relay state.txt",
    ]);
    assert_eq!(code1, 0, "stdout:\n{out1}\nstderr:\n{err1}");
    let id1 = find_id(&out1).to_string();
    let run1 = e.latest_run_json();
    let branch1 = run1["branch"].as_str().unwrap().to_string();

    std::fs::write(e.repo.path().join("state.txt"), "user\n").unwrap();
    git_out(e.repo.path(), &["add", "state.txt"]);
    git_out(e.repo.path(), &["commit", "-q", "-m", "user edit"]);
    let user_tip = git_out(e.repo.path(), &["rev-parse", "HEAD"]);

    // Record a rerere resolution in .git/rr-cache without altering either branch.
    git_out(e.repo.path(), &["checkout", "-q", "--detach", &branch1]);
    let merge_status = Command::new("git")
        .current_dir(e.repo.path())
        .args(["merge", "--no-commit", "--no-ff", "--no-edit", &user_tip])
        .status()
        .unwrap();
    assert!(
        !merge_status.success(),
        "expected conflict to record rerere"
    );
    std::fs::write(e.repo.path().join("state.txt"), "rerere-resolved\n").unwrap();
    git_out(e.repo.path(), &["add", "state.txt"]);
    git_out(e.repo.path(), &["commit", "--no-edit", "-q"]);
    git_out(e.repo.path(), &["checkout", "-q", &branch]);
    assert!(
        e.repo.path().join(".git/rr-cache").is_dir(),
        "rr-cache not created"
    );

    e.stand_in(
        "agy",
        &format!(
            "cat state.txt > '{0}/before.txt'; printf 'user\\nrelay\\n' > state.txt",
            rec.path().display()
        ),
    );
    let (code2, out2, err2) = e.run(&[
        "relay",
        "--resume",
        &id1,
        "keep both",
        "--foreground",
        "--accept",
        "grep -q user state.txt && grep -q relay state.txt",
    ]);
    assert_eq!(code2, 0, "stdout:\n{out2}\nstderr:\n{err2}");
    assert!(
        out2.contains(&format!(
            "note: brought in 1 new commit(s) of {branch}; conflicts in state.txt are left for the agent to resolve"
        )),
        "{out2}"
    );
    let before = std::fs::read_to_string(rec.path().join("before.txt")).unwrap();
    assert!(
        before.contains("<<<<<<<") && before.contains(">>>>>>>"),
        "{before}"
    );
    assert!(!before.contains("rerere-resolved"), "{before}");
    let run2 = e.latest_run_json();
    assert_eq!(
        run2["brought_in"]["conflicts"],
        serde_json::json!(["state.txt"])
    );
}

#[test]
fn followup_conflict_does_not_commit_post_checkout_hook_file() {
    let e = Env::new();
    let hooks = e.repo.path().join(".git/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("post-checkout");
    std::fs::write(&hook, "#!/bin/sh\necho secret > .envrc\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    e.stand_in("agy", "echo relay > state.txt");
    let (code1, out1, err1) = e.run(&[
        "relay",
        "change state.txt to relay",
        "--chain",
        "agy",
        "--accept",
        "grep -q relay state.txt",
    ]);
    assert_eq!(code1, 0, "stdout:\n{out1}\nstderr:\n{err1}");
    let id1 = find_id(&out1).to_string();

    std::fs::write(e.repo.path().join("state.txt"), "user\n").unwrap();
    git_out(e.repo.path(), &["add", "state.txt"]);
    git_out(e.repo.path(), &["commit", "-q", "-m", "user edit"]);

    e.stand_in("agy", "printf 'user\\nrelay\\n' > state.txt");
    let (code2, out2, err2) = e.run(&[
        "relay",
        "--resume",
        &id1,
        "keep both",
        "--foreground",
        "--accept",
        "grep -q user state.txt && grep -q relay state.txt",
    ]);
    assert_eq!(code2, 0, "stdout:\n{out2}\nstderr:\n{err2}");
    let run2 = e.latest_run_json();
    assert_eq!(
        run2["brought_in"]["conflicts"],
        serde_json::json!(["state.txt"])
    );
    let new_branch = run2["branch"].as_str().unwrap();
    let files = git_out(
        e.repo.path(),
        &["log", "--name-only", "--format=", new_branch],
    );
    assert!(!files.contains(".envrc"), "{files}");
    let tree = git_out(e.repo.path(), &["ls-tree", "-r", "--name-only", new_branch]);
    assert!(!tree.contains(".envrc"), "{tree}");
}

#[test]
fn codex_login_status_checked_once_on_bare_detached_and_never_with_explicit_chain() {
    let e = Env::new();
    let rec = tempfile::tempdir().unwrap();
    let calls = rec.path().join("codex.calls");
    let release = rec.path().join("release");
    e.stand_in(
        "codex",
        &format!(
            "if [ \"$1\" = login ] && [ \"$2\" = status ]; then\n\
               printf '%s\\n' \"$*\" >> '{}'\n\
               exit 1\n\
             fi\n\
             echo fixed > state.txt\n\
             printf '%s\\n' '{{\"type\":\"thread.started\",\"thread_id\":\"t1\"}}'\n\
             printf '%s\\n' '{{\"type\":\"turn.started\"}}'\n\
             printf '%s\\n' '{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"cached_input_tokens\":0,\"output_tokens\":1,\"reasoning_output_tokens\":0}}}}'",
            calls.display()
        ),
    );
    e.stand_in(
        "claude",
        &format!(
            "while [ ! -f '{}' ]; do sleep 0.1; done\necho fixed > state.txt",
            release.display()
        ),
    );

    // Detached bare run asks `codex login status` once (not twice), picks claude over codex,
    // and notes why right after `where:`.
    let (code, out, err) = e.run(&["relay", "fix state.txt detached"]);
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    let id = find_id(&out).to_string();
    assert!(out.contains(&format!("Started: {id}")), "{out}");
    std::fs::write(&release, "").unwrap();
    let (wcode, wout, werr) = e.run(&["relay-wait", &id, "--max", "30"]);
    assert_eq!(wcode, 3, "stdout:\n{wout}\nstderr:\n{werr}");
    assert_eq!(std::fs::read_to_string(&calls).unwrap(), "login status\n");
    let output_log = std::fs::read_to_string(
        e.data
            .path()
            .join("relay-runs")
            .join(&id)
            .join("output.log"),
    )
    .unwrap();
    assert!(
        output_log.contains(
            "where:  a separate copy of your last commit; your own files stay as they are until you merge\nnote: codex is installed but not signed in, so it comes last (sign in with: codex login)\n"
        ),
        "{output_log}"
    );
    let rec_json = e.latest_run_json();
    assert_eq!(rec_json["chain_from"], "picked");
    assert_eq!(rec_json["chain"], serde_json::json!(["claude", "codex"]));
    assert_eq!(rec_json["stages"][0]["agent"], "claude");

    // Explicit `--chain codex` never asks `codex login status` and never prints the note.
    let _ = std::fs::remove_file(&calls);
    let (code, out, err) = e.run(&[
        "relay",
        "fix state.txt",
        "--chain",
        "codex",
        "--accept",
        "grep -q fixed state.txt",
    ]);
    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        !calls.exists(),
        "explicit --chain must not call login status"
    );
    assert!(
        !out.contains("note: codex is installed but not signed in"),
        "{out}"
    );
    assert_eq!(e.latest_run_json()["stages"][0]["agent"], "codex");

    // After a normal codex stage in the last 24h, a bare run skips `login status`, picks codex,
    // and prints no note.
    let _ = std::fs::remove_file(&calls);
    let (code, out, err) = e.run(&["relay", "fix state.txt again", "--foreground"]);
    assert_eq!(code, 3, "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        !calls.exists(),
        "recent normal codex stage must skip login status"
    );
    assert!(
        !out.contains("note: codex is installed but not signed in"),
        "{out}"
    );
    let rec_json = e.latest_run_json();
    assert_eq!(rec_json["chain"], serde_json::json!(["codex", "claude"]));
    assert_eq!(rec_json["stages"][0]["agent"], "codex");

    // Rejected CODEX_API_KEY: records `codex_api_key: true`, prints the variable hint (never its
    // value), and causes the next bare run with CODEX_API_KEY set to put codex last.
    let secret = "sk-secret-value-never-printed";
    e.stand_in(
        "codex",
        &format!(
            "if [ \"$1\" = login ] && [ \"$2\" = status ]; then\n\
               printf '%s\\n' \"$*\" >> '{}'\n\
               exit 0\n\
             fi\n\
             echo 'unexpected status 401 Unauthorized: invalid key' >&2\n\
             exit 1",
            calls.display()
        ),
    );
    let _ = std::fs::remove_file(&calls);
    let out = e
        .cmd(&[
            "relay",
            "fix state.txt",
            "--chain",
            "codex",
            "--accept",
            "grep -q fixed state.txt",
        ])
        .env("CODEX_API_KEY", secret)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("(codex used CODEX_API_KEY: correct it or unset it)"),
        "{stdout}"
    );
    assert!(!stdout.contains(secret), "{stdout}");
    assert!(!stderr.contains(secret), "{stderr}");
    let rec_json = e.latest_run_json();
    assert_eq!(rec_json["stages"][0]["needs_sign_in"], true, "{rec_json}");
    assert_eq!(rec_json["stages"][0]["codex_api_key"], true, "{rec_json}");
    assert!(
        !serde_json::to_string(&rec_json).unwrap().contains(secret),
        "{rec_json}"
    );

    let out = e
        .cmd(&["relay", "fix state.txt with bad key", "--foreground"])
        .env("CODEX_API_KEY", secret)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !calls.exists(),
        "must not ask login status with CODEX_API_KEY"
    );
    assert!(
        stdout.contains(
            "note: codex could not sign in at its last run, so it comes last (correct or unset CODEX_API_KEY)"
        ),
        "{stdout}"
    );
    assert!(!stdout.contains(secret), "{stdout}");
    let rec_json = e.latest_run_json();
    assert_eq!(rec_json["chain"], serde_json::json!(["claude", "codex"]));
    assert_eq!(rec_json["stages"][0]["agent"], "claude");
}
