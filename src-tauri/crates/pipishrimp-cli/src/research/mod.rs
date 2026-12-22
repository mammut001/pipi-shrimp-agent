//! `pipishrimp research`: an autonomous improve-until-plateau loop.
//!
//! The user (usually after a chat via `/research`) writes a *brief*: a goal, a
//! command that prints `METRIC: <number>`, and when to stop. The loop then
//! repeats, until the metric stops improving:
//!
//! 1. branch a fresh git worktree off the best commit so far,
//! 2. let the agent make ONE change there (it never sees the eval result of
//!    its own run; the CLI runs the eval itself),
//! 3. run the eval; keep the branch if the metric improved, otherwise throw
//!    the worktree and branch away and start again from the best commit.
//!
//! Your checkout is never touched. Every kept experiment is a branch
//! `research/exp-N`; state lives in `.pipishrimp/research/` (resumable).

pub mod git;

/// What `/research` sends: the agent helps shape the brief, then writes it.
pub const IDEATION_PROMPT: &str = r#"We are going to set up an autonomous research run for the project in the current directory. Your job now is ONLY to help me decide the setup; do not start optimising.

1. Look around first (README, code, any papers/notes/data I point to; read PDFs with `pdf_read`, look papers up with `arxiv_search`) and summarise in a few lines what you understand the project to be.
2. Ask me at most three short questions at a time, only what you cannot infer, and propose a default for each so I can just say "defaults":
   - the goal: what exactly should get better?
   - the metric and how to measure it: a single command that runs one experiment and prints a line `METRIC: <number>` (propose one and offer to write it, e.g. an eval script). Is higher or lower better?
   - how long one evaluation may take, what is out of bounds (files not to touch, budget), and ideas from the papers or my own experience worth trying.
   - when to stop: how many experiments in a row without improvement count as a plateau (default 5) and a hard cap (default 50).
3. When we both agree there is enough to start, write `.pipishrimp/research/brief.json` with this shape and show it to me:
   {"goal": "...", "evalCmd": "...", "metricPrefix": "METRIC", "direction": "max" | "min", "minDelta": 0, "patience": 5, "maxExperiments": 50, "evalTimeoutSecs": 1800, "notes": "constraints, files in scope, key findings from the papers"}
   Put everything the experiment agents need to know into `notes`; they will not see this conversation.
4. Finish by telling me to run `pipishrimp research run` (it works in separate git worktrees and never touches my checkout)."#;

/// [`IDEATION_PROMPT`] with the brief's full path: `research run` looks for it at the repository
/// root, while the chat's tools resolve a relative path in whatever subfolder the chat is in.
pub fn ideation_prompt(repo: Option<&Path>) -> String {
    let Some(repo) = repo else {
        return IDEATION_PROMPT.to_string();
    };
    let at = format!("`{}`", brief_path(repo).display());
    let prompt = IDEATION_PROMPT.replace("`.pipishrimp/research/brief.json`", &at);
    format!("{prompt}\n\n`evalCmd` runs from the repository root of a fresh git worktree: write its paths relative to that root, not to the current folder.")
}

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Max,
    Min,
}

fn d_prefix() -> String {
    "METRIC".into()
}
fn d_patience() -> u32 {
    5
}
fn d_max() -> u32 {
    50
}
fn d_timeout() -> u64 {
    1800
}
fn d_agent_timeout() -> u64 {
    3600
}

/// `.pipishrimp/research/brief.json`
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Brief {
    /// What to improve, in plain words.
    pub goal: String,
    /// Run in each experiment worktree; must print `<metricPrefix>: <number>`.
    pub eval_cmd: String,
    #[serde(default = "d_prefix")]
    pub metric_prefix: String,
    pub direction: Direction,
    /// Minimum change that counts as an improvement.
    #[serde(default)]
    pub min_delta: f64,
    /// Stop after this many experiments in a row without improvement.
    #[serde(default = "d_patience")]
    pub patience: u32,
    #[serde(default = "d_max")]
    pub max_experiments: u32,
    #[serde(default = "d_timeout")]
    pub eval_timeout_secs: u64,
    /// One experiment's agent step may take at most this long.
    #[serde(default = "d_agent_timeout")]
    pub agent_timeout_secs: u64,
    /// Constraints, files in scope, what the papers said: given to every experiment.
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub model: Option<String>,
}

impl Brief {
    pub fn template() -> Self {
        Self {
            goal: "describe what to improve".into(),
            eval_cmd: "python eval.py   # must print: METRIC: <number>".into(),
            metric_prefix: d_prefix(),
            direction: Direction::Max,
            min_delta: 0.0,
            patience: d_patience(),
            max_experiments: d_max(),
            eval_timeout_secs: d_timeout(),
            agent_timeout_secs: d_agent_timeout(),
            notes: String::new(),
            model: None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.goal.trim().is_empty() || self.eval_cmd.trim().is_empty() {
            bail!("brief needs a goal and an evalCmd");
        }
        if self.patience == 0 || self.max_experiments == 0 {
            bail!("patience and maxExperiments must be at least 1");
        }
        if self.metric_prefix.trim().is_empty() {
            bail!("metricPrefix must not be empty");
        }
        Ok(())
    }

    /// Metrics are comparable only while these stay the same; the other fields are ones people
    /// tweak to resume a run.
    fn metric_id(&self) -> String {
        serde_json::json!([self.eval_cmd, self.metric_prefix, self.direction]).to_string()
    }

    fn better(&self, new: f64, best: f64) -> bool {
        match self.direction {
            Direction::Max => new > best + self.min_delta,
            Direction::Min => new < best - self.min_delta,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Baseline,
    Improved,
    NoGain,
    NoChange,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub n: u32,
    pub outcome: Outcome,
    pub metric: Option<f64>,
    pub commit: Option<String>,
    pub branch: Option<String>,
    pub summary: String,
    pub secs: u64,
    /// What the metric means ([`Brief::metric_id`]); missing in older logs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metric_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
}

pub fn state_dir(repo: &Path) -> PathBuf {
    repo.join(".pipishrimp").join("research")
}

pub fn brief_path(repo: &Path) -> PathBuf {
    state_dir(repo).join("brief.json")
}

pub fn load_brief(repo: &Path) -> Result<Brief> {
    let p = brief_path(repo);
    let raw = std::fs::read_to_string(&p).with_context(|| {
        format!(
            "no brief at {} (run `pipishrimp research init`, or chat with /research)",
            p.display()
        )
    })?;
    let b: Brief = serde_json::from_str(&raw)
        .map_err(|e| anyhow::anyhow!("{} is not a valid brief: {e}", p.display()))?;
    b.validate()?;
    Ok(b)
}

pub fn load_log(repo: &Path) -> Vec<Entry> {
    read_log(&state_dir(repo).join("log.jsonl"))
}

fn read_log(path: &Path) -> Vec<Entry> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn append_log(repo: &Path, e: &Entry) -> Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(state_dir(repo).join("log.jsonl"))?;
    writeln!(f, "{}", serde_json::to_string(e)?)?;
    Ok(())
}

/// The last `<prefix>: <number>` (or `=`) in `text`; the prefix must start a word. When the
/// last occurrence is not a finite number the result is `None` (a later `METRIC: nan` is not
/// papered over by an earlier good value).
pub fn parse_metric(text: &str, prefix: &str) -> Option<f64> {
    if prefix.is_empty() {
        return None;
    }
    let mut found = None;
    for line in text.lines() {
        let mut from = 0;
        while let Some(i) = line[from..].find(prefix) {
            let at = from + i;
            from = at + prefix.len();
            let word_start = line[..at]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric() && c != '_');
            // `accuracy_top5` is not `accuracy`; a prefix like `accuracy:` ends itself.
            let is_word = |c: char| c.is_alphanumeric() || c == '_';
            let longer_word =
                prefix.ends_with(is_word) && line[from..].chars().next().is_some_and(is_word);
            if !word_start || longer_word {
                continue;
            }
            let rest = line[from..].trim_start_matches([' ', '\t', ':', '=']);
            let separated = prefix.ends_with([':', '='])
                || line[from..line.len() - rest.len()].contains([':', '=']);
            let ungrouped = ungroup_thousands(rest);
            let tok: String = ungrouped
                .as_deref()
                .unwrap_or(rest)
                .chars()
                .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E'))
                .collect();
            let value = tok.parse::<f64>().ok();
            // Prose such as `METRIC written to out.json` is not a measurement.
            if value.is_none() && !separated {
                continue;
            }
            found = value.filter(|v| v.is_finite());
        }
    }
    found
}

/// `12,345.6 ops` as `12345.6 ops`; `None` unless the text starts with a number grouped in
/// threes, so other commas (`0.93,120`, `0.93, 0.5`) still end the number.
fn ungroup_thousands(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let digits = |from: usize| b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    let sign = usize::from(matches!(b.first(), Some(b'+' | b'-')));
    let lead = digits(sign);
    if !(1..=3).contains(&lead) || b[sign] == b'0' {
        return None;
    }
    let mut end = sign + lead;
    while b.get(end) == Some(&b',') && digits(end + 1) == 3 {
        end += 4;
    }
    (end > sign + lead).then(|| s[..end].replace(',', "") + &s[end..])
}

/// Runs one experiment's edit step inside a worktree.
pub trait Agent {
    /// Returns the agent's final message (its last line becomes the summary).
    fn attempt(&self, worktree: &Path, prompt: &str) -> Result<String>;
}

/// A scratch directory removed on drop.
struct TmpDir(PathBuf);

impl TmpDir {
    fn new() -> Result<Self> {
        // pid + clock + a counter: unique even for two calls in the same microsecond.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!(
            "pipishrimp-agent-{}-{nanos}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p)?;
        Ok(Self(p))
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Process groups of the agents running now, so a host that is about to exit can take them
/// down: each agent sits in its own group (a timeout kills it whole), which a signal sent to
/// this process never reaches.
static LIVE_AGENTS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

/// How long an agent gets to stop its own commands after SIGTERM, before SIGKILL. They run in
/// sessions of their own, so only the agent can end them. Below the 3 s the chat waits on quit.
const AGENT_GRACE: Duration = Duration::from_secs(2);

/// Set once [`kill_live_agents`] has run: nothing new is started, and the run goes no further.
static STOPPING: AtomicBool = AtomicBool::new(false);

/// Stop every running agent and eval with everything it started. Call only when about to exit.
pub fn kill_live_agents() {
    STOPPING.store(true, Ordering::SeqCst);
    let pids: Vec<u32> = LIVE_AGENTS.lock().map(|g| g.clone()).unwrap_or_default();
    stop_groups(&pids, AGENT_GRACE);
}

/// SIGTERM all the process groups, wait once for them to end, then SIGKILL all of them.
fn stop_groups(pids: &[u32], grace: Duration) {
    #[cfg(unix)]
    {
        let signal = |pid: u32, sig: i32| {
            // SAFETY: plain kill(2) on a process group this module created (pgid == pid).
            unsafe { libc::kill(-(pid as i32), sig) == 0 }
        };
        for &pid in pids {
            signal(pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + grace;
        // Signal 0 only asks whether anything is left in the group.
        while pids.iter().any(|&pid| signal(pid, 0)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        for &pid in pids {
            signal(pid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = (pids, grace);
}

/// Parks the thread running the loop while the process is on its way out, so that an agent ended
/// by [`kill_live_agents`] is not judged, logged or followed by another.
fn hold_if_stopping() {
    while STOPPING.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Registers an agent for [`kill_live_agents`] until dropped.
struct LiveAgent(u32);
impl LiveAgent {
    /// Spawn `cmd` and register it, in one step as far as [`kill_live_agents`] can see.
    fn spawn(cmd: &mut Command) -> std::io::Result<(std::process::Child, Self)> {
        loop {
            hold_if_stopping();
            let mut live = LIVE_AGENTS.lock().unwrap_or_else(|e| e.into_inner());
            if STOPPING.load(Ordering::SeqCst) {
                continue;
            }
            let child = cmd.spawn()?;
            live.push(child.id());
            let agent = Self(child.id());
            return Ok((child, agent));
        }
    }
}
impl Drop for LiveAgent {
    fn drop(&mut self) {
        if let Ok(mut g) = LIVE_AGENTS.lock() {
            g.retain(|p| *p != self.0);
        }
    }
}

/// The real agent: `pipishrimp run` as a child process (own process group) with the worktree as
/// cwd. Killed with its whole group on timeout or when the run is cancelled.
pub struct ExeAgent {
    pub model: Option<String>,
    pub timeout_secs: u64,
    pub cancel: std::sync::Arc<AtomicBool>,
    /// The program to run; `None` = this executable (`pipishrimp run ...`). Tests substitute a script.
    pub exe: Option<PathBuf>,
}

impl Agent for ExeAgent {
    fn attempt(&self, worktree: &Path, prompt: &str) -> Result<String> {
        let exe = match &self.exe {
            Some(e) => e.clone(),
            None => std::env::current_exe()?,
        };
        let mut cmd = Command::new(exe);
        cmd.arg("run")
            .arg(prompt)
            .arg("--quiet")
            .args(["--permission-mode", "allow-all"]);
        if let Some(m) = &self.model {
            cmd.args(["--model", m]);
        }
        // Output goes to files so a chatty agent can never block on a full pipe.
        let tmp = TmpDir::new()?;
        let out_path = tmp.0.join("stdout");
        let err_path = tmp.0.join("stderr");
        cmd.current_dir(worktree)
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(&out_path)?)
            .stderr(std::fs::File::create(&err_path)?);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        // ETXTBSY (os error 26): a script that was just written can still be held open for writing
        // by a concurrently forked process. It clears within milliseconds, so retry briefly.
        let mut tries = 0;
        let (mut child, _live) = loop {
            match LiveAgent::spawn(&mut cmd) {
                Err(e) if e.raw_os_error() == Some(26) && tries < 10 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(50));
                }
                other => break other?,
            }
        };
        let deadline = Instant::now() + Duration::from_secs(self.timeout_secs.min(MAX_RUN_SECS));
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if self.cancel.load(Ordering::SeqCst) {
                stop_agent(&mut child);
                bail!("agent cancelled");
            }
            if Instant::now() >= deadline {
                stop_agent(&mut child);
                bail!("agent timed out after {}s", self.timeout_secs);
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        hold_if_stopping();
        let text = std::fs::read_to_string(&out_path).unwrap_or_default();
        if !status.success() {
            let err = std::fs::read_to_string(&err_path).unwrap_or_default();
            let why = err.lines().last().unwrap_or("");
            // The metric, not the agent's exit code, decides whether its edits are kept: a run
            // cut off at its final message (dropped connection) may already have made the
            // improving change, and discarding that would also burn a patience step.
            if git::is_dirty(worktree) {
                return Ok(format!(
                    "[the agent ended with an error ({status}): {why}]\n{text}"
                ));
            }
            bail!("agent run failed ({status}): {why}");
        }
        Ok(text)
    }
}

/// Ask an agent to stop, so that it takes its commands down, and kill what is left of its group.
fn stop_agent(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // SAFETY: plain kill(2) on the process group of a child not yet reaped (pgid == pid).
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGTERM);
        }
        let deadline = Instant::now() + AGENT_GRACE;
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    kill_group(child);
}

/// Kill the child and everything in its process group, then reap it.
fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Longest an agent or an eval may run (a week); a larger number in a brief is read as this (adding it
/// to the clock would panic).
const MAX_RUN_SECS: u64 = 7 * 24 * 60 * 60;

/// Run `eval_cmd` in `wt`; output goes to `log_path`. Killed (whole group) on timeout.
fn run_eval(wt: &Path, brief: &Brief, log_path: &Path, cancel: &AtomicBool) -> Result<Option<f64>> {
    let log = std::fs::File::create(log_path)?;
    let log2 = log.try_clone()?;
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(&brief.eval_cmd).current_dir(wt);
    cmd.stdin(Stdio::null()).stdout(log).stderr(log2);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    // Registered like an agent: a second Ctrl-C, SIGTERM or SIGHUP takes its process group down too.
    let (mut child, _live) = LiveAgent::spawn(&mut cmd)?;
    let deadline = Instant::now() + Duration::from_secs(brief.eval_timeout_secs.min(MAX_RUN_SECS));
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let timed_out = Instant::now() >= deadline;
        if timed_out || cancel.load(Ordering::SeqCst) {
            kill_group(&mut child);
            if timed_out {
                bail!("eval timed out after {}s", brief.eval_timeout_secs);
            }
            bail!("eval cancelled");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    // What it left in the background (a server under test) would be measured by the next eval.
    kill_group(&mut child);
    hold_if_stopping();
    // An eval that crashed is not a measurement, even if it printed a METRIC line before it died
    // (a run that aborts half way can print a flattering partial number): killed by a signal, or
    // the shell could not run it (126 not executable, 127 not found, 128+ a fatal signal).
    // Exit codes 1..=125 are the eval's own verdict (e.g. "12 tests failed" with METRIC: 12), so
    // its metric stands.
    if status.code().is_none_or(|c| c >= 126) {
        bail!("eval crashed or could not run ({status}); see its log");
    }
    // Lossy: one stray non-UTF-8 byte in the output must not hide the METRIC line.
    let text = std::fs::read(log_path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    Ok(parse_metric(&text, &brief.metric_prefix))
}

/// The last lines of the most recent eval's output (the baseline's before any experiment), so
/// the agent sees what the eval really prints (losses, warnings, errors), not only the number.
fn last_eval_tail(dir: &Path, history: &[Entry]) -> Option<(u32, String)> {
    // The newest entry that actually ran an eval (no-change and failed-agent entries did not).
    let (n, text) = history.iter().rev().find_map(|e| {
        let file = if e.n == 0 {
            "eval-baseline.log".to_string()
        } else {
            format!("eval-{}.log", e.n)
        };
        std::fs::read_to_string(dir.join(file))
            .ok()
            .map(|t| (e.n, t))
    })?;
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let mut tail = lines[lines.len().saturating_sub(15)..].join("\n");
    if tail.chars().count() > 1500 {
        let cut: String = tail
            .chars()
            .rev()
            .take(1500)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        tail = format!("…{cut}");
    }
    (!tail.is_empty()).then_some((n, tail))
}

fn build_prompt(
    brief: &Brief,
    history: &[Entry],
    best: f64,
    n: u32,
    eval_tail: Option<&(u32, String)>,
) -> String {
    let mut p = format!(
        "You are running experiment #{n} of an automated improvement loop.\n\nGOAL: {}\nMETRIC: {} ({} is better), currently best = {best}.\nThe metric comes from `{}`; the harness runs it for you after you finish.\n",
        brief.goal,
        brief.metric_prefix,
        if brief.direction == Direction::Max { "higher" } else { "lower" },
        brief.eval_cmd,
    );
    if !brief.notes.trim().is_empty() {
        p.push_str(&format!("\nCONTEXT:\n{}\n", brief.notes.trim()));
    }
    let tried: Vec<&Entry> = history
        .iter()
        .filter(|e| e.outcome != Outcome::Baseline)
        .rev()
        .take(15)
        .collect();
    if !tried.is_empty() {
        p.push_str("\nALREADY TRIED (newest first; do not repeat these):\n");
        for e in tried {
            let m = e
                .metric
                .map(|m| format!("{m}"))
                .unwrap_or_else(|| "-".into());
            p.push_str(&format!(
                "- #{} [{:?}, metric {m}] {}\n",
                e.n, e.outcome, e.summary
            ));
        }
    }
    if let Some((from, tail)) = eval_tail {
        let which = if *from == 0 {
            "the baseline".to_string()
        } else {
            format!("experiment #{from}")
        };
        p.push_str(&format!(
            "\nOUTPUT OF THE LAST EVAL ({which}, last lines):\n{tail}\n"
        ));
    }
    p.push_str(
        "\nYou are in an isolated git worktree of the best version so far. Make ONE focused change that you believe will improve the metric. \
         Do not commit and do not edit the eval harness. You may run quick sanity checks. \
         Finish with a single line: `APPROACH: <what you changed and why>`.\n",
    );
    p
}

fn summary_of(agent_out: &str) -> String {
    let last = agent_out
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with("APPROACH:"))
        .or_else(|| agent_out.lines().rev().find(|l| !l.trim().is_empty()))
        .unwrap_or("(no summary)");
    last.trim()
        .trim_start_matches("APPROACH:")
        .trim()
        .chars()
        .take(200)
        .collect()
}

#[derive(Debug, PartialEq)]
pub struct Summary {
    pub experiments: u32,
    pub baseline: f64,
    pub best: f64,
    pub best_branch: Option<String>,
    pub stop: String,
}

/// Experiments in this log. Their numbers can skip past those of another metric's branches, so
/// they are counted, not subtracted.
fn experiments_in(log: &[Entry]) -> u32 {
    log.iter().filter(|e| e.n > 0).count() as u32
}

/// Best known `(commit, metric, branch)`: the log is chronological and every
/// `Improved` entry beat the best before it, so the last one wins.
fn best_of(log: &[Entry]) -> Option<(String, f64, Option<String>)> {
    log.iter()
        .rev()
        .find(|e| {
            matches!(e.outcome, Outcome::Baseline | Outcome::Improved)
                && e.commit.is_some()
                && e.metric.is_some()
        })
        .map(|e| {
            (
                e.commit.clone().unwrap(),
                e.metric.unwrap(),
                e.branch.clone(),
            )
        })
}

/// The stamp of the newest archived log that was measured like the current brief and has a best.
fn archived_log(dir: &Path, metric_id: &str) -> Option<u128> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|file| {
            let name = file.ok()?.file_name().into_string().ok()?;
            let stamp = name.strip_prefix("log-")?.strip_suffix(".jsonl")?;
            stamp.parse::<u128>().ok()
        })
        .filter(|stamp| {
            let log = read_log(&dir.join(format!("log-{stamp}.jsonl")));
            log.iter()
                .rev()
                .find_map(|e| e.metric_id.as_deref())
                .is_some_and(|id| id == metric_id)
                && best_of(&log).is_some()
        })
        .max()
}

/// Undo [`archive_log`]: the log and its eval outputs get their old names back.
fn restore_log(dir: &Path, stamp: u128) -> Result<()> {
    let prefix = format!("old-{stamp}-");
    for file in std::fs::read_dir(dir)? {
        let file = file?;
        let name = file.file_name().to_string_lossy().into_owned();
        if let Some(original) = name.strip_prefix(&prefix) {
            std::fs::rename(file.path(), dir.join(original))?;
        }
    }
    std::fs::rename(
        dir.join(format!("log-{stamp}.jsonl")),
        dir.join("log.jsonl"),
    )?;
    Ok(())
}

/// Move a log whose numbers mean something else out of the way, with the eval outputs
/// (`last_eval_tail` reads those). Returns the log's new name.
fn archive_log(dir: &Path) -> Result<String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    for file in std::fs::read_dir(dir)? {
        let file = file?;
        let name = file.file_name().to_string_lossy().into_owned();
        if name.starts_with("eval-") && name.ends_with(".log") {
            std::fs::rename(file.path(), dir.join(format!("old-{stamp}-{name}")))?;
        }
    }
    let name = format!("log-{stamp}.jsonl");
    std::fs::rename(dir.join("log.jsonl"), dir.join(&name))?;
    Ok(name)
}

pub fn run_loop(
    repo: &Path,
    brief: &Brief,
    agent: &dyn Agent,
    out: &mut dyn Write,
    cancel: &AtomicBool,
) -> Result<Summary> {
    brief.validate()?;
    git::exclude_state_dir(repo)?;
    let dir = state_dir(repo);
    std::fs::create_dir_all(dir.join("wt"))?;
    let mut log = load_log(repo);
    let metric_id = brief.metric_id();
    // The old log stays where it is until the new metric has produced a number: the change may
    // be a typo.
    let mut archive_due = false;
    if log
        .iter()
        .rev()
        .find_map(|e| e.metric_id.as_ref())
        .is_some_and(|old| *old != metric_id)
    {
        if let Some(stamp) = archived_log(&dir, &metric_id) {
            let name = archive_log(&dir)?;
            restore_log(&dir, stamp)?;
            writeln!(out, "note: evalCmd, metricPrefix or direction changed back, so the earlier log for them is restored; the other one is now {name}")?;
            log = load_log(repo);
        } else {
            archive_due = true;
            log.clear();
        }
    }

    if git::is_dirty(repo) {
        writeln!(out, "note: uncommitted or untracked files in your checkout are NOT part of the experiments (they branch from the last commit); commit what the eval needs")?;
    }

    // 1. Baseline (once).
    if best_of(&log).is_none() {
        let base = git::head(repo)?;
        let wt = dir.join("wt").join("baseline");
        git::worktree_remove(repo, &wt);
        git::worktree_add(repo, &wt, None, &base)?;
        writeln!(
            out,
            "baseline: running `{}` on {}",
            brief.eval_cmd,
            &base[..8.min(base.len())]
        )?;
        let t = Instant::now();
        // Not an `eval-*.log` name, so that archiving the old eval outputs leaves it alone.
        let eval_log = dir.join(if archive_due {
            "baseline-new.log"
        } else {
            "eval-baseline.log"
        });
        let m = run_eval(&wt, brief, &eval_log, cancel);
        git::worktree_remove(repo, &wt);
        let m = m.map_err(|e| anyhow::anyhow!("{e} (see {})", eval_log.display()))?;
        let Some(metric) = m else {
            bail!(
                "the eval printed no `{}: <number>` line (see {}); fix evalCmd first",
                brief.metric_prefix,
                eval_log.display()
            );
        };
        if archive_due {
            let name = archive_log(&dir)?;
            std::fs::rename(&eval_log, dir.join("eval-baseline.log"))?;
            writeln!(out, "note: evalCmd, metricPrefix or direction changed, so earlier metrics cannot be compared; the old log is now {name}")?;
        }
        let e = Entry {
            n: 0,
            outcome: Outcome::Baseline,
            metric: Some(metric),
            commit: Some(base),
            branch: None,
            summary: "baseline".into(),
            secs: t.elapsed().as_secs(),
            metric_id: Some(metric_id.clone()),
            goal: Some(brief.goal.clone()),
        };
        append_log(repo, &e)?;
        writeln!(out, "baseline metric = {metric}")?;
        log.push(e);
    }
    let baseline = log
        .iter()
        .find(|e| e.outcome == Outcome::Baseline)
        .and_then(|e| e.metric)
        .unwrap_or(0.0);
    let (mut best_commit, mut best, mut best_branch) = best_of(&log).expect("baseline present");

    // Never reuse a number whose branch still exists (e.g. the log was wiped but kept work remains).
    let mut n = log
        .iter()
        .map(|e| e.n)
        .max()
        .unwrap_or(0)
        .max(git::highest_exp_branch(repo));
    let mut stale = log
        .iter()
        .rev()
        .take_while(|e| {
            !matches!(e.outcome, Outcome::Improved | Outcome::Baseline)
                // A new goal gets its full patience.
                && e.goal.as_ref().is_none_or(|g| *g == brief.goal)
        })
        .count() as u32;

    let stop = loop {
        if cancel.load(Ordering::SeqCst) {
            break "interrupted".to_string();
        }
        if experiments_in(&log) >= brief.max_experiments {
            break format!("reached maxExperiments ({})", brief.max_experiments);
        }
        if stale >= brief.patience {
            // Say so when the streak was errors (agent crashed, commit failed, eval failed or
            // printed nothing) rather than measured experiments that did not beat the best.
            let all_failed = log
                .iter()
                .rev()
                .take(brief.patience as usize)
                .all(|e| e.outcome == Outcome::Failed);
            break if all_failed {
                format!(
                    "plateau: {} experiments in a row without improvement (all {} were errors - agent, commit or eval failures, see the log - not measured results)",
                    brief.patience, brief.patience
                )
            } else {
                format!(
                    "plateau: {} experiments in a row without improvement",
                    brief.patience
                )
            };
        }
        n += 1;
        let t = Instant::now();
        let branch = format!("research/exp-{n}");
        let wt = dir.join("wt").join(format!("exp-{n}"));
        git::worktree_remove(repo, &wt);
        git::worktree_add(repo, &wt, Some(&branch), &best_commit)?;
        let _ = write!(out, "#{n}: ");
        let _ = out.flush();

        let prompt = build_prompt(brief, &log, best, n, last_eval_tail(&dir, &log).as_ref());
        let mut entry = Entry {
            n,
            outcome: Outcome::Failed,
            metric: None,
            commit: None,
            branch: None,
            summary: String::new(),
            secs: 0,
            metric_id: Some(metric_id.clone()),
            goal: Some(brief.goal.clone()),
        };
        let mut keep = false;
        match agent.attempt(&wt, &prompt) {
            Err(_) if cancel.load(Ordering::SeqCst) => {
                // Interrupted (the agent stops with an error): not an experiment result either.
                git::worktree_remove(repo, &wt);
                git::branch_delete(repo, &branch);
                n -= 1;
                break "interrupted".to_string();
            }
            Err(e) => entry.summary = format!("agent error: {e}"),
            Ok(text) => {
                entry.summary = summary_of(&text);
                if cancel.load(Ordering::SeqCst) {
                    // Interrupted: not an experiment result; leave no trace and do not burn patience.
                    git::worktree_remove(repo, &wt);
                    git::branch_delete(repo, &branch);
                    n -= 1;
                    break "interrupted".to_string();
                } else {
                    match git::commit_all(
                        &wt,
                        &format!("research exp {n}: {}", entry.summary),
                        &best_commit,
                        &branch,
                    ) {
                        Err(e) => entry.summary = format!("{} [commit failed: {e}]", entry.summary),
                        Ok(None) => entry.outcome = Outcome::NoChange,
                        Ok(Some(commit)) => {
                            match run_eval(&wt, brief, &dir.join(format!("eval-{n}.log")), cancel) {
                                Err(e) if cancel.load(Ordering::SeqCst) => {
                                    // Cancelled mid-eval: same as an interrupted experiment.
                                    let _ = e;
                                    git::worktree_remove(repo, &wt);
                                    git::branch_delete(repo, &branch);
                                    n -= 1;
                                    break "interrupted".to_string();
                                }
                                Err(e) => entry.summary = format!("{} [{e}]", entry.summary),
                                Ok(None) => {
                                    entry.summary =
                                        format!("{} [eval printed no metric]", entry.summary)
                                }
                                Ok(Some(m)) => {
                                    entry.metric = Some(m);
                                    entry.commit = Some(commit.clone());
                                    if brief.better(m, best) {
                                        entry.outcome = Outcome::Improved;
                                        entry.branch = Some(branch.clone());
                                        best = m;
                                        best_commit = commit;
                                        best_branch = Some(branch.clone());
                                        keep = true;
                                    } else {
                                        entry.outcome = Outcome::NoGain;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        git::worktree_remove(repo, &wt);
        if !keep {
            git::branch_delete(repo, &branch);
        }
        stale = if keep { 0 } else { stale + 1 };
        entry.secs = t.elapsed().as_secs();
        writeln!(
            out,
            "{:?}{} - {}",
            entry.outcome,
            entry.metric.map(|m| format!(" ({m})")).unwrap_or_default(),
            entry.summary
        )?;
        append_log(repo, &entry)?;
        log.push(entry);
    };
    Ok(Summary {
        experiments: experiments_in(&log),
        baseline,
        best,
        best_branch,
        stop,
    })
}

pub fn status_text(repo: &Path) -> String {
    let log = load_log(repo);
    if log.is_empty() {
        return "no research runs yet".into();
    }
    let mut s = String::new();
    for e in &log {
        s.push_str(&format!(
            "#{:<3} {:<9} {:>12}  {}\n",
            e.n,
            format!("{:?}", e.outcome),
            e.metric
                .map(|m| m.to_string())
                .unwrap_or_else(|| "-".into()),
            e.summary
        ));
    }
    s
}

#[cfg(test)]
mod tests;
