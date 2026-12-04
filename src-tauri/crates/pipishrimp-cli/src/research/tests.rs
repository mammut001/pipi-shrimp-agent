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
