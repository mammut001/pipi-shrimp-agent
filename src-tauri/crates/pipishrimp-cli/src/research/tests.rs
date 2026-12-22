use super::*;
use std::cell::RefCell;
use std::process::Command;
use std::sync::atomic::AtomicBool;

fn sh(dir: &Path, cmd: &str) {
    let s = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(s.success(), "{cmd}");
}

/// Repo with `score.txt` = 10 and an eval that prints it.
fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    sh(
        d.path(),
        "git init -q -b main && git config user.email t@t && git config user.name t",
    );
    std::fs::write(d.path().join("score.txt"), "10").unwrap();
    sh(d.path(), "git add -A && git commit -q -m init");
    d
}

fn brief() -> Brief {
    Brief {
        goal: "raise the score".into(),
        eval_cmd: "echo METRIC: $(cat score.txt)".into(),
        metric_prefix: "METRIC".into(),
        direction: Direction::Max,
        min_delta: 0.0,
        patience: 3,
        max_experiments: 20,
        eval_timeout_secs: 30,
        agent_timeout_secs: 30,
        notes: String::new(),
        model: None,
    }
}

/// Writes the next value from a script into score.txt.
struct Script(RefCell<Vec<&'static str>>);
impl Agent for Script {
    fn attempt(&self, wt: &Path, _prompt: &str) -> Result<String> {
        let v = self.0.borrow_mut().remove(0);
        if v == "boom" {
            bail!("model unavailable");
        }
        if v != "same" {
            std::fs::write(wt.join("score.txt"), v)?;
        }
        Ok(format!("thinking...\nAPPROACH: set score to {v}\n"))
    }
}

fn run(repo: &Path, b: &Brief, steps: Vec<&'static str>) -> (Summary, String) {
    let mut out = Vec::new();
    let s = run_loop(
        repo,
        b,
        &Script(RefCell::new(steps)),
        &mut out,
        &AtomicBool::new(false),
    )
    .unwrap();
    (s, String::from_utf8(out).unwrap())
}

#[test]
fn parses_the_last_metric_line() {
    assert_eq!(
        parse_metric("a\nMETRIC: 1.5\nMETRIC=2e-3 trailing", "METRIC"),
        Some(0.002)
    );
    assert_eq!(parse_metric("loss METRIC: -4", "METRIC"), Some(-4.0));
    assert_eq!(parse_metric("METRIC: nan\nnothing", "METRIC"), None);
    assert_eq!(parse_metric("score 3", "METRIC"), None);
}

#[test]
fn keeps_improvements_discards_the_rest_and_never_touches_main() {
    let d = repo();
    let before = git::head(d.path()).unwrap();
    // 12 improves, 11 and the no-op do not (best stays 12), 15 improves again, then 3 flat => plateau.
    let (s, out) = run(
        d.path(),
        &brief(),
        vec!["12", "11", "same", "15", "9", "9", "9"],
    );
    assert_eq!(s.baseline, 10.0);
    assert_eq!(s.best, 15.0);
    assert_eq!(s.best_branch.as_deref(), Some("research/exp-4"));
    assert!(s.stop.starts_with("plateau"), "{}", s.stop);
    assert_eq!(s.experiments, 7);
    assert!(out.contains("Improved (12)"), "{out}");
    assert!(out.contains("NoChange"), "{out}");
    // Only the improving experiments keep a branch; each started from the previous best.
    assert!(git::branch_exists(d.path(), "research/exp-1"));
    assert!(!git::branch_exists(d.path(), "research/exp-2"));
    assert!(git::branch_exists(d.path(), "research/exp-4"));
    // The user's checkout is untouched and no worktree is left behind.
    assert_eq!(git::head(d.path()).unwrap(), before);
    assert_eq!(
        std::fs::read_to_string(d.path().join("score.txt")).unwrap(),
        "10"
    );
    assert_eq!(
        std::fs::read_dir(state_dir(d.path()).join("wt"))
            .unwrap()
            .count(),
        0
    );
    let best = Command::new("git")
        .args(["show", "research/exp-4:score.txt"])
        .current_dir(d.path())
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&best.stdout), "15");
}

#[test]
fn minimising_and_min_delta() {
    let d = repo();
    let mut b = brief();
    b.direction = Direction::Min;
    b.min_delta = 1.0;
    b.patience = 2;
    // 9.5 is only 0.5 better (< delta): not an improvement; 8 is.
    let (s, _) = run(d.path(), &b, vec!["9.5", "8", "7.5", "7.9"]);
    assert_eq!(s.best, 8.0);
    assert_eq!(s.best_branch.as_deref(), Some("research/exp-2"));
}

#[test]
fn agent_errors_count_toward_patience_and_do_not_abort() {
    let d = repo();
    let mut b = brief();
    b.patience = 2;
    let (s, out) = run(d.path(), &b, vec!["boom", "boom"]);
    assert_eq!(s.best, 10.0);
    assert!(out.contains("Failed"), "{out}");
    assert!(s.stop.starts_with("plateau"));
}

#[test]
fn resumes_from_the_log_and_stops_at_max_experiments() {
    let d = repo();
    let mut b = brief();
    b.max_experiments = 2;
    let (s1, _) = run(d.path(), &b, vec!["12", "14"]);
    assert_eq!((s1.experiments, s1.best), (2, 14.0));
    assert!(s1.stop.contains("maxExperiments"), "{}", s1.stop);

    // Second run continues numbering from the log, keeps the old best, no second baseline.
    b.max_experiments = 4;
    let (s2, out) = run(d.path(), &b, vec!["13", "13"]);
    assert_eq!((s2.experiments, s2.best), (4, 14.0));
    assert_eq!(s2.best_branch.as_deref(), Some("research/exp-2"));
    assert!(!out.contains("baseline:"), "{out}");
    let log = load_log(d.path());
    assert_eq!(
        log.iter()
            .filter(|e| e.outcome == Outcome::Baseline)
            .count(),
        1
    );
    assert_eq!(
        log.iter().map(|e| e.n).collect::<Vec<_>>(),
        vec![0, 1, 2, 3, 4]
    );
    assert!(status_text(d.path()).contains("Improved"));
}

#[test]
fn a_brief_without_a_metric_fails_fast() {
    let d = repo();
    let mut b = brief();
    b.eval_cmd = "echo no number here".into();
    let mut out = Vec::new();
    let err = run_loop(
        d.path(),
        &b,
        &Script(RefCell::new(vec![])),
        &mut out,
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(err.to_string().contains("printed no"), "{err}");
}

#[test]
fn eval_timeout_is_a_failed_experiment_not_a_hang() {
    let d = repo();
    let mut b = brief();
    b.eval_cmd = "if [ \"$(cat score.txt)\" = 10 ]; then echo METRIC: 10; else sleep 30; fi".into();
    b.eval_timeout_secs = 1;
    b.patience = 1;
    let t = Instant::now();
    let (s, out) = run(d.path(), &b, vec!["12"]);
    assert!(t.elapsed() < Duration::from_secs(20));
    assert_eq!(s.best, 10.0);
    assert!(out.contains("timed out"), "{out}");
}

#[test]
fn a_failing_eval_is_not_a_measurement_and_bad_bytes_do_not_hide_the_metric() {
    let d = tempfile::tempdir().unwrap();
    let cancel = AtomicBool::new(false);
    let mut b = brief();
    // the eval's own non-zero verdict ("3 tests failed") is still a measurement
    b.eval_cmd = "echo METRIC: 3; exit 3".into();
    assert_eq!(
        run_eval(d.path(), &b, &d.path().join("e0.log"), &cancel).unwrap(),
        Some(3.0)
    );
    // a crash is not
    for (i, cmd) in ["echo METRIC: 99; exit 127", "echo METRIC: 99; kill -9 $$"]
        .iter()
        .enumerate()
    {
        b.eval_cmd = (*cmd).into();
        let err = run_eval(d.path(), &b, &d.path().join(format!("c{i}.log")), &cancel).unwrap_err();
        assert!(err.to_string().contains("crashed"), "{cmd}: {err}");
    }
    // a stray invalid byte before the metric line
    b.eval_cmd = "printf 'warn \\377\\n'; echo METRIC: 7".into();
    let m = run_eval(d.path(), &b, &d.path().join("e2.log"), &cancel).unwrap();
    assert_eq!(m, Some(7.0));
}

#[test]
fn a_huge_eval_timeout_in_a_brief_does_not_panic() {
    let d = tempfile::tempdir().unwrap();
    let cancel = AtomicBool::new(false);
    let mut b = brief();
    b.eval_cmd = "echo METRIC: 5".into();
    b.eval_timeout_secs = u64::MAX;
    assert_eq!(
        run_eval(d.path(), &b, &d.path().join("t.log"), &cancel).unwrap(),
        Some(5.0)
    );
}

#[test]
fn brief_roundtrips_and_validates() {
    let b = Brief::template();
    let json = serde_json::to_string(&b).unwrap();
    assert!(json.contains("evalCmd"));
    let back: Brief = serde_json::from_str(&json).unwrap();
    assert_eq!(back, b);
    let minimal: Brief =
        serde_json::from_str(r#"{"goal":"g","evalCmd":"x","direction":"min"}"#).unwrap();
    assert_eq!(minimal.patience, 5);
    assert_eq!(minimal.metric_prefix, "METRIC");
    let mut bad = minimal.clone();
    bad.patience = 0;
    assert!(bad.validate().is_err());
}

#[test]
fn parse_metric_edge_cases() {
    // the prefix must start a word
    assert_eq!(parse_metric("XMETRIC: 3\nsubMETRIC=4", "METRIC"), None);
    // the last occurrence decides, even when it is not a number
    assert_eq!(parse_metric("METRIC: 5\nMETRIC: nan", "METRIC"), None);
    assert_eq!(parse_metric("METRIC: nan\nMETRIC: 5", "METRIC"), Some(5.0));
    assert_eq!(parse_metric("METRIC: inf", "METRIC"), None);
    // an empty prefix never loops
    assert_eq!(parse_metric("anything", ""), None);
}

#[test]
fn empty_metric_prefix_is_rejected() {
    let mut b = brief();
    b.metric_prefix = " ".into();
    assert!(b.validate().is_err());
}

#[test]
fn commit_failures_become_failed_experiments_and_leave_nothing_behind() {
    let d = repo();
    // A pre-commit-style failure the harness cannot skip: make `git commit` itself fail.
    sh(d.path(), "git config user.useConfigOnly true");
    sh(d.path(), "mkdir -p .git/hooks");
    let (s, out) = {
        // The agent's change cannot be committed because the index is locked.
        struct Locker;
        impl Agent for Locker {
            fn attempt(&self, wt: &Path, _p: &str) -> Result<String> {
                std::fs::write(wt.join("score.txt"), "99")?;
                // Lock the worktree's index so `git add`/`git commit` fail.
                let gitdir = std::fs::read_to_string(wt.join(".git"))?;
                let gitdir = gitdir
                    .trim()
                    .trim_start_matches("gitdir:")
                    .trim()
                    .to_string();
                std::fs::write(Path::new(&gitdir).join("index.lock"), "")?;
                Ok("APPROACH: set 99".into())
            }
        }
        let mut out = Vec::new();
        let mut b = brief();
        b.patience = 1;
        let s = run_loop(d.path(), &b, &Locker, &mut out, &AtomicBool::new(false)).unwrap();
        (s, String::from_utf8(out).unwrap())
    };
    assert_eq!(s.best, 10.0);
    assert!(out.contains("commit failed"), "{out}");
    assert!(!git::branch_exists(d.path(), "research/exp-1"));
    assert_eq!(
        std::fs::read_dir(state_dir(d.path()).join("wt"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn never_reuses_the_number_of_a_surviving_branch() {
    let d = repo();
    sh(d.path(), "git branch research/exp-7");
    let (s, _) = run(d.path(), &brief(), vec!["12", "same", "same", "same"]);
    assert_eq!(s.best_branch.as_deref(), Some("research/exp-8"));
    assert!(
        git::branch_exists(d.path(), "research/exp-7"),
        "kept work is never deleted"
    );
}

#[test]
fn an_interrupt_mid_experiment_is_not_logged_and_does_not_burn_patience() {
    let d = repo();
    let cancel = AtomicBool::new(false);
    struct CancelsItself<'a>(&'a AtomicBool);
    impl Agent for CancelsItself<'_> {
        fn attempt(&self, wt: &Path, _p: &str) -> Result<String> {
            std::fs::write(wt.join("score.txt"), "50")?;
            self.0.store(true, Ordering::SeqCst);
            Ok("APPROACH: x".into())
        }
    }
    let mut out = Vec::new();
    let s = run_loop(
        d.path(),
        &brief(),
        &CancelsItself(&cancel),
        &mut out,
        &cancel,
    )
    .unwrap();
    assert_eq!(s.stop, "interrupted");
    assert_eq!(s.experiments, 0);
    assert_eq!(load_log(d.path()).len(), 1, "only the baseline is logged");
    assert!(!git::branch_exists(d.path(), "research/exp-1"));
}

#[test]
fn a_repository_without_commits_gets_a_clear_error() {
    let d = tempfile::tempdir().unwrap();
    sh(d.path(), "git init -q -b main");
    let mut out = Vec::new();
    let err = run_loop(
        d.path(),
        &brief(),
        &Script(RefCell::new(vec![])),
        &mut out,
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(err.to_string().contains("no commits"), "{err}");
}

#[cfg(unix)]
mod exe_agent {
    use super::*;
    use std::sync::Arc;

    /// A stand-in for `pipishrimp run`: a script that ignores its arguments.
    fn script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("fake-agent.sh");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn agent(exe: PathBuf, timeout_secs: u64, cancel: Arc<AtomicBool>) -> ExeAgent {
        ExeAgent {
            model: None,
            timeout_secs,
            cancel,
            exe: Some(exe),
        }
    }

    #[test]
    fn returns_what_the_agent_printed_and_runs_in_the_worktree() {
        let d = tempfile::tempdir().unwrap();
        let exe = script(
            d.path(),
            "echo working; echo 'APPROACH: touched a file'; touch marker",
        );
        let wt = tempfile::tempdir().unwrap();
        let out = agent(exe, 10, Arc::new(AtomicBool::new(false)))
            .attempt(wt.path(), "prompt")
            .unwrap();
        assert!(out.contains("APPROACH: touched a file"), "{out}");
        assert!(wt.path().join("marker").exists(), "cwd is the worktree");
    }

    #[test]
    fn a_failing_agent_reports_its_last_stderr_line() {
        let d = tempfile::tempdir().unwrap();
        let exe = script(
            d.path(),
            "echo 'warming up' >&2; echo 'model unavailable' >&2; exit 3",
        );
        let wt = tempfile::tempdir().unwrap();
        let err = agent(exe, 10, Arc::new(AtomicBool::new(false)))
            .attempt(wt.path(), "p")
            .unwrap_err()
            .to_string();
        assert!(err.contains("model unavailable"), "{err}");
    }

    #[test]
    fn an_agent_that_errors_after_editing_is_still_judged_by_the_metric() {
        let d = tempfile::tempdir().unwrap();
        let exe = script(
            d.path(),
            "echo 12 > score.txt; echo 'connection closed' >&2; exit 1",
        );
        let repo = repo();
        let mut b = brief();
        b.max_experiments = 1;
        let mut out = Vec::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let s = run_loop(
            repo.path(),
            &b,
            &agent(exe, 10, cancel.clone()),
            &mut out,
            &cancel,
        )
        .unwrap();
        // Its edit raised the score, so it is kept even though the process exited non-zero.
        assert_eq!(s.best, 12.0);
        assert_eq!(s.best_branch.as_deref(), Some("research/exp-1"));
    }

    #[test]
    fn a_hung_agent_is_killed_with_everything_it_started() {
        let d = tempfile::tempdir().unwrap();
        // The grandchild writes a heartbeat file; once killed the file stops growing.
        let exe = script(
            d.path(),
            "(while true; do echo x >> beat; sleep 0.1; done) &\nsleep 30",
        );
        let wt = tempfile::tempdir().unwrap();
        let t = Instant::now();
        let err = agent(exe, 1, Arc::new(AtomicBool::new(false)))
            .attempt(wt.path(), "p")
            .unwrap_err()
            .to_string();
        assert!(err.contains("timed out"), "{err}");
        assert!(t.elapsed() < Duration::from_secs(10));
        let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let beat = wt.path().join("beat");
        std::thread::sleep(Duration::from_millis(400));
        let before = size(&beat);
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(
            before,
            size(&beat),
            "the background process must be dead too"
        );
    }

    /// SIGKILL would leave the agent no chance to stop its commands, which have sessions of
    /// their own.
    #[test]
    fn a_stopped_agent_is_asked_to_stop_before_it_is_killed() {
        let d = tempfile::tempdir().unwrap();
        let exe = script(
            d.path(),
            "trap 'touch asked; exit 143' TERM\nsleep 30 &\nwait",
        );
        let wt = tempfile::tempdir().unwrap();
        let err = agent(exe, 1, Arc::new(AtomicBool::new(false)))
            .attempt(wt.path(), "p")
            .unwrap_err()
            .to_string();
        assert!(err.contains("timed out"), "{err}");
        assert!(wt.path().join("asked").exists());
    }

    #[test]
    fn an_agent_that_ignores_the_request_is_killed_after_the_grace() {
        let d = tempfile::tempdir().unwrap();
        let exe = script(d.path(), "trap '' TERM\nsleep 30");
        let wt = tempfile::tempdir().unwrap();
        let t = Instant::now();
        agent(exe, 1, Arc::new(AtomicBool::new(false)))
            .attempt(wt.path(), "p")
            .unwrap_err();
        assert!(t.elapsed() < Duration::from_secs(10));
    }

    /// The signal paths stop all agents at once (`stop_groups` is what `kill_live_agents` does
    /// without ending the whole test process).
    #[test]
    fn stopping_all_groups_asks_each_of_them_first() {
        use std::os::unix::process::CommandExt;
        let d = tempfile::tempdir().unwrap();
        let start = |name: &str, on_term: &str| {
            let child = Command::new("sh")
                .arg("-c")
                .arg(format!(
                    "trap '{on_term}' TERM; touch {name}.ready; sleep 30 & wait; sleep 30"
                ))
                .current_dir(d.path())
                .process_group(0)
                .spawn()
                .unwrap();
            let ready = d.path().join(format!("{name}.ready"));
            let t = Instant::now();
            while !ready.exists() {
                assert!(t.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(20));
            }
            child
        };
        let mut polite = start("a", "touch a.asked; exit 0");
        let mut stubborn = start("b", "touch b.asked");
        let t = Instant::now();
        stop_groups(&[polite.id(), stubborn.id()], Duration::from_secs(1));
        assert!(t.elapsed() < Duration::from_secs(5));
        polite.wait().unwrap();
        assert!(!stubborn.wait().unwrap().success());
        assert!(d.path().join("a.asked").exists());
        assert!(d.path().join("b.asked").exists());
    }

    #[test]
    fn cancelling_stops_the_agent_promptly() {
        let d = tempfile::tempdir().unwrap();
        let exe = script(d.path(), "sleep 30");
        let wt = tempfile::tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            flag.store(true, Ordering::SeqCst);
        });
        let t = Instant::now();
        let err = agent(exe, 60, cancel)
            .attempt(wt.path(), "p")
            .unwrap_err()
            .to_string();
        assert!(err.contains("cancelled"), "{err}");
        assert!(t.elapsed() < Duration::from_secs(5));
    }
}

#[test]
fn the_prompt_shows_the_output_of_the_last_eval_and_the_history() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("eval-baseline.log"),
        "epoch 1 loss 0.9\n\nepoch 2 loss 0.7\nMETRIC: 18\n",
    )
    .unwrap();
    let baseline = Entry {
        n: 0,
        outcome: Outcome::Baseline,
        metric: Some(18.0),
        commit: Some("c0".into()),
        branch: None,
        summary: "baseline".into(),
        secs: 1,
        metric_id: None,
        goal: None,
    };
    let (from, tail) = last_eval_tail(d.path(), std::slice::from_ref(&baseline)).unwrap();
    assert_eq!(from, 0);
    assert!(
        tail.contains("epoch 2 loss 0.7") && !tail.contains("\n\n"),
        "{tail}"
    );
    let p = build_prompt(
        &brief(),
        std::slice::from_ref(&baseline),
        18.0,
        1,
        Some(&(from, tail)),
    );
    assert!(p.contains("OUTPUT OF THE LAST EVAL (the baseline"), "{p}");
    assert!(p.contains("epoch 2 loss 0.7"));

    // experiment logs are picked by the last entry's number; no log -> no section
    let e1 = Entry {
        n: 1,
        outcome: Outcome::NoGain,
        metric: Some(17.0),
        ..baseline.clone()
    };
    // experiment #1 has no eval log of its own: fall back to the baseline's, or nothing
    assert_eq!(
        last_eval_tail(d.path(), &[baseline.clone(), e1.clone()])
            .unwrap()
            .0,
        0
    );
    assert!(last_eval_tail(d.path(), std::slice::from_ref(&e1)).is_none());
    std::fs::write(d.path().join("eval-1.log"), "x".repeat(4000)).unwrap();
    let (n, tail) = last_eval_tail(d.path(), &[baseline, e1]).unwrap();
    assert_eq!(n, 1);
    assert!(
        tail.chars().count() <= 1501,
        "long output is cut to its end"
    );
    assert!(build_prompt(&brief(), &[], 18.0, 1, None)
        .find("OUTPUT OF THE LAST EVAL")
        .is_none());
}

#[test]
fn a_new_eval_gets_a_new_baseline_and_its_own_experiment_budget() {
    let d = repo();
    let mut b = brief();
    b.patience = 1;
    b.max_experiments = 2;
    let (s1, _) = run(d.path(), &b, vec!["12", "9"]);
    assert_eq!((s1.experiments, s1.best), (2, 12.0));

    b.eval_cmd = "echo METRIC: $((100 - $(cat score.txt)))".into();
    b.direction = Direction::Min;
    let (s2, out) = run(d.path(), &b, vec!["20", "15"]);
    assert_eq!((s2.baseline, s2.best), (90.0, 80.0), "{out}");
    assert_eq!(s2.experiments, 2, "{out}");
    // numbered above the branch the first run kept
    assert_eq!(s2.best_branch.as_deref(), Some("research/exp-2"));
    assert!(out.contains("old log is now log-"), "{out}");
    let dir = state_dir(d.path());
    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|f| f.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(names.iter().any(|n| n.starts_with("log-")), "{names:?}");
    assert!(names.iter().any(|n| n.starts_with("old-")), "{names:?}");
}

#[test]
fn a_mistyped_eval_keeps_the_log_until_it_gives_a_number() {
    let d = repo();
    let mut b = brief();
    b.patience = 1;
    b.max_experiments = 2;
    run(d.path(), &b, vec!["12", "9"]);
    let before = load_log(d.path());

    let mut typo = b.clone();
    typo.metric_prefix = "METRlC".into();
    let cancel = AtomicBool::new(false);
    let err = run_loop(
        d.path(),
        &typo,
        &Script(RefCell::new(vec![])),
        &mut Vec::new(),
        &cancel,
    )
    .unwrap_err();
    assert!(err.to_string().contains("baseline-new.log"), "{err}");
    assert_eq!(load_log(d.path()), before);
    assert!(state_dir(d.path()).join("eval-baseline.log").exists());

    let (s, out) = run(d.path(), &b, vec![]);
    assert_eq!(s.best, 12.0, "{out}");
    assert!(!out.contains("baseline:"), "{out}");
}

#[test]
fn going_back_to_an_earlier_metric_restores_its_log() {
    let d = repo();
    let mut b = brief();
    b.patience = 1;
    b.max_experiments = 2;
    run(d.path(), &b, vec!["12", "9"]);
    let before = load_log(d.path());

    let mut wrong = b.clone();
    wrong.direction = Direction::Min;
    run(d.path(), &wrong, vec!["11"]);
    assert_ne!(load_log(d.path()), before);

    let (s, out) = run(d.path(), &b, vec![]);
    assert_eq!(s.best, 12.0, "{out}");
    assert_eq!(s.best_branch.as_deref(), Some("research/exp-1"));
    assert!(!out.contains("baseline:"), "{out}");
    assert_eq!(load_log(d.path()), before);
}

#[test]
fn experiments_of_another_metric_do_not_use_up_max_experiments() {
    let d = repo();
    let mut a = brief();
    a.patience = 1;
    a.max_experiments = 3;
    run(d.path(), &a, vec!["9"]);

    let mut other = a.clone();
    other.direction = Direction::Min;
    other.patience = 5;
    let (s, out) = run(d.path(), &other, vec!["same", "same", "8"]);
    assert_eq!(s.best_branch.as_deref(), Some("research/exp-3"), "{out}");

    a.patience = 10;
    let (s, out) = run(d.path(), &a, vec!["same", "same"]);
    assert_eq!(s.experiments, 3, "{out}");
    assert!(s.stop.contains("maxExperiments"), "{out}");
}

#[cfg(unix)]
#[test]
fn an_eval_that_exits_takes_its_background_processes_along() {
    let d = tempfile::tempdir().unwrap();
    let mut b = brief();
    b.eval_cmd = "(i=0; while [ $i -lt 100 ]; do echo x >> beat; sleep 0.1; i=$((i+1)); done) \
                  >/dev/null 2>&1 & sleep 0.3; echo METRIC: 1"
        .into();
    let m = run_eval(
        d.path(),
        &b,
        &d.path().join("eval.log"),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(m, Some(1.0));
    let size = || std::fs::metadata(d.path().join("beat")).map_or(0, |m| m.len());
    std::thread::sleep(Duration::from_millis(300));
    let before = size();
    assert!(before > 0, "the background process never ran");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(before, size(), "the background process is still running");
}

#[test]
fn a_new_goal_keeps_the_best_and_restarts_patience() {
    let d = repo();
    let mut b = brief();
    b.patience = 2;
    run(d.path(), &b, vec!["12", "9", "9"]);
    b.goal = "raise it another way".into();
    b.notes = "tweaked".into();
    let (s, out) = run(d.path(), &b, vec!["9", "9"]);
    assert_eq!((s.experiments, s.best), (5, 12.0), "{out}");
    assert!(!out.contains("baseline:"), "{out}");
}

#[test]
fn a_log_without_a_metric_id_still_resumes() {
    let d = repo();
    let mut b = brief();
    b.max_experiments = 1;
    run(d.path(), &b, vec!["12"]);
    let old: String = load_log(d.path())
        .into_iter()
        .map(|mut e| {
            e.metric_id = None;
            e.goal = None;
            serde_json::to_string(&e).unwrap() + "\n"
        })
        .collect();
    std::fs::write(state_dir(d.path()).join("log.jsonl"), old).unwrap();
    b.max_experiments = 2;
    let (s, out) = run(d.path(), &b, vec!["13"]);
    assert_eq!((s.experiments, s.best), (2, 13.0));
    assert!(!out.contains("baseline:"), "{out}");
}

#[test]
fn a_longer_word_or_prose_does_not_lose_the_metric() {
    let m = parse_metric;
    assert_eq!(
        m("accuracy: 0.93\naccuracy_top5: 0.99", "accuracy"),
        Some(0.93)
    );
    assert_eq!(m("METRIC: 0.93\nMETRICS written", "METRIC"), Some(0.93));
    assert_eq!(
        m("METRIC: 0.93\nMETRIC written to out.json", "METRIC"),
        Some(0.93)
    );
    assert_eq!(
        m("accuracy: 0.93\naccuracy top5: 0.99", "accuracy"),
        Some(0.93)
    );
    assert_eq!(m("accuracy:0.93", "accuracy:"), Some(0.93));
    assert_eq!(m("accuracy:1\naccuracy: nan", "accuracy:"), None);
}

#[test]
fn thousands_separators_are_part_of_the_number() {
    let m = |t| parse_metric(t, "METRIC");
    assert_eq!(m("METRIC: 12,345 ops/s"), Some(12345.0));
    assert_eq!(m("METRIC: -1,234,567.5"), Some(-1234567.5));
    assert_eq!(m("METRIC: 0.93,120"), Some(0.93));
    assert_eq!(m("METRIC: 0.93, 0.5"), Some(0.93));
    assert_eq!(m("METRIC: 12,3456"), Some(12.0));
    assert_eq!(m("METRIC: 1234,567"), Some(1234.0));
    assert_eq!(m("METRIC: 0,500"), Some(0.0));
}

#[test]
fn the_ideation_prompt_names_the_brief_at_the_repository_root() {
    let p = ideation_prompt(Some(Path::new("/work/repo")));
    let at = brief_path(Path::new("/work/repo"));
    assert!(p.contains(&format!("`{}`", at.display())), "{p}");
    assert!(!p.contains("`.pipishrimp/research/brief.json`"), "{p}");
    assert_eq!(ideation_prompt(None), IDEATION_PROMPT);
}
