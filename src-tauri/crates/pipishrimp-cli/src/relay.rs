//! `pipishrimp relay`: run a task through a chain of other coding agents, verifying after each one.
//!
//! The first agent works in an isolated git worktree on a new branch. When it stops, THIS process runs
//! the acceptance command (what the agent says about its own work is never taken as the result). If it
//! passes, the relay is done; if not, the next agent gets a handoff packet made of facts (the files the
//! previous one changed according to git, and the real acceptance output) plus the previous agent's last
//! words, labelled as an unverified claim. The result is left on a branch for the user to review; nothing
//! is applied to the user's own checkout.

use crate::relay_log::{self, RunLog};
use crate::relay_remote::{self, AcceptHost, RemoteCheck};
use pipishrimp_core::agent_stream::{
    format_local_time, next_local_time_unix, parse_line, AgentEvent, StreamState,
};
use pipishrimp_core::external::{
    capped_stat, clean_command, commit_failure, git, run_limited, run_watched_until_result, scan,
    tail, unattended_argv_with_model, Found, Outcome, Settled, Worktree,
};
use serde_json::json;
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

/// Stop request for a relay run, shared with a signal handler or a test thread.
///
/// The first signal code (130 for SIGINT, 143 for SIGTERM) is kept so the run exits with it.
#[derive(Default)]
pub struct StopFlag {
    cancelled: AtomicBool,
    exit_code: AtomicI32,
}

impl StopFlag {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the running relay to stop cleanly with `exit_code`. Returns true on the first request.
    pub fn request(&self, exit_code: i32) -> bool {
        let first = self
            .exit_code
            .compare_exchange(0, exit_code, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        self.cancelled.store(true, Ordering::SeqCst);
        first
    }

    pub fn is_requested(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// The exit code recorded by the first stop request, if any.
    pub fn exit_code(&self) -> Option<i32> {
        let code = self.exit_code.load(Ordering::SeqCst);
        (code != 0).then_some(code)
    }

    pub fn as_cancel(&self) -> &AtomicBool {
        &self.cancelled
    }
}

pub struct RelayOptions {
    pub task: String,
    pub chain: Vec<String>,
    pub accept: String,
    /// Run `accept` over ssh in `<PATH>-relay-check` on this `HOST:PATH` instead of locally.
    pub accept_host: Option<String>,
    /// Time limit of each run of `accept`, the one before the first agent included.
    pub accept_timeout: Duration,
    pub stage_timeout: Duration,
    /// Give the same agent up to this many more rounds when it ended normally, changed files, and
    /// `accept` failed (`0..=5`; `0` disables repair).
    pub repair: usize,
    /// Stop a streaming agent that has printed no event for this long and is not waiting on a
    /// command it started. `None` turns the limit off.
    pub idle_timeout: Option<Duration>,
    /// See [`RESULT_GRACE`].
    pub result_grace: Duration,
    pub repo: PathBuf,
    /// Where the record of this run goes (`None`: no record). See [`crate::relay_log`].
    pub log_root: Option<PathBuf>,
    /// Untracked paths of the user's checkout (`node_modules`, `.venv`) to link into the worktree.
    pub link: Vec<String>,
    /// Total time allowed to wait for usage limits to reset (`None`: never wait).
    pub wait_for_limit: Option<Duration>,
}

/// Extra margin added past a reported reset time before resuming.
pub const LIMIT_RESET_MARGIN: Duration = Duration::from_secs(60);
/// Wall-clock check interval while waiting for a usage limit to reset (handles laptop sleep).
const LIMIT_WAIT_POLL_STEP: Duration = Duration::from_secs(15);
/// Maximum number of usage-limit waits allowed in a single run.
const MAX_LIMIT_WAITS: usize = 2;
/// Maximum allowed value for `--repair`.
pub const MAX_REPAIR_ROUNDS: usize = 5;

/// Injectable clock and wait parameters so tests do not have to sleep for a full minute.
struct WaitClock<'a> {
    now_secs: &'a dyn Fn() -> i64,
    margin: Duration,
    poll_step: Duration,
    remote_retry_pause: Duration,
}

fn default_now_secs() -> i64 {
    relay_log::now() as i64
}

impl Default for WaitClock<'static> {
    fn default() -> Self {
        Self {
            now_secs: &default_now_secs,
            margin: LIMIT_RESET_MARGIN,
            poll_step: LIMIT_WAIT_POLL_STEP,
            remote_retry_pause: relay_remote::DEFAULT_RETRY_PAUSE,
        }
    }
}

/// Parse a duration such as `90m`, `6h`, `1h30m`, `45s`, or bare seconds (`3600`).
pub fn parse_duration_arg(input: &str) -> Result<Duration, String> {
    let s = input.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err("duration is empty (use e.g. `90m`, `6h`, or seconds)".to_string());
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        let secs = s
            .parse::<u64>()
            .map_err(|_| format!("invalid duration `{input}`"))?;
        return Ok(Duration::from_secs(secs));
    }
    let mut total = 0u64;
    let mut rest = s.as_str();
    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let digits_end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits_end == 0 {
            return Err(format!(
                "invalid duration `{input}` (use e.g. `90m`, `6h`, `1h30m`, or seconds)"
            ));
        }
        let n = rest[..digits_end]
            .parse::<u64>()
            .map_err(|_| format!("invalid duration `{input}`"))?;
        rest = rest[digits_end..].trim_start();
        let unit_end = rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        let unit = &rest[..unit_end];
        let mul = match unit {
            "s" | "sec" | "secs" | "second" | "seconds" => 1u64,
            "m" | "min" | "mins" | "minute" | "minutes" => 60u64,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600u64,
            "d" | "day" | "days" => 86_400u64,
            _ => {
                return Err(format!(
                    "unknown unit `{unit}` in duration `{input}` (use s, m, h, d, or bare seconds)"
                ));
            }
        };
        let add = n
            .checked_mul(mul)
            .ok_or_else(|| format!("duration `{input}` is too large"))?;
        total = total
            .checked_add(add)
            .ok_or_else(|| format!("duration `{input}` is too large"))?;
        rest = &rest[unit_end..];
    }
    Ok(Duration::from_secs(total))
}

/// Parse a reset time from a usage-limit message: relative (`resets in 2h 10m`) or clock time
/// (`resets 9pm`, `resets at 5:30pm`, `resets at 17:30`). Clock times without a date resolve to
/// the next such time in this machine's time zone.
pub fn parse_reset_time(message: &str, now_secs: i64) -> Option<i64> {
    parse_reset_time_with(message, now_secs, next_local_time_unix)
}

fn parse_reset_time_with(
    message: &str,
    now_secs: i64,
    resolve_hhmm: impl Fn(i64, u32, u32) -> Option<i64>,
) -> Option<i64> {
    let low = message.to_lowercase();
    let mut from = 0;
    while let Some(pos) = find_reset_keyword(&low[from..]) {
        let start = from + pos;
        let rest = low[start..].trim_start();
        from = start;
        if let Some(after_in) = rest
            .strip_prefix("in ")
            .or_else(|| rest.strip_prefix("after "))
        {
            if let Some(secs) = parse_relative_secs(after_in) {
                return now_secs.checked_add(secs);
            }
        }
        let clock_part = rest.strip_prefix("at ").unwrap_or(rest);
        if let Some((hour, min)) = parse_clock_hhmm(clock_part) {
            if let Some(ts) = resolve_hhmm(now_secs, hour, min) {
                return Some(ts);
            }
        }
    }
    None
}

/// Byte offset just past `"resets "` or `"reset "` on a word boundary.
fn find_reset_keyword(low: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(rel) = low[from..].find("reset") {
        let start = from + rel;
        let before_ok = !low[..start].ends_with(|c: char| c.is_ascii_alphanumeric());
        let tail = &low[start + "reset".len()..];
        let tail = tail.strip_prefix('s').unwrap_or(tail);
        if before_ok && tail.starts_with(|c: char| c.is_whitespace()) {
            let trimmed = tail.trim_start();
            if !trimmed.is_empty() {
                return Some(low.len() - trimmed.len());
            }
        }
        from = start + "reset".len();
    }
    None
}

/// Parse a relative reset duration like `2h 10m`, `45m`, `2 hours 10 minutes`, `1 hour and 30m`.
fn parse_relative_secs(input: &str) -> Option<i64> {
    let mut rest = input.trim_start();
    let mut total = 0i64;
    let mut saw_any = false;
    while !rest.is_empty() {
        if saw_any {
            if let Some(after) = rest.strip_prefix(',') {
                rest = after.trim_start();
            } else if let Some(after) = rest.strip_prefix("and") {
                if after.starts_with(|c: char| c.is_whitespace()) {
                    rest = after.trim_start();
                } else {
                    break;
                }
            }
        }
        let digits_end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits_end == 0 {
            break;
        }
        let n = rest[..digits_end].parse::<i64>().ok()?;
        let after_num = rest[digits_end..].trim_start();
        let unit_end = after_num
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(after_num.len());
        let unit = &after_num[..unit_end];
        let mul = match unit {
            "s" | "sec" | "secs" | "second" | "seconds" => 1i64,
            "m" | "min" | "mins" | "minute" | "minutes" => 60i64,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600i64,
            "d" | "day" | "days" => 86_400i64,
            _ => break,
        };
        total = total.checked_add(n.checked_mul(mul)?)?;
        saw_any = true;
        rest = after_num[unit_end..].trim_start();
    }
    saw_any.then_some(total)
}

/// Parse a clock time at the start of `input`: `9pm`, `5:30pm`, `5:30 pm`, `17:30`, `9 a.m.`.
/// Bare numbers without `:mm` or `am`/`pm` are rejected.
fn parse_clock_hhmm(input: &str) -> Option<(u32, u32)> {
    let rest = input.trim_start();
    let h_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if h_end == 0 || h_end > 2 {
        return None;
    }
    let raw_hour = rest[..h_end].parse::<u32>().ok()?;
    let mut tail = &rest[h_end..];
    let (has_mins, min) = if let Some(after_colon) = tail.strip_prefix(':') {
        let m_end = after_colon
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after_colon.len());
        if m_end != 2 {
            return None;
        }
        let m = after_colon[..m_end].parse::<u32>().ok()?;
        if m >= 60 {
            return None;
        }
        tail = &after_colon[m_end..];
        (true, m)
    } else {
        (false, 0)
    };
    let meridiem = parse_meridiem(tail.trim_start());
    match meridiem {
        Some(is_pm) => {
            if !(1..=12).contains(&raw_hour) {
                return None;
            }
            let hour = match (is_pm, raw_hour) {
                (false, 12) => 0,
                (false, h) => h,
                (true, 12) => 12,
                (true, h) => h + 12,
            };
            Some((hour, min))
        }
        None if has_mins && raw_hour < 24 => {
            let ok_after =
                tail.is_empty() || tail.starts_with(|c: char| !c.is_ascii_alphanumeric());
            ok_after.then_some((raw_hour, min))
        }
        None => None,
    }
}

fn parse_meridiem(s: &str) -> Option<bool> {
    for (pat, is_pm) in [("a.m.", false), ("p.m.", true), ("am", false), ("pm", true)] {
        if let Some(after) = s.strip_prefix(pat) {
            if after.is_empty() || after.starts_with(|c: char| !c.is_ascii_alphanumeric()) {
                return Some(is_pm);
            }
        }
    }
    None
}

fn format_hhmm(secs: i64, now_secs: i64) -> String {
    format_local_time(secs, now_secs).unwrap_or_else(|| secs.to_string())
}

/// The last few non-empty lines: where an agent that was refused says so.
fn last_lines(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(8)..].join("\n")
}

/// Sleep until wall clock reaches `target_secs`, checking in short steps so laptop sleep and
/// stop requests are noticed promptly. Returns `Some(exit_code)` if stopped early.
fn wait_until(target_secs: i64, clock: &WaitClock<'_>, stop: &StopFlag) -> Option<i32> {
    loop {
        if let Some(code) = stop.exit_code() {
            return Some(code);
        }
        let now = (clock.now_secs)();
        if now >= target_secs {
            return None;
        }
        let remaining = Duration::from_secs(target_secs.saturating_sub(now).max(0) as u64);
        let step = remaining.min(clock.poll_step);
        let slice = Duration::from_millis(50);
        let deadline = Instant::now() + step;
        while Instant::now() < deadline {
            if let Some(code) = stop.exit_code() {
                return Some(code);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(left.min(slice));
        }
    }
}

/// The prompt for stage `stage` (2 or later): the task, then facts, then the previous agent's claim.
///
/// `claim` of `None` means it did not finish. An empty `Some` means it finished and said nothing.
pub fn handoff_packet(
    task: &str,
    previous: &str,
    stage: usize,
    changed: &str,
    acceptance_output: &str,
    claim: Option<&str>,
) -> String {
    handoff_packet_with_facts(
        task,
        previous,
        stage,
        changed,
        acceptance_output,
        claim,
        false,
        false,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn handoff_packet_with_facts(
    task: &str,
    previous: &str,
    stage: usize,
    changed: &str,
    acceptance_output: &str,
    claim: Option<&str>,
    out_of_usage: bool,
    accept_passed: bool,
    repair: Option<(usize, usize)>,
) -> String {
    let changed = if changed.trim().is_empty() {
        "(no file was changed)"
    } else {
        changed.trim()
    };
    let repair_label = match repair {
        Some((round, max)) => format!(" (repair {round}/{max})"),
        None => String::new(),
    };
    let intro = if out_of_usage {
        format!(
            "This is stage {stage} of a relay{repair_label}. The previous agent ({previous}) ran out of its plan's usage part way through and stopped."
        )
    } else {
        format!(
            "This is stage {stage} of a relay{repair_label}. The previous agent ({previous}) worked on it first and stopped."
        )
    };
    let accept_section = if accept_passed {
        let output = tail(acceptance_output.trim(), 2500);
        if output.is_empty() {
            "Result of running the acceptance command on that work (run by the relay, already passes):\n(exited 0)".to_string()
        } else {
            format!(
                "Result of running the acceptance command on that work (run by the relay, already passes):\n{output}"
            )
        }
    } else {
        format!(
            "Result of running the acceptance command on that work (run by the relay, still failing):\n{}",
            tail(acceptance_output.trim(), 2500)
        )
    };
    let claim = match claim {
        Some(text) if !text.trim().is_empty() => format!(
            "What the previous agent said (its own claim, NOT verified; check before relying on it):\n{}\n\n",
            tail(text.trim(), 1200)
        ),
        Some(_) => "The previous agent finished and left no report.\n\n".to_string(),
        None if out_of_usage => {
            "The previous agent did not finish normally (it ran out of its plan's usage), so it left no report.\n\n"
                .to_string()
        }
        None => "The previous agent did not finish normally (it failed or was stopped), so it left no report.\n\n"
            .to_string(),
    };
    let closing = if accept_passed {
        "Continue from the current state of the files. Do not redo work that is already right. \
         The acceptance command already passes, so compare the current work against the task above, \
         finish anything that is still missing or broken, and finish without making changes if nothing is missing."
    } else {
        "Continue from the current state of the files. Do not redo work that is already right. \
         Finish when the acceptance command exits 0."
    };
    format!(
        "{task}\n\n---\n{intro}\n\
         Files it changed (checked from git, not reported by the agent):\n{changed}\n\n\
         {accept_section}\n\n\
         {claim}{closing}"
    )
}

/// The changed files for the packet. The packet is one command-line argument, so a large change
/// is cut short and the agent is told how to see the rest.
fn handoff_stat(stat: &str, base: &str) -> String {
    let capped = capped_stat(stat);
    if capped == stat.trim() {
        return capped;
    }
    format!("{capped}\n(This list is cut short; all of it: git diff --stat {base} HEAD)")
}

/// The `--accept` command. It runs in a background process group, where reading the terminal
/// stops it, so it gets no stdin. stderr joins stdout in the order printed, so the end of the
/// output is the end of what happened.
fn acceptance_command(dir: &std::path::Path, script: &str) -> Command {
    let mut command = Command::new("sh");
    command
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .args(["-c", &format!("exec 2>&1\n{script}")]);
    command
}

/// Say in the packet that the acceptance output is partial, on the line before it.
fn attach_stopped_note(mut packet: String, task: &str, limit: Duration) -> String {
    const MARK: &str = "(run by the relay, still failing):\n";
    // Searched after the task, which may contain any text.
    if let Some(at) = packet[task.len()..].find(MARK) {
        let note = format!(
            "(The command was stopped at the {}s time limit, so this output is partial.)\n",
            limit.as_secs()
        );
        packet.insert_str(task.len() + at + MARK.len(), &note);
    }
    packet
}

/// After a stage that left no claim, the next agent gets the last stderr line. One line, cut short,
/// so a long dump cannot blow the prompt. A headless run cannot approve a command; say so when the
/// line is that refusal.
fn last_error_note(stderr: &str) -> Option<String> {
    let line = stderr.lines().rev().find(|l| !l.trim().is_empty())?;
    let line = line.trim();
    let shown: String = line.chars().take(300).collect();
    let mut note = format!("The agent's last error output:\n{shown}\n\n");
    let low = line.to_lowercase();
    if low.contains("permission") || low.contains("approval") {
        note.push_str(
            "Nobody can approve commands in this run: avoid the refused command and work with simple commands and your edit tools.\n\n",
        );
    }
    Some(note)
}

fn attach_last_error(mut packet: String, stderr: &str) -> String {
    let Some(note) = last_error_note(stderr) else {
        return packet;
    };
    const MARK: &str = "Continue from the current state of the files.";
    if let Some(at) = packet.find(MARK) {
        packet.insert_str(at, &note);
        return packet;
    }
    if !packet.ends_with('\n') {
        packet.push('\n');
    }
    packet.push_str(&note);
    packet
}

/// Texts the agent itself said on one stdout line: assistant text, a retry, or the final answer.
/// A line that is not a JSON object is kept as itself. A known event with nothing to say
/// (the echoed prompt, thinking, a shell moved to the background) is not: its raw JSON
/// would make the task text look like the agent's own words. Tool calls are not either.
fn spoken_on_line(line: &str) -> Vec<String> {
    let events = parse_line(line);
    if events.is_empty() {
        if line.is_empty() || json_object_line(line) {
            return Vec::new();
        }
        return vec![line.to_string()];
    }
    let mut texts = Vec::new();
    for event in events {
        let text = match event {
            AgentEvent::Text(text)
            | AgentEvent::Retry(text)
            | AgentEvent::UsageLimit(text)
            | AgentEvent::Finished { text, .. } => text,
            AgentEvent::Started { .. }
            | AgentEvent::ToolStarted { .. }
            | AgentEvent::ToolFinished { .. }
            | AgentEvent::Other => continue,
        };
        if !text.is_empty() {
            texts.push(text);
        }
    }
    texts
}

/// Bytes of kept text, with [`LINE_OVERHEAD`] added for each line still in the tail.
const TAIL_LIMIT: usize = 1024 * 1024;
/// Counted on top of a line's own bytes. A flood of empty or tiny lines then hits the cap too,
/// not only lines that carry a lot of text.
const LINE_OVERHEAD: usize = 8;

/// The tail of a stream of lines. At most [`TAIL_LIMIT`] accounted bytes are kept. The oldest
/// text is dropped and the cut stays on a char boundary. The dead prefix is left in place until
/// it is as big as the cap, then slid down once, so one line does not copy the whole buffer.
#[derive(Default)]
struct TailText {
    buf: String,
    /// Start of the live suffix in `buf`.
    head: usize,
    /// Start index in `buf` of each live line. `starts[0] == head` when this is not empty.
    starts: VecDeque<usize>,
}

impl TailText {
    /// Append one line. A newline is inserted before every line after the first.
    fn push_line(&mut self, line: &str) {
        if !self.starts.is_empty() {
            self.buf.push('\n');
        }
        let start = self.buf.len();
        self.buf.push_str(line);
        self.starts.push_back(start);
        self.evict();
        self.compact();
        debug_assert!(self.accounted() <= TAIL_LIMIT);
        debug_assert!(self.head <= self.buf.len() && self.buf.is_char_boundary(self.head));
        if let Some(&start) = self.starts.front() {
            debug_assert_eq!(start, self.head);
        }
    }

    /// The kept text: lines joined by `\n`, oldest dropped.
    fn into_string(mut self) -> String {
        if self.head == 0 {
            self.buf
        } else {
            self.buf.split_off(self.head)
        }
    }

    fn accounted(&self) -> usize {
        self.buf.len() - self.head + self.starts.len() * LINE_OVERHEAD
    }

    fn evict(&mut self) {
        while self.accounted() > TAIL_LIMIT {
            if self.starts.is_empty() {
                self.head = self.buf.len();
                return;
            }
            let line_end = self.starts.get(1).copied().unwrap_or(self.buf.len());
            let line_bytes = line_end - self.head;
            // What stays if this line, and the overhead charged for it, are both dropped.
            debug_assert!(self.accounted() >= line_bytes.saturating_add(LINE_OVERHEAD));
            let following = self.accounted() - line_bytes - LINE_OVERHEAD;
            let room = TAIL_LIMIT.saturating_sub(following);
            // No byte of this line fits once its overhead is paid, so the whole line goes.
            if line_bytes == 0 || room <= LINE_OVERHEAD {
                self.drop_front(line_end);
                continue;
            }
            self.keep_suffix(line_end, room - LINE_OVERHEAD);
            return;
        }
    }

    /// Keep the last `max_keep` bytes of the oldest line. The cut moves forward onto a char
    /// boundary so a multibyte character is not split.
    fn keep_suffix(&mut self, line_end: usize, max_keep: usize) {
        let line_bytes = line_end - self.head;
        if max_keep >= line_bytes {
            return;
        }
        let mut target = line_end - max_keep;
        if !self.buf.is_char_boundary(target) {
            while target < line_end && !self.buf.is_char_boundary(target) {
                target += 1;
            }
        }
        if target >= line_end {
            self.drop_front(line_end);
            return;
        }
        self.head = target;
        self.starts[0] = target;
    }

    fn drop_front(&mut self, line_end: usize) {
        self.head = line_end;
        self.starts.pop_front();
        if self.starts.is_empty() {
            self.head = self.buf.len();
        }
    }

    fn compact(&mut self) {
        // Sliding a short tail on every line would copy about a megabyte each time.
        if self.head < TAIL_LIMIT {
            return;
        }
        let head = self.head;
        self.buf.replace_range(..head, "");
        for start in &mut self.starts {
            debug_assert!(*start >= head);
            *start -= head;
        }
        self.head = 0;
    }
}

fn note_stdout_line(spoken: &mut TailText, plain: &mut TailText, line: &str) {
    for text in spoken_on_line(line) {
        spoken.push_line(&text);
    }
    // A blank line is not a report. A JSON object is an event, even when we kept none of its text.
    if !line.is_empty() && !json_object_line(line) {
        plain.push_line(line);
    }
}

fn json_object_line(line: &str) -> bool {
    let line = line.trim().trim_start_matches('\u{feff}');
    matches!(
        serde_json::from_str::<serde_json::Value>(line),
        Ok(serde_json::Value::Object(_))
    )
}

/// `final_text`, then every stdout line that was not a JSON object (already joined by newlines).
fn stage_text(final_text: &str, plain: &str) -> String {
    if plain.is_empty() {
        return final_text.to_string();
    }
    if final_text.is_empty() {
        return plain.to_string();
    }
    let mut out = String::new();
    out.push_str(final_text);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(plain);
    out
}

/// What a usage-limit check searches: the agent's words, then stderr. Not the event stream.
fn words_for_limit(spoken: &str, stderr: &str) -> String {
    match (spoken.is_empty(), stderr.is_empty()) {
        (true, _) => stderr.to_string(),
        (_, true) => spoken.to_string(),
        _ => format!("{spoken}\n{stderr}"),
    }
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

/// Check that `name` can be linked into the worktree before making any symlink or exclude entry.
#[cfg(unix)]
fn check_link(wt: &Worktree, name: &str) -> Result<(), String> {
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
    Ok(())
}

#[cfg(not(unix))]
fn check_link(_wt: &Worktree, _name: &str) -> Result<(), String> {
    Err("not supported on this platform".into())
}

#[cfg(unix)]
fn is_ignored(dir: &std::path::Path, name: &str) -> bool {
    let mut c = Command::new("git");
    c.current_dir(dir)
        .stdin(std::process::Stdio::null())
        .args(["check-ignore", "-q", "--", name]);
    run_limited(c, Duration::from_secs(30), None).is_ok_and(|o| o.exit == Some(0))
}

/// Link `name` (a validated relative path inside the user's checkout, e.g. `node_modules`) into
/// the worktree, and keep it out of the relay branch. Returns `true` when `/<name>` was added to
/// the repository's `.git/info/exclude`.
#[cfg(unix)]
fn link_into(wt: &Worktree, name: &str) -> Result<bool, String> {
    let rel = std::path::Path::new(name);
    let src = wt.repo.join(rel);
    let dst = wt.path.join(rel);
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::os::unix::fs::symlink(&src, &dst).map_err(|e| e.to_string())?;
    if is_ignored(&wt.path, name) {
        return Ok(false);
    }
    let exclude = git(&wt.path, &["rev-parse", "--git-path", "info/exclude"]);
    let exclude = wt.path.join(exclude.trim());
    let line = format!("/{name}");
    let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
    if existing.lines().any(|l| l == line) {
        return Ok(false);
    }
    if let Some(parent) = exclude.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&exclude)
        .map_err(|e| e.to_string())?;
    if !existing.is_empty() && !existing.ends_with('\n') {
        writeln!(f).map_err(|e| e.to_string())?;
    }
    writeln!(f, "{line}").map_err(|e| e.to_string())?;
    Ok(true)
}

#[cfg(not(unix))]
fn link_into(_wt: &Worktree, _name: &str) -> Result<bool, String> {
    Err("not supported on this platform".into())
}

fn remove_fresh_worktree(wt: &Worktree) {
    let path = wt.path.to_string_lossy();
    git(&wt.repo, &["worktree", "unlock", &path]);
    git(
        &wt.repo,
        &["worktree", "remove", "--force", "--force", &path],
    );
    let _ = std::fs::remove_dir_all(&wt.path);
    git(&wt.repo, &["worktree", "prune"]);
    git(&wt.repo, &["branch", "-D", &wt.branch]);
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

fn signal_name(code: i32) -> &'static str {
    match code {
        130 => "interrupted (SIGINT)",
        143 => "interrupted (SIGTERM)",
        129 => "interrupted (SIGHUP)",
        _ => "interrupted",
    }
}

fn interrupted_how(code: i32, last_action: Option<&str>) -> String {
    match last_action {
        Some(action) => format!("{} (last: {action})", signal_name(code)),
        None => signal_name(code).to_string(),
    }
}

/// Keep `finished: false` and `accepted: null` so relay-log, relay-status and relay-clean
/// recognize the stopped run as interrupted once this process exits.
fn finish_interrupted<W: Write>(
    w: &mut W,
    wt: &Worktree,
    log: &mut Option<RunLog>,
    code: i32,
) -> i32 {
    if let Some(log) = log.as_mut() {
        log.clear_waiting();
        log.set("interrupted", json!(true));
        log.set("exit_code", json!(code));
        log.set("ended", json!(relay_log::now()));
    }
    let (branch, work) = (&wt.branch, wt.path.display());
    let _ = writeln!(
        w,
        "\nInterrupted. The worktree and branch were kept: {branch} ({work})"
    );
    note_log(w, log);
    code
}

/// Best-effort cleanup guard for `refs/heads/relay-check/<run id>` on the remote host.
struct RefCleanup<'a> {
    host: &'a AcceptHost,
    path_var: &'a OsStr,
    ref_name: String,
    active: bool,
}

impl Drop for RefCleanup<'_> {
    fn drop(&mut self) {
        if self.active {
            relay_remote::cleanup_ref(self.host, self.path_var, &self.ref_name);
        }
    }
}

fn finish_remote_unavailable<W: Write>(
    w: &mut W,
    wt: &Worktree,
    host: &AcceptHost,
    reason: &str,
    log: &mut Option<RunLog>,
) -> i32 {
    if let Some(log) = log.as_mut() {
        log.set("accept_error", json!(reason));
        log.finish(false);
    }
    let (base, branch, work) = (&wt.base, &wt.branch, wt.path.display());
    let _ = writeln!(
        w,
        "\nAcceptance check could not run on {}: {reason}\n\
         This is not treated as the agent's fault and the chain was not used up.\n\
         Branch and worktree were kept: {branch} ({work})\n\
         Review:  git diff {base}..{branch}\n\
         Once the host is usable again, re-run `pipishrimp relay` or check the branch directly.",
        host.raw
    );
    note_log(w, log);
    1
}

/// How long an agent that has given its final result may stay alive (and silent) before relay
/// stops it: long enough to write its session files.
pub const RESULT_GRACE: Duration = Duration::from_secs(12);
/// What [`Settled::Adopted`] holds when the commits were on no branch.
const DETACHED: &str = "(a detached commit)";

/// The path of a `git status --porcelain` line.
fn status_path(line: &str) -> &str {
    line.get(3..).unwrap_or(line)
}

/// A few of `paths`, for a note.
fn some_of(paths: &[String]) -> String {
    let shown: Vec<&str> = paths.iter().take(4).map(String::as_str).collect();
    let more = if paths.len() > 4 { ", ..." } else { "" };
    format!("{}{more}", shown.join(", "))
}

/// The longest task relay passes on (the prompt is one argument of the agent's command line).
const MAX_TASK_BYTES: usize = 100_000;

/// `pipishrimp relay`. Returns 0 when some stage passed the acceptance command, 1 when none did,
/// 2 when it could not start.
pub fn run<W: Write>(w: &mut W, path_var: &OsStr, opts: &RelayOptions) -> i32 {
    let stop = StopFlag::new();
    run_with_stop(w, path_var, opts, &stop)
}

/// Like [`run`], but stops cleanly when `stop` is requested (for a signal or tests).
/// Returns 130/143/129 (or the code passed to [`StopFlag::request`]) when interrupted.
pub fn run_with_stop<W: Write>(
    w: &mut W,
    path_var: &OsStr,
    opts: &RelayOptions,
    stop: &StopFlag,
) -> i32 {
    run_inner(w, path_var, opts, stop, &WaitClock::default())
}

struct ExhaustedAgent {
    chain_index: usize,
    resets_at: Option<i64>,
}

fn is_usable_now(
    binary: &str,
    exhausted: &HashMap<String, ExhaustedAgent>,
    clock: &WaitClock<'_>,
    now: i64,
) -> bool {
    let Some(ex) = exhausted.get(binary) else {
        return true;
    };
    ex.resets_at
        .is_some_and(|t| now >= t.saturating_add(clock.margin.as_secs() as i64))
}

struct PreviousRun {
    name: String,
    outcome: Outcome,
    /// Ended without a final answer, with an error result, or out of usage.
    no_claim: bool,
    out_of_usage: bool,
    accept_passed: bool,
}

fn run_inner<W: Write>(
    w: &mut W,
    path_var: &OsStr,
    opts: &RelayOptions,
    stop: &StopFlag,
    clock: &WaitClock<'_>,
) -> i32 {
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
    if opts.repair > MAX_REPAIR_ROUNDS {
        let _ = writeln!(
            w,
            "relay: --repair must be between 0 and {MAX_REPAIR_ROUNDS}"
        );
        return 2;
    }
    let accept_host = match opts.accept_host.as_deref() {
        Some(spec) => match AcceptHost::parse(spec) {
            Ok(h) => Some(h),
            Err(e) => {
                let _ = writeln!(w, "relay: --accept-host: {e}");
                return 2;
            }
        },
        None => None,
    };
    let found = scan(path_var);
    let chain = match resolve_chain(&opts.chain, &found) {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(w, "relay: {e}");
            return 2;
        }
    };
    if let Some(code) = stop.exit_code() {
        let _ = writeln!(w, "\nInterrupted.");
        return code;
    }
    // Check the remote host once before creating a local worktree or starting any agent.
    if let Some(host) = &accept_host {
        match relay_remote::probe_with_retry(
            host,
            path_var,
            clock.remote_retry_pause,
            Some(stop.as_cancel()),
        ) {
            RemoteCheck::Ran(_) => {}
            RemoteCheck::Cancelled => {
                let _ = writeln!(w, "\nInterrupted.");
                return stop.exit_code().unwrap_or(130);
            }
            RemoteCheck::Unavailable(reason) => {
                let _ = writeln!(
                    w,
                    "relay: acceptance host {} is not usable: {reason}",
                    host.raw
                );
                return 1;
            }
        }
    }
    let wt = match Worktree::create_with_cancel(&opts.repo, Some(stop.as_cancel())) {
        Ok(wt) => wt,
        Err(e) => {
            if let Some(code) = stop.exit_code() {
                let _ = writeln!(w, "\nInterrupted.");
                return code;
            }
            let _ = writeln!(w, "relay: {e}");
            return 2;
        }
    };
    if let Some(code) = stop.exit_code() {
        remove_fresh_worktree(&wt);
        let _ = writeln!(w, "\nInterrupted.");
        return code;
    }
    if !git(&wt.repo, &["status", "--porcelain"]).trim().is_empty() {
        let _ = writeln!(w, "note: uncommitted changes in your checkout are not part of the relay (it starts from the last commit)");
    }
    for name in &opts.link {
        if let Err(e) = check_link(&wt, name) {
            let _ = writeln!(w, "relay: --link {name}: {e}");
            remove_fresh_worktree(&wt);
            return 2;
        }
    }
    for name in &opts.link {
        match link_into(&wt, name) {
            Ok(true) => {
                let _ = writeln!(
                    w,
                    "note: added /{name} to .git/info/exclude of the repository"
                );
            }
            Ok(false) => {}
            Err(e) => {
                let _ = writeln!(w, "relay: --link {name}: {e}");
                remove_fresh_worktree(&wt);
                return 2;
            }
        }
    }
    // Started from a subdirectory (a package of a monorepo): the agent and the acceptance command
    // work in the same subdirectory of the worktree, as they would in the user's checkout.
    let (work_dir, prefix, missing_prefix) = wt.work_dir_for(&opts.repo);
    let remote_subdir = if work_dir != wt.path {
        prefix.as_str()
    } else {
        ""
    };
    let mut ref_cleanup = accept_host.as_ref().map(|host| RefCleanup {
        host,
        path_var,
        ref_name: relay_remote::check_ref_name(&wt.branch),
        active: false,
    });
    let _ = writeln!(w, "relay on branch {} in {}", wt.branch, wt.path.display());
    if let Some(host) = &accept_host {
        let _ = writeln!(w, "checking on {}", host.raw);
        if !opts.link.is_empty() {
            let _ = writeln!(w, "note: --link applies only to the local worktree");
        }
    }
    if work_dir != wt.path {
        let _ = writeln!(w, "working in {prefix} (where you started it)");
    } else if missing_prefix {
        let _ = writeln!(
            w,
            "note: {prefix} does not exist in the worktree; running at the top of the worktree instead"
        );
    }
    let mut log = opts.log_root.as_deref().and_then(|root| {
        let mut meta = json!({
            "task": opts.task,
            "chain": opts.chain,
            "accept": opts.accept,
            "repo": opts.repo.display().to_string(),
            "base": wt.base,
            "branch": wt.branch,
            "worktree": wt.path.display().to_string(),
            // Still there when the directory relay was started from is gone.
            "git_dir": git(
                &wt.repo,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
            .trim(),
        });
        if let (Some(host), Some(obj)) = (&accept_host, meta.as_object_mut()) {
            obj.insert("accept_host".to_string(), json!(host.raw));
        }
        RunLog::create(root, &wt.branch, meta)
    });

    let mut previous: Option<PreviousRun> = None;
    let mut accepted = false;
    let mut last_accept_passed = false;
    let mut last_taken = true;
    let mut acceptance_output = String::new();
    let mut accept_timed_out = false;
    let mut preflight_passes = false;
    // Set when the stage we accepted was killed while it was still working.
    let mut accepted_stop: Option<&'static str> = None;
    // Set when the stage we accepted exited 0 without a final answer.
    let mut accepted_early = false;
    // Set when the stage we accepted ended with a non-zero exit code or a signal.
    let mut accepted_cut_off: Option<String> = None;
    // Work an agent left when its usage ran out and that no later agent finished cleanly.
    let mut ended_out_of_usage: Option<(String, String, Option<i64>)> = None;
    // True when the check already passed at the moment usage ran out; a later unclean pass then
    // proves nothing and is refused.
    let mut out_of_usage_passed = false;
    // Agent binaries that have run out of usage (shared plan across model variants).
    let mut exhausted: HashMap<String, ExhaustedAgent> = HashMap::new();
    // The acceptance command on the untouched checkout: if it already passes it cannot tell whether
    // the task was done, and if it cannot even run (exit 126/127) no agent can satisfy it.
    if let Some(code) = stop.exit_code() {
        return finish_interrupted(w, &wt, &mut log, code);
    }
    {
        let pre_outcome = if let Some(host) = &accept_host {
            let ref_name = ref_cleanup
                .as_mut()
                .map(|c| {
                    c.active = true;
                    c.ref_name.clone()
                })
                .unwrap_or_else(|| relay_remote::check_ref_name(&wt.branch));
            let res = {
                let mut noted_wait = false;
                let mut notify_wait = || {
                    if !noted_wait {
                        noted_wait = true;
                        let _ =
                            writeln!(w, "note: waiting for remote check lock on {}...", host.raw);
                        let _ = w.flush();
                    }
                };
                relay_remote::run_check_with_retry_notify(
                    host,
                    path_var,
                    &wt.repo,
                    &wt.base,
                    &ref_name,
                    remote_subdir,
                    &opts.accept,
                    opts.accept_timeout,
                    clock.remote_retry_pause,
                    Some(stop.as_cancel()),
                    &mut notify_wait,
                )
            };
            match res {
                RemoteCheck::Ran(o) => Ok(o),
                RemoteCheck::Cancelled => {
                    return finish_interrupted(w, &wt, &mut log, stop.exit_code().unwrap_or(130));
                }
                RemoteCheck::Unavailable(reason) => {
                    return finish_remote_unavailable(w, &wt, host, &reason, &mut log);
                }
            }
        } else {
            let pre = acceptance_command(&work_dir, &opts.accept);
            run_limited(pre, opts.accept_timeout, Some(stop.as_cancel()))
        };
        match pre_outcome {
            Ok(o) if o.cancelled => {
                return finish_interrupted(w, &wt, &mut log, stop.exit_code().unwrap_or(130));
            }
            Ok(o) if o.timed_out => {
                let _ = writeln!(
                    w,
                    "note: the acceptance command did not finish within {}s on the untouched checkout; use --accept-timeout to give it longer",
                    opts.accept_timeout.as_secs()
                );
                if let Some(l) = log.as_mut() {
                    l.set("preflight", json!("timed out"));
                }
            }
            Ok(o) if o.exit == Some(0) => {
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
    if let Some(code) = stop.exit_code() {
        return finish_interrupted(w, &wt, &mut log, code);
    }
    // The tree was fresh: whatever differs now would be committed as the first agent's work.
    let left = wt.status_lines();
    if !left.is_empty() {
        let paths: Vec<String> = left.iter().map(|l| status_path(l).to_string()).collect();
        let _ = writeln!(
            w,
            "note: the acceptance command changed files on the untouched checkout ({}); they were restored",
            some_of(&paths)
        );
        wt.restore();
    }
    // Branches an earlier stage made: a later one may go back to them.
    let mut adopted: Vec<String> = Vec::new();
    // What the accepted stage's result depends on that is not on the relay branch.
    let mut accepted_off_branch: Vec<String> = Vec::new();
    let mut index = 0usize;
    let mut stage = 0usize;
    let mut retried = false;
    let mut repairs_done = 0usize;
    let mut current_repair: Option<(usize, usize)> = None;
    let mut waits_done = 0usize;
    let mut waited_total = Duration::ZERO;
    let mut dirty_from_accept = false;
    loop {
        if let Some(code) = stop.exit_code() {
            return finish_interrupted(w, &wt, &mut log, code);
        }
        if index >= chain.len() {
            if accepted || !last_taken || exhausted.is_empty() {
                break;
            }
            let Some(total_budget) = opts.wait_for_limit else {
                break;
            };
            if waits_done >= MAX_LIMIT_WAITS {
                let _ = writeln!(
                    w,
                    "note: already waited {MAX_LIMIT_WAITS} times for usage limits; not waiting again"
                );
                break;
            }
            let next_reset = exhausted
                .iter()
                .filter_map(|(binary, ex)| {
                    ex.resets_at.map(|t| (t, binary.clone(), ex.chain_index))
                })
                .min_by_key(|(t, _, _)| *t);
            let Some((resets_at, wait_agent, resume_index)) = next_reset else {
                let _ = writeln!(
                    w,
                    "note: no reset time is known for the usage limit; not waiting"
                );
                break;
            };
            let now = (clock.now_secs)();
            let target = resets_at.saturating_add(clock.margin.as_secs() as i64);
            let need = Duration::from_secs(target.saturating_sub(now).max(0) as u64);
            let remaining_budget = total_budget.saturating_sub(waited_total);
            if need > remaining_budget {
                let when = format_hhmm(target, now);
                let _ = writeln!(
                    w,
                    "note: {wait_agent} resets at {when}, which is past the remaining --wait-for-limit budget ({}); not waiting",
                    relay_log::compact_duration(remaining_budget.as_secs())
                );
                break;
            }
            let hhmm = format_hhmm(target, now);
            let _ = writeln!(
                w,
                "waiting for {wait_agent} usage limit to reset until {hhmm} (will resume stage {})",
                stage + 1
            );
            let _ = w.flush();
            if let Some(log) = log.as_mut() {
                log.set_waiting(&wait_agent, target, &hhmm);
            }
            if let Some(code) = wait_until(target, clock, stop) {
                if let Some(log) = log.as_mut() {
                    log.set(
                        "interrupted_waiting",
                        json!({
                            "agent": wait_agent,
                            "until": target,
                            "until_hhmm": hhmm,
                        }),
                    );
                }
                return finish_interrupted(w, &wt, &mut log, code);
            }
            if let Some(log) = log.as_mut() {
                log.clear_waiting();
            }
            let elapsed_wall =
                Duration::from_secs((clock.now_secs)().saturating_sub(now).max(0) as u64);
            waited_total = waited_total.saturating_add(need.max(elapsed_wall));
            waits_done += 1;
            exhausted.remove(&wait_agent);
            index = resume_index;
            repairs_done = 0;
            current_repair = None;
            continue;
        }
        let (f, model) = &chain[index];
        if let Some(ex) = exhausted.get(f.agent.binary) {
            let now = (clock.now_secs)();
            let is_reset = ex
                .resets_at
                .is_some_and(|t| now >= t.saturating_add(clock.margin.as_secs() as i64));
            if is_reset {
                exhausted.remove(f.agent.binary);
                let _ = writeln!(
                    w,
                    "note: {} usage limit has reset; trying it again",
                    f.agent.binary
                );
            } else {
                let _ = writeln!(
                    w,
                    "note: skipping {} ({} already ran out of usage)",
                    opts.chain[index], f.agent.binary
                );
                index += 1;
                continue;
            }
        }
        // Or the next checkpoint would commit them as the next agent's work.
        if dirty_from_accept {
            wt.restore();
        }
        stage += 1;
        let prompt = match &previous {
            None => opts.task.clone(),
            Some(prev) => {
                // An empty report is still a finish. Ending without a final answer, with an
                // error result, or out of usage is not.
                let claim = (prev.outcome.exit == Some(0)
                    && !prev.outcome.timed_out
                    && !prev.outcome.stalled
                    && !prev.no_claim)
                    .then_some(prev.outcome.stdout.as_str());
                let packet = handoff_packet_with_facts(
                    &opts.task,
                    &prev.name,
                    stage,
                    &handoff_stat(&wt.diff_stat(), &wt.base),
                    &acceptance_output,
                    claim,
                    prev.out_of_usage,
                    prev.accept_passed,
                    current_repair,
                );
                let packet = if accept_timed_out {
                    attach_stopped_note(packet, &opts.task, opts.accept_timeout)
                } else {
                    packet
                };
                if claim.is_none() {
                    attach_last_error(packet, &prev.outcome.stderr)
                } else {
                    packet
                }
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
        for name in &adopted {
            wt.fast_forward(name);
        }
        let before = wt.branch_names();
        let earlier: Vec<(String, String)> = adopted
            .iter()
            .map(|name| {
                let tip = git(&wt.path, &["rev-parse", name]).trim().to_string();
                (name.clone(), tip)
            })
            .collect();
        let ignored_before = ignored_entries(&wt.path);
        let tip_before = git(&wt.path, &["rev-parse", &wt.branch]).trim().to_string();
        let started = Instant::now();
        let mut state = StreamState::default();
        // Kept before stdout is replaced by the final answer. A limit phrase in an earlier
        // message, a retry, or a line that is not an event would otherwise be thrown away.
        // Only the tail is kept: an agent that prints for the whole stage must not fill memory.
        let mut spoken = TailText::default();
        let mut plain_lines = TailText::default();
        let mut prev_progress = 0u64;
        let mut prev_retry_seq = 0u64;
        let mut retry_at: Option<i64> = None;
        let mut error_result_at: Option<i64> = None;
        let mut plain_limit: Option<(String, i64, usize)> = None;
        let streams = f.agent.stream_args.is_some();
        let result_seen = Cell::new(false);
        // `live` must not outlive this block: the stage record below borrows `log` again.
        let watched = {
            let mut live = log.as_mut().map(|l| {
                l.start_repair_stage(stage, f.agent.binary, model.as_deref(), current_repair)
            });
            run_watched_until_result(
                command,
                opts.stage_timeout,
                idle,
                Some(stop.as_cancel()),
                (&result_seen, opts.result_grace),
                &mut |line| {
                    state.push_line(line);
                    let cur_progress = state.main_progress();
                    if cur_progress != prev_progress {
                        prev_progress = cur_progress;
                        plain_limit = None;
                        if state.last_retry().is_none() {
                            retry_at = None;
                        }
                    }
                    let cur_retry_seq = state.retry_seq();
                    if cur_retry_seq != prev_retry_seq {
                        prev_retry_seq = cur_retry_seq;
                        retry_at = state.last_retry().map(|_| (clock.now_secs)());
                    }
                    if state.finished() == Some(false) {
                        if error_result_at.is_none() {
                            error_result_at = Some((clock.now_secs)());
                        }
                    } else {
                        error_result_at = None;
                    }
                    if !line.is_empty() && !json_object_line(line) {
                        if let Some(msg) = relay_log::usage_limit_line(line) {
                            plain_limit = Some((msg, (clock.now_secs)(), 0));
                        } else if let Some((_, _, lines_after)) = plain_limit.as_mut() {
                            *lines_after = lines_after.saturating_add(1);
                        }
                    }
                    let waiting = state.background_running();
                    result_seen.set(streams && state.finished().is_some() && !waiting);
                    if let Some(live) = live.as_mut() {
                        live.line(line, state.last_action(), state.tool_calls());
                    }
                    note_stdout_line(&mut spoken, &mut plain_lines, line);
                    state.tool_running() || waiting
                },
            )
        };
        let start_failed = watched.is_err();
        let mut lingered = false;
        let mut outcome = match watched {
            Ok((o, stopped)) => {
                lingered = stopped;
                o
            }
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
        // "resets 9pm" is relative to when the agent said it, not to when the check has run.
        let agent_stopped_at = (clock.now_secs)();
        let agent_secs = started.elapsed().as_secs();
        let last_action = state.last_action().map(str::to_string);
        let tool_calls = state.tool_calls();
        // The answer is in: a process that then did not leave says nothing about the work.
        let left_running = streams
            && state.finished().is_some()
            && (lingered || (outcome.timed_out && !state.background_running()))
            && !outcome.cancelled;
        if left_running {
            outcome.exit = Some(0);
            outcome.timed_out = false;
        }
        // Exited 0 with events but no result: it stopped before answering (a headless run cannot
        // ask for approval, and the process then ends). Not a clean finish and not a stall.
        let ended_early = state.saw_events()
            && state.finished().is_none()
            && outcome.exit == Some(0)
            && !outcome.stalled
            && !outcome.timed_out;
        // Result event reported an error (`is_error: true` / `status != "SUCCESS"`), even though
        // the process exited 0. Counts like a non-zero exit.
        let result_error = state.finished() == Some(false)
            && outcome.exit == Some(0)
            && !outcome.stalled
            && !outcome.timed_out;
        // The hand-off and the stage log want words, not the event stream. Plain lines are kept
        // too: a note printed between JSON lines is not an event, and dropping it loses it.
        let plain = plain_lines.into_string();
        if state.saw_events() {
            outcome.stdout = stage_text(&state.final_text(), &plain);
        }
        // Leave uncommitted edits in the worktree when interrupted instead of committing mid-work.
        if outcome.cancelled || stop.is_requested() {
            let code = stop.exit_code().unwrap_or(130);
            let how = interrupted_how(code, last_action.as_deref());
            let secs = started.elapsed().as_secs();
            let times = relay_log::format_stage_times(agent_secs, None);
            let repair_note = match current_repair {
                Some((round, max)) => format!(" (repair {round}/{max})"),
                None => String::new(),
            };
            let _ = writeln!(
                w,
                "stage {stage}  {:<13}{repair_note} {how}, {times}, acceptance: skipped",
                f.agent.binary,
            );
            if let Some(log) = log.as_mut() {
                let mut info = json!({
                    "agent": f.agent.binary,
                    "model": model,
                    "how": how,
                    "exit": outcome.exit,
                    "timed_out": outcome.timed_out,
                    "stalled": outcome.stalled,
                    "interrupted": true,
                    "ended_early": false,
                    "tool_calls": tool_calls,
                    "last_action": last_action,
                    "secs": secs,
                    "agent_secs": agent_secs,
                    "check_secs": json!(null),
                    "files": 0,
                    "accepted": false,
                    "accept_timed_out": false,
                    "usage_limit": json!(null),
                    "settled": "Skipped",
                    "ignored_new": Vec::<String>::new(),
                });
                if let (Some((round, max)), Some(obj)) = (current_repair, info.as_object_mut()) {
                    obj.insert("repair".to_string(), json!(round));
                    obj.insert("repair_max".to_string(), json!(max));
                }
                log.stage(stage, &outcome.stdout, &outcome.stderr, "", info);
            }
            return finish_interrupted(w, &wt, &mut log, code);
        }
        // Whatever the agent did with branches (made its own, committed itself, went detached),
        // make the relay branch hold its work: that is the branch the user is told to merge.
        // An agent that deleted its worktree (or the .git inside it) leaves nothing to take.
        let worktree_gone = !wt.path.join(".git").exists();
        let settled = if worktree_gone {
            Settled::Unrelated
        } else {
            let label = format!("relay stage {stage}: {}", f.agent.binary);
            wt.settle(&before, &earlier, &tip_before, &label)
        };
        let taken = !matches!(
            settled,
            Settled::UserBranch(_) | Settled::Unrelated | Settled::CommitFailed(_)
        );
        // A branch left aside is still the agent's: a later one may go back to it.
        if let Settled::Adopted(b) | Settled::LeftAside(b) = &settled {
            if b != DETACHED {
                adopted.push(b.clone());
            }
        }
        let status_before = if taken { wt.status_lines() } else { Vec::new() };
        let files = if taken {
            git(&wt.path, &["diff", "--name-only", &tip_before, "HEAD"])
                .lines()
                .count()
        } else {
            0
        };
        let (accept_interrupted, accept_outcome, accept_unavailable, check_secs) =
            if stop.is_requested() {
                (true, None, None, None)
            } else if let Some(host) = &accept_host {
                let ref_name = ref_cleanup
                    .as_mut()
                    .map(|c| {
                        c.active = true;
                        c.ref_name.clone()
                    })
                    .unwrap_or_else(|| relay_remote::check_ref_name(&wt.branch));
                let commit = git(
                    &wt.repo,
                    &[
                        "rev-parse",
                        "--verify",
                        &format!("refs/heads/{}", wt.branch),
                    ],
                )
                .trim()
                .to_string();
                if commit.is_empty() {
                    (
                        false,
                        None,
                        Some(format!("could not resolve commit for {}", wt.branch)),
                        None,
                    )
                } else {
                    let check_started = Instant::now();
                    let res = {
                        let mut noted_wait = false;
                        let mut notify_wait = || {
                            if !noted_wait {
                                noted_wait = true;
                                let _ = writeln!(
                                    w,
                                    "note: waiting for remote check lock on {}...",
                                    host.raw
                                );
                                let _ = w.flush();
                            }
                        };
                        relay_remote::run_check_with_retry_notify(
                            host,
                            path_var,
                            &wt.repo,
                            &commit,
                            &ref_name,
                            remote_subdir,
                            &opts.accept,
                            opts.accept_timeout,
                            clock.remote_retry_pause,
                            Some(stop.as_cancel()),
                            &mut notify_wait,
                        )
                    };
                    let check_secs = Some(check_started.elapsed().as_secs());
                    match res {
                        RemoteCheck::Ran(o) => {
                            let cancelled = o.cancelled || stop.is_requested();
                            (cancelled, Some(o), None, check_secs)
                        }
                        RemoteCheck::Cancelled => (true, None, None, check_secs),
                        RemoteCheck::Unavailable(reason) => (false, None, Some(reason), check_secs),
                    }
                }
            } else {
                let accept = acceptance_command(&work_dir, &opts.accept);
                let check_started = Instant::now();
                let verdict = run_limited(accept, opts.accept_timeout, Some(stop.as_cancel()));
                let check_secs = Some(check_started.elapsed().as_secs());
                let cancelled = matches!(&verdict, Ok(o) if o.cancelled) || stop.is_requested();
                (cancelled, verdict.ok(), None, check_secs)
            };
        let idle_secs = match idle {
            Some(d) => d.as_secs(),
            None => agent_secs,
        };
        let mut how = if outcome.stalled {
            format!("stopped: no activity for {idle_secs}s")
        } else if outcome.timed_out {
            "stopped at the time limit".to_string()
        } else if ended_early {
            "ended without a final answer".to_string()
        } else if result_error {
            "ended with an error result".to_string()
        } else {
            match outcome.exit {
                Some(0) => "finished".to_string(),
                Some(c) => format!("exit {c}"),
                None if start_failed => "did not run".to_string(),
                None => "killed by a signal".to_string(),
            }
        };
        if let Some(action) = last_action
            .as_deref()
            .filter(|_| outcome.stalled || outcome.timed_out || ended_early)
        {
            how = format!("{how} (last: {action})");
        }
        if let (Some(host), Some(reason)) = (&accept_host, accept_unavailable) {
            let secs = started.elapsed().as_secs();
            let times = relay_log::format_stage_times(agent_secs, check_secs);
            let repair_note = match current_repair {
                Some((round, max)) => format!(" (repair {round}/{max})"),
                None => String::new(),
            };
            let _ = writeln!(
                w,
                "stage {stage}  {:<13}{repair_note} {how}, {times}, {files} file(s) changed, acceptance: UNAVAILABLE ({reason})",
                f.agent.binary,
            );
            if let Some(log) = log.as_mut() {
                let mut info = json!({
                    "agent": f.agent.binary,
                    "model": model,
                    "how": how,
                    "exit": outcome.exit,
                    "timed_out": outcome.timed_out,
                    "stalled": outcome.stalled,
                    "ended_early": ended_early,
                    "tool_calls": tool_calls,
                    "last_action": last_action,
                    "secs": secs,
                    "agent_secs": agent_secs,
                    "check_secs": check_secs,
                    "files": files,
                    "accepted": false,
                    "accept_timed_out": false,
                    "accept_unavailable": reason,
                    "usage_limit": json!(null),
                    "settled": format!("{settled:?}"),
                    "ignored_new": Vec::<String>::new(),
                });
                if let (Some((round, max)), Some(obj)) = (current_repair, info.as_object_mut()) {
                    obj.insert("repair".to_string(), json!(round));
                    obj.insert("repair_max".to_string(), json!(max));
                }
                log.stage(stage, &outcome.stdout, &outcome.stderr, "", info);
            }
            return finish_remote_unavailable(w, &wt, host, &reason, &mut log);
        }
        if accept_interrupted {
            let code = stop.exit_code().unwrap_or(130);
            let ran_accept = accept_outcome.is_some();
            let how = if ran_accept {
                format!("{} (acceptance interrupted)", signal_name(code))
            } else {
                interrupted_how(code, last_action.as_deref())
            };
            let accept_out = accept_outcome.map(|o| o.output()).unwrap_or_default();
            let label = if ran_accept { "interrupted" } else { "skipped" };
            let secs = started.elapsed().as_secs();
            let times = relay_log::format_stage_times(agent_secs, check_secs);
            let repair_note = match current_repair {
                Some((round, max)) => format!(" (repair {round}/{max})"),
                None => String::new(),
            };
            let _ = writeln!(
                w,
                "stage {stage}  {:<13}{repair_note} {how}, {times}, {files} file(s) changed, acceptance: {label}",
                f.agent.binary,
            );
            if let Some(log) = log.as_mut() {
                let mut info = json!({
                    "agent": f.agent.binary,
                    "model": model,
                    "how": how,
                    "exit": outcome.exit,
                    "timed_out": outcome.timed_out,
                    "stalled": outcome.stalled,
                    "interrupted": true,
                    "ended_early": ended_early,
                    "tool_calls": tool_calls,
                    "last_action": last_action,
                    "secs": secs,
                    "agent_secs": agent_secs,
                    "check_secs": check_secs,
                    "files": files,
                    "accepted": false,
                    "accept_timed_out": false,
                    "usage_limit": json!(null),
                    "settled": format!("{settled:?}"),
                    "ignored_new": Vec::<String>::new(),
                });
                if let (Some((round, max)), Some(obj)) = (current_repair, info.as_object_mut()) {
                    obj.insert("repair".to_string(), json!(round));
                    obj.insert("repair_max".to_string(), json!(max));
                }
                log.stage(stage, &outcome.stdout, &outcome.stderr, &accept_out, info);
            }
            return finish_interrupted(w, &wt, &mut log, code);
        }
        let accept_changed: Vec<String> = if taken {
            wt.status_lines()
                .iter()
                .filter(|l| !status_before.contains(l))
                .map(|l| status_path(l).to_string())
                .collect()
        } else {
            Vec::new()
        };
        let nested: Vec<String> = status_before
            .iter()
            .map(|l| status_path(l).to_string())
            .collect();
        // Passing on files that are not on the relay branch is not a result the user can keep.
        let stage_accepted = matches!(&accept_outcome, Some(o) if o.exit == Some(0)) && taken;
        accept_timed_out = !stage_accepted && matches!(&accept_outcome, Some(o) if o.timed_out);
        acceptance_output = accept_outcome.map(|o| o.output()).unwrap_or_default();
        last_taken = taken;
        last_accept_passed = stage_accepted;
        dirty_from_accept = !accept_changed.is_empty();
        let secs = started.elapsed().as_secs();
        // Trustworthy usage-limit sources only: the stream's own limit event, the error field of
        // an error result, a retry/error event, or stderr / plain non-event output of an agent
        // that did not finish cleanly. Never ordinary assistant text, which may quote limit
        // phrases from code it works on. For the same reason only the last lines count: an agent
        // that was refused stops there. An agent that was refused once and still finished cleanly
        // has done its work.
        let clean_finish = outcome.exit == Some(0)
            && !ended_early
            && !result_error
            && !outcome.stalled
            && !outcome.timed_out;
        let stopped_by_relay = outcome.timed_out || outcome.stalled;
        let allow_stderr = !stopped_by_relay || state.main_progress() == 0;
        let plain_limit = plain_limit
            .filter(|(_, _, lines_after)| *lines_after < 8)
            .map(|(msg, at, _)| (msg, at));
        // Track (message, arrival_time) together so "resets 9pm" is read against when the limit
        // arrived, falling back to `agent_stopped_at` when arrival is unknown (stderr).
        let out_of_usage = state
            .usage_limit()
            .filter(|_| !clean_finish)
            .map(|m| (m.to_string(), agent_stopped_at))
            .or_else(|| {
                state
                    .error_result_text()
                    .and_then(|t| relay_log::usage_limit_line(&last_lines(t)))
                    .map(|m| (m, error_result_at.unwrap_or(agent_stopped_at)))
            })
            .or_else(|| {
                (!clean_finish)
                    .then(|| {
                        state
                            .last_retry()
                            .and_then(relay_log::usage_limit_line)
                            .map(|m| (m, retry_at.unwrap_or(agent_stopped_at)))
                    })
                    .flatten()
            })
            .or_else(|| {
                (!clean_finish && allow_stderr)
                    .then(|| {
                        relay_log::usage_limit_line(&last_lines(&outcome.stderr))
                            .map(|m| (m, agent_stopped_at))
                    })
                    .flatten()
            })
            .or_else(|| (!clean_finish).then_some(plain_limit.clone()).flatten());
        let resets_at = out_of_usage.as_ref().and_then(|(msg, seen_at)| {
            state
                .usage_limit_resets_at()
                .or_else(|| parse_reset_time(msg, *seen_at))
                .or_else(|| {
                    state.error_result_text().and_then(|t| {
                        parse_reset_time(
                            &last_lines(t),
                            error_result_at.unwrap_or(agent_stopped_at),
                        )
                    })
                })
                .or_else(|| {
                    (!clean_finish)
                        .then(|| {
                            state.last_retry().and_then(|t| {
                                parse_reset_time(t, retry_at.unwrap_or(agent_stopped_at))
                            })
                        })
                        .flatten()
                })
                .or_else(|| {
                    (!clean_finish && allow_stderr)
                        .then(|| parse_reset_time(&last_lines(&outcome.stderr), agent_stopped_at))
                        .flatten()
                })
                .or_else(|| {
                    (!clean_finish)
                        .then(|| {
                            plain_limit
                                .as_ref()
                                .and_then(|(_, at)| parse_reset_time(&last_lines(&plain), *at))
                        })
                        .flatten()
                })
        });
        let out_of_usage = out_of_usage.map(|(m, _)| m);
        // For a failed stage without a trustworthy limit signal, keep checking earlier words
        // (when nothing changed) or stderr so a retry is still suppressed.
        let spoken = spoken.into_string();
        let limit = if out_of_usage.is_some() {
            out_of_usage.clone()
        } else if !stage_accepted && (outcome.exit != Some(0) || ended_early || result_error) {
            let stderr = if allow_stderr {
                outcome.stderr.as_str()
            } else {
                ""
            };
            if files == 0 {
                let text = words_for_limit(&spoken, stderr);
                relay_log::usage_limit_line(&text)
            } else {
                relay_log::usage_limit_line(stderr)
            }
        } else {
            None
        };
        if let Some(msg) = &out_of_usage {
            ended_out_of_usage = Some((f.agent.binary.to_string(), msg.clone(), resets_at));
            out_of_usage_passed = stage_accepted;
        } else if clean_finish {
            ended_out_of_usage = None;
            out_of_usage_passed = false;
        }
        // Refuse a later agent's unclean pass only when the check already passed as the usage ran
        // out (it then proves nothing). A stage cut off by a usage limit never settles.
        accepted = stage_accepted && out_of_usage.is_none() && !out_of_usage_passed;
        if accepted {
            ended_out_of_usage = None;
        }
        let verdict = if stage_accepted {
            "PASSED".to_string()
        } else if accept_timed_out {
            format!(
                "FAILED (stopped at the {}s limit; see --accept-timeout)",
                opts.accept_timeout.as_secs()
            )
        } else {
            "FAILED".to_string()
        };
        let limit_note = if let Some(l) = out_of_usage.as_deref() {
            format!("  (out of usage: \"{l}\")")
        } else if let Some(l) = limit.as_deref() {
            format!("  (looks like a usage limit: \"{l}\")")
        } else {
            String::new()
        };
        let repair_note = match current_repair {
            Some((round, max)) => format!(" (repair {round}/{max})"),
            None => String::new(),
        };
        let times = relay_log::format_stage_times(agent_secs, check_secs);
        let _ = writeln!(
            w,
            "stage {stage}  {:<13}{repair_note} {how}, {times}, {files} file(s) changed, acceptance: {verdict}{limit_note}",
            f.agent.binary,
        );
        let name = f.agent.binary;
        let settle_note = match &settled {
            Settled::Ours => None,
            Settled::Adopted(b) => Some(format!(
                "note: {name} left the relay branch (it worked on {b}); its work was moved onto {}",
                wt.branch
            )),
            Settled::LeftAside(b) => Some(format!(
                "note: {name} committed on {b}, which does not build on the earlier work on {}; it was not taken (look: git log -p {}..{b})",
                wt.branch, wt.base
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
            Settled::CommitFailed(why) => Some(format!(
                "note: what {name} left could not be committed ({}); its edits are uncommitted in the worktree",
                commit_failure(why)
            )),
        };
        if left_running {
            let _ = writeln!(
                w,
                "note: {name} gave its final answer but did not exit; relay stopped it"
            );
        }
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
        let mut off_branch = Vec::new();
        if !nested.is_empty() {
            off_branch.push(format!(
                "edits inside {} (a submodule or nested repository) are not on the relay branch; the acceptance command may have passed only thanks to them",
                some_of(&nested)
            ));
        }
        if !accept_changed.is_empty() {
            off_branch.push(format!(
                "the acceptance command changed files that are not on the relay branch: {}",
                some_of(&accept_changed)
            ));
        }
        for n in &off_branch {
            let _ = writeln!(w, "note: {n}");
        }
        if let Some(log) = log.as_mut() {
            let mut info = json!({
                "agent": f.agent.binary,
                "model": model,
                "how": how,
                "exit": outcome.exit,
                "timed_out": outcome.timed_out,
                "stalled": outcome.stalled,
                "ended_early": ended_early,
                "tool_calls": tool_calls,
                "last_action": last_action,
                "secs": secs,
                "agent_secs": agent_secs,
                "check_secs": check_secs,
                "files": files,
                "accepted": stage_accepted,
                "accept_timed_out": accept_timed_out,
                "usage_limit": limit,
                "out_of_usage": out_of_usage.is_some(),
                "resets_at": resets_at,
                "settled": format!("{settled:?}"),
                "ignored_new": ignored_new,
            });
            if let (Some((round, max)), Some(obj)) = (current_repair, info.as_object_mut()) {
                obj.insert("repair".to_string(), json!(round));
                obj.insert("repair_max".to_string(), json!(max));
            }
            log.stage(
                stage,
                &outcome.stdout,
                &outcome.stderr,
                &acceptance_output,
                info,
            );
        }
        if out_of_usage.is_some() {
            exhausted.insert(
                name.to_string(),
                ExhaustedAgent {
                    chain_index: index,
                    resets_at,
                },
            );
        }
        if accepted {
            accepted_off_branch = off_branch;
            accepted_early = ended_early;
            accepted_stop = if outcome.stalled {
                Some("stalled")
            } else if outcome.timed_out {
                Some("stopped at the time limit")
            } else {
                None
            };
            let ended = if ended_early || outcome.stalled || outcome.timed_out {
                None
            } else if result_error {
                Some("an error result".to_string())
            } else {
                match outcome.exit {
                    Some(0) => None,
                    Some(c) => Some(format!("exit {c}")),
                    None if start_failed => None,
                    None => Some("a signal".to_string()),
                }
            };
            accepted_cut_off = ended.map(|ended| {
                format!(
                    "the accepted stage ended with {ended}: the agent may have been cut off, so the task may be unfinished"
                )
            });
        }
        // When an agent finished normally and changed files but the check failed, give the same
        // agent up to `--repair` more rounds before moving on.
        let do_repair = opts.repair > 0
            && repairs_done < opts.repair
            && !accepted
            && taken
            && clean_finish
            && files > 0
            && out_of_usage.is_none()
            && limit.is_none();
        if do_repair {
            repairs_done += 1;
            current_repair = Some((repairs_done, opts.repair));
            let _ = writeln!(
                w,
                "note: {name} ended normally and changed {files} file(s), but acceptance failed; repair {repairs_done}/{}",
                opts.repair
            );
            previous = Some(PreviousRun {
                name: name.to_string(),
                outcome,
                no_claim: false,
                out_of_usage: false,
                accept_passed: stage_accepted,
            });
            continue;
        }
        // A stall on the last usable agent is one silent run, not a result. Ending without a final
        // answer is the same kind of miss. Try that agent once more. A time limit, an ordinary
        // failure, or a usage limit is not worth another run, and one retry is the cap.
        let is_last = chain[index + 1..].iter().all(|(later, _)| {
            !is_usable_now(later.agent.binary, &exhausted, clock, (clock.now_secs)())
        });
        let retry = is_last
            && (outcome.stalled || ended_early)
            && !accepted
            && taken
            && limit.is_none()
            && !retried;
        if retry {
            let why = if ended_early {
                "ended without a final answer"
            } else {
                "went silent"
            };
            let _ = writeln!(w, "note: {name} {why}; trying it once more");
            retried = true;
            current_repair = None;
            previous = Some(PreviousRun {
                name: name.to_string(),
                outcome,
                no_claim: ended_early,
                out_of_usage: false,
                accept_passed: stage_accepted,
            });
            continue;
        }
        if accepted || !taken {
            // nothing usable to hand to the next agent: it would start from a worktree the relay
            // branch does not describe
            break;
        }
        let was_out_of_usage = out_of_usage.is_some();
        previous = Some(PreviousRun {
            name: name.to_string(),
            outcome,
            no_claim: ended_early || result_error || was_out_of_usage,
            out_of_usage: was_out_of_usage,
            accept_passed: stage_accepted,
        });
        repairs_done = 0;
        current_repair = None;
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
        if accepted_early {
            cautions.push(
                "the accepted stage ended without a final answer: the agent was still working, so the task may be unfinished"
                    .to_string(),
            );
        } else if let Some(why) = accepted_stop {
            cautions.push(format!(
                "the accepted stage was {why}: the agent was still working, so the task may be unfinished"
            ));
        } else if let Some(caution) = accepted_cut_off {
            cautions.push(caution);
        }
        cautions.append(&mut accepted_off_branch);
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
        if let Some((agent, message, resets_at)) = &ended_out_of_usage {
            log.set(
                "out_of_usage",
                json!({
                    "agent": agent,
                    "message": message,
                    "resets_at": resets_at,
                }),
            );
        }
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
    } else if let (true, Some((agent, message, _))) = (last_accept_passed, &ended_out_of_usage) {
        let _ = writeln!(
            w,
            "\nNot finished: {agent} ran out of usage ({message}). The acceptance command passes, but the task may be incomplete.\n\
             Review:  git diff {base}..{branch}\n\
             Keep it:  git merge {branch}   (worktree: {work})"
        );
        note_log(w, &log);
        1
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

    #[test]
    fn small_input_is_unchanged() {
        let fresh = TailText::default();
        assert_eq!(fresh.into_string(), "");

        let mut t = TailText::default();
        t.push_line("one");
        t.push_line("two");
        t.push_line("three");
        assert_eq!(t.into_string(), "one\ntwo\nthree");

        let mut multi = TailText::default();
        multi.push_line("α");
        multi.push_line("");
        multi.push_line("ββ");
        multi.push_line("你");
        assert_eq!(multi.into_string(), "α\n\nββ\n你");

        let mut spoken = TailText::default();
        let mut plain = TailText::default();
        let tool = r#"{"type":"tool_call","subtype":"completed","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"echo hi"},"result":{"stdout":"usage limit reached, resets at 5pm"}}}}"#;
        for line in [
            "hello",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"said"}]}}"#,
            "plain line",
            tool,
            r#"{"type":"retry","message":"rate limit reached"}"#,
            "",
        ] {
            note_stdout_line(&mut spoken, &mut plain, line);
        }
        assert_eq!(
            spoken.into_string(),
            "hello\nsaid\nplain line\nrate limit reached"
        );
        let plain = plain.into_string();
        assert_eq!(plain, "hello\nplain line");
        assert!(!plain.contains("echo hi"));
        assert_eq!(stage_text("final", &plain), "final\nhello\nplain line");
        assert_eq!(stage_text("", &plain), "hello\nplain line");
        assert_eq!(stage_text("final\n", "x"), "final\nx");
        assert_eq!(stage_text("final", ""), "final");
    }

    #[test]
    fn order_is_kept_when_the_oldest_text_is_dropped() {
        let mut full = String::new();
        let mut t = TailText::default();
        for i in 0..80_000 {
            if !full.is_empty() {
                full.push('\n');
            }
            let line = format!("行{i:05}");
            full.push_str(&line);
            t.push_line(&line);
        }
        assert!(t.accounted() <= TAIL_LIMIT);
        let got = t.into_string();
        assert!(
            got.len() < full.len(),
            "the cap should drop the oldest lines"
        );
        assert!(got.len() <= TAIL_LIMIT);
        assert!(
            full.ends_with(&got),
            "the kept text should be a suffix, len {}",
            got.len()
        );
        assert!(got.ends_with("行79999"), "last line missing");
        assert!(!got.contains("行00000"));
    }

    #[test]
    fn the_cut_falls_on_a_char_boundary() {
        let mut big = String::new();
        while big.len() < TAIL_LIMIT + 64 {
            big.push('你');
        }
        // A byte cut of the last `TAIL_LIMIT - LINE_OVERHEAD` bytes lands inside `你`.
        let max_keep = TAIL_LIMIT - LINE_OVERHEAD;
        assert!(big.len() > max_keep);
        let naive = big.len() - max_keep;
        assert!(
            !big.is_char_boundary(naive),
            "the fixture should straddle a character at {naive}"
        );

        let mut t = TailText::default();
        t.push_line(&big);
        let out = t.into_string();
        assert!(!out.is_empty());
        assert!(out.len() + LINE_OVERHEAD <= TAIL_LIMIT);
        assert_eq!(out.len() % "你".len(), 0);
        assert!(out.chars().all(|c| c == '你'));
        assert!(big.ends_with(&out));
    }

    #[test]
    fn millions_of_tiny_lines_stay_bounded() {
        let started = std::time::Instant::now();
        let mut t = TailText::default();
        for _ in 0..2_000_000 {
            t.push_line("y");
        }
        t.push_line("END");
        assert!(t.accounted() <= TAIL_LIMIT);
        assert!(t.buf.len() <= TAIL_LIMIT * 2);
        assert!(t.starts.len() <= TAIL_LIMIT / LINE_OVERHEAD);
        let out = t.into_string();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "took {:?}",
            started.elapsed()
        );
        assert!(out.len() <= TAIL_LIMIT);
        assert!(out.ends_with("\nEND"));
        assert!(out
            .bytes()
            .all(|b| matches!(b, b'y' | b'\n' | b'E' | b'N' | b'D')));
        let lines = out.bytes().filter(|&b| b == b'\n').count() + 1;
        // Without a per-line charge, `y\n` would fill the cap with about half a million lines.
        assert!(lines <= TAIL_LIMIT / LINE_OVERHEAD, "lines {lines}");
        assert!(lines < 200_000, "lines {lines}");
    }

    #[test]
    fn empty_lines_count_toward_the_cap() {
        let mut t = TailText::default();
        for _ in 0..200_000 {
            t.push_line("");
        }
        assert!(t.accounted() <= TAIL_LIMIT);
        assert!(t.starts.len() < 200_000);
        assert!(t.starts.len() <= TAIL_LIMIT / LINE_OVERHEAD);
        let out = t.into_string();
        assert!(out.len() <= TAIL_LIMIT);
        assert!(out.len() < TAIL_LIMIT / 2, "len {}", out.len());
        assert!(out.bytes().all(|b| b == b'\n'));
    }

    #[test]
    fn a_usage_limit_phrase_in_the_kept_tail_is_found() {
        let mut spoken = TailText::default();
        spoken.push_line("older-marker-9f3a quota exceeded at the start");
        for _ in 0..200_000 {
            spoken.push_line("yes");
        }
        spoken.push_line("you have reached your usage limit");
        let spoken = spoken.into_string();
        assert!(spoken.len() <= TAIL_LIMIT);
        assert!(!spoken.contains("older-marker-9f3a"));
        assert!(!spoken.contains("quota exceeded"));
        assert_eq!(
            crate::relay_log::usage_limit_line(&words_for_limit(&spoken, "")).as_deref(),
            Some("you have reached your usage limit")
        );
    }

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
            accept_host: None,
            accept_timeout: Duration::from_secs(600),
            stage_timeout: timeout,
            repair: 0,
            idle_timeout: None,
            result_grace: RESULT_GRACE,
            repo: repo.to_path_buf(),
            log_root: None,
            link: Vec::new(),
            wait_for_limit: None,
        }
    }

    #[test]
    fn an_acceptance_stopped_at_its_limit_is_said_so_and_handed_on() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo slow > state.txt");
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
        o.accept =
            "echo partial; if grep -q slow state.txt; then sleep 30; fi; grep -q fixed state.txt"
                .into();
        o.accept_timeout = Duration::from_secs(1);
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("acceptance: FAILED (stopped at the 1s limit; see --accept-timeout)"),
            "{text}"
        );
        assert!(!text.contains("on the untouched checkout"), "{text}");
        let prompt = std::fs::read_to_string(rec.path().join("prompt2.txt")).unwrap();
        assert!(
            prompt.contains(
                "(The command was stopped at the 1s time limit, so this output is partial.)\npartial"
            ),
            "{prompt}"
        );
        let run = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run["stages"][0]["accept_timed_out"], true);
        assert_eq!(run["stages"][1]["accept_timed_out"], false);
    }

    #[test]
    fn a_pre_run_that_hits_the_limit_is_noted_and_the_relay_goes_on() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept = "if grep -q broken state.txt; then sleep 30; fi; grep -q fixed state.txt".into();
        o.accept_timeout = Duration::from_secs(1);
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        let note = "note: the acceptance command did not finish within 1s on the untouched checkout; use --accept-timeout to give it longer";
        assert_eq!(text.matches(note).count(), 1, "{text}");
        assert!(text.find(note) < text.find("stage 1"), "{text}");
        assert!(text.contains("acceptance: PASSED"), "{text}");
        assert_eq!(
            crate::relay_log::runs(logs.path())[0]["preflight"],
            "timed out"
        );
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
        assert!(!text.contains("--accept-timeout"), "{text}");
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
            text.contains("out of usage") && text.contains("Resets at 5pm"),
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
        assert!(text.contains("out of usage"), "{text}");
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

        let empty = handoff_packet("T", "agy", 2, "", "nope", Some(""));
        assert!(empty.contains("finished and left no report"), "{empty}");
        assert!(!empty.contains("did not finish normally"), "{empty}");
        let blank = handoff_packet("T", "agy", 2, "", "nope", Some(" \n"));
        assert!(blank.contains("finished and left no report"), "{blank}");

        let missing = handoff_packet("T", "agy", 2, " a.py | 2 +-", &long, None);
        let stderr = format!(
            "ignore-this-earlier-error\npermission {}\n",
            "y".repeat(400)
        );
        let with_err = attach_last_error(missing, &stderr);
        assert!(with_err.contains("did not finish normally"), "{with_err}");
        assert!(
            with_err.contains("The agent's last error output:"),
            "{with_err}"
        );
        assert!(
            with_err.contains("Nobody can approve commands in this run: avoid the refused command and work with simple commands and your edit tools."),
            "{with_err}"
        );
        assert!(
            !with_err.contains("ignore-this-earlier-error"),
            "{with_err}"
        );
        assert!(!with_err.contains(&"y".repeat(400)), "{with_err}");
        assert!(
            with_err.contains("END") && with_err.len() < 4500,
            "{}",
            with_err.len()
        );
        let err_at = with_err.find("last error output").unwrap();
        let cont_at = with_err.find("Continue from the current state").unwrap();
        assert!(err_at < cont_at, "{with_err}");

        let plain_err = attach_last_error(
            handoff_packet("T", "agy", 2, "", "nope", None),
            "compiler failed\n",
        );
        assert!(plain_err.contains("compiler failed"), "{plain_err}");
        assert!(!plain_err.contains("Nobody can approve"), "{plain_err}");
    }

    #[test]
    fn tool_output_is_not_the_agents_words() {
        let tool = r#"{"type":"tool_call","subtype":"completed","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"echo hi"},"result":{"stdout":"usage limit reached, resets at 5pm"}}}}"#;
        assert!(spoken_on_line(tool).is_empty(), "{tool}");
        let agy_tool = r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{"output":"quota exceeded","parameters":{"CommandLine":"echo hi"}}}}"#;
        assert!(spoken_on_line(agy_tool).is_empty(), "{agy_tool}");
        let err = r#"{"event":"step_update","step_update":{"step_index":1,"state":"ERROR","step_type":"error","message":"quota exceeded, resets in 2 hours"}}"#;
        assert_eq!(
            spoken_on_line(err),
            vec!["quota exceeded, resets in 2 hours".to_string()]
        );
        let user = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"429 quota exhaustive"}]}}"#;
        assert!(spoken_on_line(user).is_empty(), "{user}");
        let thinking = r#"{"type":"thinking","text":"quota exceeded"}"#;
        assert!(spoken_on_line(thinking).is_empty(), "{thinking}");
        let system = r#"{"type":"system","subtype":"status"}"#;
        assert!(spoken_on_line(system).is_empty(), "{system}");
        let background = r#"{"type":"tool_call","subtype":"completed","call_id":"s","tool_call":{"shellToolCall":{"args":{"command":"sleep 20"},"result":{"success":{"stdout":"usage limit reached"},"isBackground":true}}}}"#;
        assert!(spoken_on_line(background).is_empty(), "{background}");
        assert_eq!(
            spoken_on_line(r#"{"type":"error","message":"quota exceeded"}"#),
            vec!["quota exceeded".to_string()]
        );
        assert_eq!(
            spoken_on_line(r#"{"error":{"message":"rate limit reached"}}"#),
            vec!["rate limit reached".to_string()]
        );
        assert_eq!(
            spoken_on_line(r#"{"type":"retry","message":"rate limit reached"}"#),
            vec!["rate limit reached".to_string()]
        );
        assert_eq!(
            spoken_on_line("not json, usage limit"),
            vec!["not json, usage limit".to_string()]
        );
        assert!(json_object_line(tool));
        assert!(!json_object_line("not json, usage limit"));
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
            r#"{"type":"tool_call","subtype":"started","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"cargo test"}}}}"#
                .to_string(),
            r#"{"type":"tool_call","subtype":"completed","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"cargo test"}}}}"#
                .to_string(),
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo test"}}]}}"#
                .to_string(),
            format!(
                r#"{{"type":"result","subtype":"success","is_error":false,"result":"{readable}","session_id":"{raw}"}}"#
            ),
            format!(
                r#"{{"event":"init","conversation_id":"{raw}","init":{{"model":"test-model"}}}}"#
            ),
            format!(
                r#"{{"event":"step_update","step_update":{{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"{readable}"}}}}"#
            ),
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"cargo test"}}}}"#
                .to_string(),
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
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(8));
        o.idle_timeout = Some(Duration::from_secs(1));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("stopped: no activity for 1s"), "{text}");
        assert!(!text.contains("trying it once more"), "{text}");
        assert!(
            text.contains("stage 2") && text.contains("acceptance: PASSED"),
            "{text}"
        );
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
        assert!(
            text.contains("note: agy went silent; trying it once more"),
            "{text}"
        );
        assert!(
            text.contains("stage 1") && text.contains("stage 2"),
            "{text}"
        );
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
        assert!(
            text.contains("finished") && text.contains("acceptance: PASSED"),
            "{text}"
        );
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
        assert!(!text.contains("may have been cut off"), "{text}");
        assert!(!text.contains("Accepted. Review:"), "{text}");
        let run = &crate::relay_log::runs(logs.path())[0];
        let cautions = run["cautions"].as_array().unwrap();
        assert!(
            cautions
                .iter()
                .any(|c| c.as_str().unwrap().contains("may be unfinished")),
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

    #[test]
    fn a_usage_limit_in_the_agents_own_words_is_seen_even_when_the_final_answer_hides_it() {
        let bin = tempfile::tempdir().unwrap();
        let stopped = r#"{"type":"result","is_error":true,"result":"stopped"}"#;
        // The result is all final_text keeps. The limit phrase lives only in an earlier event.
        let cases = [
            (
                "retry",
                r#"{"type":"retry","message":"rate limit reached, resets at 5pm"}"#,
                "rate limit reached",
                "(out of usage:",
            ),
            (
                "assistant",
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"you have reached your usage limit"}]}}"#,
                "usage limit",
                // The agent's own words are never proof; they only stop a retry.
                "(looks like a usage limit:",
            ),
            (
                "agy error",
                r#"{"event":"step_update","step_update":{"step_index":1,"state":"ERROR","step_type":"error","message":"quota exceeded, resets in 2 hours"}}"#,
                "quota exceeded",
                "(out of usage:",
            ),
        ];
        for (label, line, phrase, note) in cases {
            script(
                bin.path(),
                "agy",
                &format!("{}\n{}\nexit 1", echo_json(line), echo_json(stopped)),
            );
            let r = repo();
            let mut out = Vec::new();
            let code = run(
                &mut out,
                bin.path().as_os_str(),
                &opts(r.path(), &["agy"], Duration::from_secs(20)),
            );
            let text = String::from_utf8(out).unwrap();
            assert_eq!(code, 1, "{label}: {text}");
            assert!(
                text.contains(note) && text.contains(phrase),
                "{label}: the phrase is not in the final answer: {text}"
            );
        }

        let tool = r#"{"type":"tool_call","subtype":"completed","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"echo hi"},"result":{"stdout":"usage limit reached, resets at 5pm"}}}}"#;
        script(
            bin.path(),
            "agy",
            &format!("{}\n{}\nexit 1", echo_json(tool), echo_json(stopped)),
        );
        let r = repo();
        let mut out = Vec::new();
        run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["agy"], Duration::from_secs(20)),
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            !text.contains("looks like a usage limit"),
            "tool output must not count: {text}"
        );

        // Exit 0 and no result: a usage limit still blocks the retry a stall would get.
        let said = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"you have reached your usage limit"}]}}"#;
        let rec = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            &format!(
                "{}\necho x >> {}/starts.txt\nexit 0",
                echo_json(said),
                rec.path().display()
            ),
        );
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.idle_timeout = Some(Duration::from_secs(1));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("ended without a final answer"), "{text}");
        assert!(text.contains("looks like a usage limit"), "{text}");
        assert!(!text.contains("trying it once more"), "{text}");
        assert!(!text.contains("stage 2"), "{text}");
        let starts = std::fs::read_to_string(rec.path().join("starts.txt")).unwrap();
        assert_eq!(starts.lines().count(), 1, "{text}\n{starts}");
    }

    #[test]
    fn plain_stdout_lines_stay_in_the_log_and_the_hand_off() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let readable = "relay-readable-verdict-9f3a";
        let plain = "plain-note-not-json-9f3a";
        let secret = "secret-session-9f3a";
        let result = format!(
            r#"{{"type":"result","subtype":"success","is_error":false,"result":"{readable}"}}"#
        );
        let junk = format!(r#"{{"session_id":"{secret}","leftover":true}}"#);
        script(
            bin.path(),
            "agy",
            &format!(
                "{}\n{}\n/bin/echo '{plain}'",
                echo_json(&result),
                echo_json(&junk)
            ),
        );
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
        let readable_at = prompt.find(readable).unwrap_or_else(|| panic!("{prompt}"));
        let plain_at = prompt.find(plain).unwrap_or_else(|| panic!("{prompt}"));
        assert!(
            readable_at < plain_at,
            "the plain line follows the answer: {prompt}"
        );
        assert!(
            !prompt.contains(secret),
            "a JSON object is not stage text: {prompt}"
        );
        let run = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run["stages"][0]["ended_early"], false);
        let dir = logs.path().join(run["id"].as_str().unwrap());
        let agent_log = std::fs::read_to_string(dir.join("stage1.agent.log")).unwrap();
        assert!(
            agent_log.contains(readable) && agent_log.contains(plain),
            "{agent_log}"
        );
        assert!(!agent_log.contains(secret), "{agent_log}");
    }

    #[test]
    fn an_empty_clean_finish_is_not_described_as_a_failure() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "echo 'permission required: Execute `cargo test` was not run' >&2\nexit 0",
        );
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
        let prompt = std::fs::read_to_string(rec.path().join("prompt2.txt")).unwrap();
        assert!(prompt.contains("finished and left no report"), "{prompt}");
        assert!(!prompt.contains("did not finish normally"), "{prompt}");
        assert!(
            !prompt.contains("last error output") && !prompt.contains("Nobody can approve"),
            "an empty report is still a claim, so stderr is not added: {prompt}"
        );
    }

    #[test]
    fn a_stalled_last_agent_that_hit_a_usage_limit_is_not_retried() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let retry = r#"{"type":"retry","message":"rate limit reached, resets at 5pm"}"#;
        script(
            bin.path(),
            "agy",
            &format!(
                "{}\necho x >> {}/starts.txt\nsleep 30",
                echo_json(retry),
                rec.path().display()
            ),
        );
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(8));
        o.idle_timeout = Some(Duration::from_secs(1));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("stopped: no activity for 1s"), "{text}");
        assert!(
            text.contains("(out of usage:") && text.contains("rate limit reached"),
            "{text}"
        );
        assert!(!text.contains("trying it once more"), "{text}");
        assert!(!text.contains("stage 2"), "{text}");
        let starts = std::fs::read_to_string(rec.path().join("starts.txt")).unwrap();
        assert_eq!(starts.lines().count(), 1, "{text}\n{starts}");
    }

    #[test]
    fn an_agent_that_ends_without_a_final_answer_is_handed_on_with_its_last_error() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let init = r#"{"type":"system","subtype":"init","model":"grok-4.7"}"#;
        let tool = r#"{"type":"tool_call","subtype":"started","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"cargo test"}}}}"#;
        let trail = "Y".repeat(350);
        script(
            bin.path(),
            "grok",
            &format!(
                "{}\n{}\necho 'ignore-this-earlier-error' >&2\necho 'permission required: {trail}' >&2\nexit 0",
                echo_json(init),
                echo_json(tool),
            ),
        );
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "echo \"$2\" > {}/prompt2.txt; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let r = repo();
        let mut o = opts(r.path(), &["grok", "cursor-agent"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("ended without a final answer (last: shell: cargo test)"),
            "{text}"
        );
        assert!(!text.contains("trying it once more"), "{text}");
        let prompt = std::fs::read_to_string(rec.path().join("prompt2.txt")).unwrap();
        assert!(prompt.contains("did not finish normally"), "{prompt}");
        assert!(!prompt.contains("finished and left no report"), "{prompt}");
        assert!(
            prompt.contains("The agent's last error output:"),
            "{prompt}"
        );
        assert!(!prompt.contains("ignore-this-earlier-error"), "{prompt}");
        assert!(
            prompt.contains("Nobody can approve commands in this run: avoid the refused command and work with simple commands and your edit tools."),
            "{prompt}"
        );
        let full = format!("permission required: {trail}");
        let shown: String = full.chars().take(300).collect();
        assert!(prompt.contains(&shown), "{prompt}");
        assert!(
            !prompt.contains(&full),
            "the error line is cut to 300 chars"
        );
        assert!(prompt.len() < 4500, "{}", prompt.len());
        let run = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run["stages"][0]["ended_early"], true);
        assert_eq!(run["stages"][1]["ended_early"], false);
    }

    #[test]
    fn an_agent_that_ends_without_a_final_answer_is_retried_once_when_it_is_last() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let saw = rec.path().join("saw");
        let init = r#"{"type":"system","subtype":"init","model":"grok-4.7"}"#;
        let tool = r#"{"type":"tool_call","subtype":"started","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"cargo test"}}}}"#;
        let result = r#"{"type":"result","is_error":false,"result":"fixed it"}"#;
        script(
            bin.path(),
            "grok",
            &format!(
                "echo go >> {rec}/starts.txt\n\
if [ -f {saw} ]; then\n\
echo \"$2\" > {rec}/second.txt\n\
{done}\n\
echo fixed > state.txt\n\
exit 0\n\
fi\n\
touch {saw}\n\
{init}\n\
{tool}\n\
echo 'permission required: Execute `cargo test` was not run, as a headless run cannot ask for approval' >&2\n\
exit 0\n",
                rec = rec.path().display(),
                saw = saw.display(),
                done = echo_json(result),
                init = echo_json(init),
                tool = echo_json(tool),
            ),
        );
        let r = repo();
        let mut o = opts(r.path(), &["grok"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert_eq!(text.matches("trying it once more").count(), 1, "{text}");
        assert!(
            text.contains("note: grok ended without a final answer; trying it once more"),
            "{text}"
        );
        assert!(
            text.contains("stage 1") && text.contains("stage 2"),
            "{text}"
        );
        assert!(!text.contains("stage 3"), "{text}");
        let starts = std::fs::read_to_string(rec.path().join("starts.txt")).unwrap();
        assert_eq!(starts.lines().count(), 2, "{text}\n{starts}");
        let second = std::fs::read_to_string(rec.path().join("second.txt")).unwrap();
        assert!(second.contains("did not finish normally"), "{second}");
        assert!(second.contains("stage 2"), "{second}");
        assert!(
            second.contains("permission required: Execute `cargo test` was not run, as a headless run cannot ask for approval"),
            "{second}"
        );
        assert!(
            second.contains("Nobody can approve commands in this run: avoid the refused command and work with simple commands and your edit tools."),
            "{second}"
        );
        assert!(!second.contains("finished and left no report"), "{second}");
        let run = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run["stages"][0]["ended_early"], true);
        assert_eq!(run["stages"][1]["ended_early"], false);
    }

    #[test]
    fn an_accepted_stage_that_ended_without_a_final_answer_is_a_caution() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let tool = r#"{"type":"tool_call","subtype":"started","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"cargo test"}}}}"#;
        script(
            bin.path(),
            "grok",
            &format!(
                "{}\necho fixed > state.txt\necho 'permission required: Execute `cargo test` was not run, as a headless run cannot ask for approval' >&2\nexit 0",
                echo_json(tool),
            ),
        );
        let r = repo();
        let mut o = opts(r.path(), &["grok"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("acceptance: PASSED"), "{text}");
        assert!(
            text.contains("ended without a final answer (last: shell: cargo test)"),
            "{text}"
        );
        assert!(!text.contains("trying it once more"), "{text}");
        assert!(text.contains("Accepted, but check these first:"), "{text}");
        assert!(
            text.contains("the accepted stage ended without a final answer: the agent was still working, so the task may be unfinished"),
            "{text}"
        );
        assert!(!text.contains("may have been cut off"), "{text}");
        let run = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run["stages"][0]["ended_early"], true);
        let cautions = run["cautions"].as_array().unwrap();
        assert!(
            cautions
                .iter()
                .any(|c| c.as_str().unwrap().contains("ended without a final answer")),
            "{cautions:?}"
        );
    }

    #[test]
    fn an_accepted_stage_that_exited_nonzero_with_usage_limit_is_not_accepted() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let limit_line =
            "API error (status 402 Payment Required): Grok Build usage balance exhausted";
        script(
            bin.path(),
            "grok",
            &format!("echo fixed > state.txt\necho '{limit_line}' >&2\nexit 1"),
        );
        let r = repo();
        let mut o = opts(r.path(), &["grok"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        let stage_line = text
            .lines()
            .find(|l| l.contains("acceptance: PASSED"))
            .unwrap();
        assert!(stage_line.contains("exit 1"), "{stage_line}");
        assert!(
            stage_line.contains(&format!("out of usage: \"{limit_line}\"")),
            "{stage_line}"
        );
        let expected = format!(
            "Not finished: grok ran out of usage ({limit_line}). The acceptance command passes, but the task may be incomplete."
        );
        assert!(text.contains(&expected), "{text}");
        assert!(!text.contains("Accepted"), "{text}");
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run_rec["accepted"], false);
        assert_eq!(run_rec["out_of_usage"]["agent"], "grok");
        assert_eq!(run_rec["out_of_usage"]["message"], limit_line);
        assert_eq!(run_rec["stages"][0]["usage_limit"], limit_line);
        assert_eq!(run_rec["stages"][0]["out_of_usage"], true);

        // Non-zero exit without any usage limit still adds the caution without the limit suffix.
        script(
            bin.path(),
            "grok",
            "echo fixed > state.txt; echo boom >&2; exit 2",
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["grok"], Duration::from_secs(20)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains(
                "the accepted stage ended with exit 2: the agent may have been cut off, so the task may be unfinished"
            ),
            "{text}"
        );
        assert!(
            !text.contains("usage limit") && !text.contains("out of usage"),
            "{text}"
        );

        // Usage limit in stderr takes precedence over a decoy phrase in stdout.
        script(
            bin.path(),
            "grok",
            &format!(
                "echo 'the quota table is now sorted'\necho fixed > state.txt\necho '{limit_line}' >&2\nexit 1"
            ),
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["grok"], Duration::from_secs(20)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains(&expected), "{text}");

        // Usage limit in plain non-event output of a non-zero exit also marks out of usage.
        script(
            bin.path(),
            "grok",
            "echo 'you have reached your usage limit'\necho fixed > state.txt\nexit 1",
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["grok"], Duration::from_secs(20)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(
            text.contains("(out of usage: \"you have reached your usage limit\")"),
            "{text}"
        );

        // Tool output inside JSON events does not trigger out of usage.
        let tool = r#"{"type":"tool_call","subtype":"completed","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"echo hi"},"result":{"stdout":"usage limit reached, resets at 5pm"}}}}"#;
        script(
            bin.path(),
            "grok",
            &format!("{}\necho fixed > state.txt\nexit 1", echo_json(tool)),
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["grok"], Duration::from_secs(20)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("the accepted stage ended with exit 1: the agent may have been cut off"),
            "{text}"
        );
        assert!(
            !text.contains("usage limit") && !text.contains("out of usage"),
            "{text}"
        );
    }

    #[test]
    fn an_accepted_stage_killed_by_a_signal_is_a_caution() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        script(bin.path(), "grok", "echo fixed > state.txt\nkill -TERM $$");
        let r = repo();
        let mut o = opts(r.path(), &["grok"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("killed by a signal"), "{text}");
        assert!(text.contains("Accepted, but check these first:"), "{text}");
        let expected =
            "the accepted stage ended with a signal: the agent may have been cut off, so the task may be unfinished";
        assert!(text.contains(expected), "{text}");
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert!(run_rec["stages"][0]["usage_limit"].is_null());
        let cautions = run_rec["cautions"].as_array().unwrap();
        assert!(
            cautions.iter().any(|c| c.as_str() == Some(expected)),
            "{cautions:?}"
        );
    }

    #[test]
    fn a_failed_stage_that_changed_files_checks_only_stderr_for_a_usage_limit() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let limit_line =
            "API error (status 402 Payment Required): Grok Build usage balance exhausted";
        script(
            bin.path(),
            "grok",
            &format!("echo wip > state.txt\necho '{limit_line}' >&2\nexit 1"),
        );
        let r = repo();
        let mut o = opts(r.path(), &["grok"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("1 file(s) changed"), "{text}");
        assert!(
            text.contains("out of usage") && text.contains(limit_line),
            "{text}"
        );
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run_rec["stages"][0]["usage_limit"], limit_line);

        // With changed files, a limit-like phrase only in the agent's stdout is ignored.
        script(
            bin.path(),
            "grok",
            "echo 'the quota table is now sorted'\necho wip > state.txt\nexit 1",
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["grok"], Duration::from_secs(20)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("1 file(s) changed"), "{text}");
        assert!(!text.contains("usage limit"), "{text}");

        // A usage limit in stderr with changed files blocks a retry. Exit 0 without a result is not
        // a clean finish, so it also marks the agent out of usage.
        let rec = tempfile::tempdir().unwrap();
        let init = r#"{"type":"system","subtype":"init","model":"grok-4.7"}"#;
        let tool = r#"{"type":"tool_call","subtype":"started","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"cargo test"}}}}"#;
        script(
            bin.path(),
            "grok",
            &format!(
                "echo go >> {}/starts.txt\n{}\n{}\necho wip > state.txt\necho '{limit_line}' >&2\nexit 0",
                rec.path().display(),
                echo_json(init),
                echo_json(tool),
            ),
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["grok"], Duration::from_secs(20)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("ended without a final answer"), "{text}");
        assert!(
            text.contains("(out of usage:") && text.contains(limit_line),
            "{text}"
        );
        assert!(!text.contains("trying it once more"), "{text}");
        assert!(!text.contains("stage 2"), "{text}");
        let starts = std::fs::read_to_string(rec.path().join("starts.txt")).unwrap();
        assert_eq!(starts.lines().count(), 1, "{text}\n{starts}");
    }

    fn wait_pid(path: &Path, limit: Duration) -> i32 {
        let deadline = Instant::now() + limit;
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    return pid;
                }
            }
            assert!(
                Instant::now() < deadline,
                "pid file never appeared: {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_gone(pid: i32, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            // SAFETY: signal 0 only checks whether the process exists.
            let rc = unsafe { libc::kill(pid, 0) };
            if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn stopping_during_an_agent_kills_its_group_keeps_work_and_marks_run_interrupted() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let agent_pid_file = rec.path().join("agent.pid");
        let child_pid_file = rec.path().join("child.pid");
        script(
            bin.path(),
            "agy",
            &format!(
                "echo wip > state.txt\nsleep 30 &\nchild=$!\necho \"$child\" > {}\necho $$ > {}\nwait \"$child\"",
                child_pid_file.display(),
                agent_pid_file.display(),
            ),
        );
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let stop = StopFlag::new();
        let mut out = Vec::new();
        let (code, agent_pid, child_pid) = std::thread::scope(|s| {
            let stopper = s.spawn(|| {
                let agent_pid = wait_pid(&agent_pid_file, Duration::from_secs(5));
                let child_pid = wait_pid(&child_pid_file, Duration::from_secs(5));
                stop.request(130);
                (agent_pid, child_pid)
            });
            let code = run_with_stop(&mut out, bin.path().as_os_str(), &o, &stop);
            let (agent_pid, child_pid) = stopper.join().unwrap();
            (code, agent_pid, child_pid)
        });
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 130, "{text}");
        assert!(wait_gone(agent_pid, Duration::from_secs(2)), "agent alive");
        assert!(wait_gone(child_pid, Duration::from_secs(2)), "child alive");
        assert!(text.contains("Interrupted."), "{text}");
        assert!(text.contains("acceptance: skipped"), "{text}");
        assert!(!text.contains("stage 2"), "{text}");
        assert!(!text.contains("trying it once more"), "{text}");
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        let dir = logs.path().join(run_rec["id"].as_str().unwrap());
        assert_eq!(run_rec["finished"], false);
        assert!(run_rec["accepted"].is_null());
        assert_eq!(run_rec["interrupted"], true);
        assert_eq!(run_rec["exit_code"], 130);
        assert_eq!(run_rec["stages"].as_array().unwrap().len(), 1);
        assert_eq!(run_rec["stages"][0]["interrupted"], true);
        assert_eq!(run_rec["stages"][0]["accepted"], false);
        assert!(!dir.join("live.json").exists());
        assert!(!dir.join("checking.json").exists());
        let branch = run_rec["branch"].as_str().unwrap();
        let wt_path = Path::new(run_rec["worktree"].as_str().unwrap());
        assert!(text.contains(branch), "{text}");
        assert!(text.contains(&wt_path.display().to_string()), "{text}");
        assert!(wt_path.is_dir());
        assert_eq!(
            git(r.path(), &["show", &format!("{branch}:state.txt")]).trim(),
            "broken",
            "interrupted stage must not commit uncommitted edits"
        );
        assert_eq!(
            std::fs::read_to_string(wt_path.join("state.txt"))
                .unwrap()
                .trim(),
            "wip"
        );
    }

    #[test]
    fn stopping_during_acceptance_kills_its_group_and_marks_run_interrupted() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let ran = rec.path().join("ran");
        let accept_pid_file = rec.path().join("accept.pid");
        let child_pid_file = rec.path().join("accept_child.pid");
        script(
            bin.path(),
            "agy",
            &format!("echo wip > state.txt; touch {}", ran.display()),
        );
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        // Preflight exits 1 immediately; stage acceptance waits until killed.
        o.accept = format!(
            "if [ -f {} ]; then sleep 30 & child=$!; echo \"$child\" > {}; echo $$ > {}; wait \"$child\"; fi; exit 1",
            ran.display(),
            child_pid_file.display(),
            accept_pid_file.display(),
        );
        let stop = StopFlag::new();
        let mut out = Vec::new();
        let (code, accept_pid, child_pid) = std::thread::scope(|s| {
            let stopper = s.spawn(|| {
                let accept_pid = wait_pid(&accept_pid_file, Duration::from_secs(5));
                let child_pid = wait_pid(&child_pid_file, Duration::from_secs(5));
                stop.request(143);
                (accept_pid, child_pid)
            });
            let code = run_with_stop(&mut out, bin.path().as_os_str(), &o, &stop);
            let (accept_pid, child_pid) = stopper.join().unwrap();
            (code, accept_pid, child_pid)
        });
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 143, "{text}");
        assert!(
            wait_gone(accept_pid, Duration::from_secs(2)),
            "accept alive"
        );
        assert!(wait_gone(child_pid, Duration::from_secs(2)), "child alive");
        assert!(text.contains("Interrupted."), "{text}");
        assert!(text.contains("acceptance: interrupted"), "{text}");
        assert!(!text.contains("stage 2"), "{text}");
        assert!(!text.contains("trying it once more"), "{text}");
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        let dir = logs.path().join(run_rec["id"].as_str().unwrap());
        assert_eq!(run_rec["finished"], false);
        assert!(run_rec["accepted"].is_null());
        assert_eq!(run_rec["interrupted"], true);
        assert_eq!(run_rec["exit_code"], 143);
        assert_eq!(run_rec["stages"].as_array().unwrap().len(), 1);
        assert_eq!(run_rec["stages"][0]["interrupted"], true);
        assert_eq!(run_rec["stages"][0]["accepted"], false);
        assert!(!dir.join("live.json").exists());
        assert!(!dir.join("checking.json").exists());
        let branch = run_rec["branch"].as_str().unwrap();
        let wt_path = Path::new(run_rec["worktree"].as_str().unwrap());
        assert!(text.contains(branch), "{text}");
        assert!(text.contains(&wt_path.display().to_string()), "{text}");
        assert!(wt_path.is_dir());
    }

    #[test]
    fn missing_subdirectory_falls_back_to_worktree_root_and_says_so() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let missing = r.path().join("newpkg");
        std::fs::create_dir_all(&missing).unwrap();
        let mut o = opts(&missing, &["agy"], Duration::from_secs(20));
        o.accept = "grep -q fixed state.txt".into();
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(
                "note: newpkg/ does not exist in the worktree; running at the top of the worktree instead"
            ),
            "{text}"
        );
        let branch = git(r.path(), &["branch", "--list", "relay/*"])
            .trim()
            .trim_start_matches(['*', '+', ' '])
            .to_string();
        assert_eq!(
            git(r.path(), &["show", &format!("{branch}:state.txt")]).trim(),
            "fixed"
        );
    }

    #[test]
    fn an_error_result_with_exit_zero_is_treated_as_a_failed_stage() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let err_result =
            r#"{"type":"result","is_error":true,"result":"usage limit reached, resets at 5pm"}"#;
        script(
            bin.path(),
            "grok",
            &format!("{}\necho 'boom details' >&2\nexit 0", echo_json(err_result),),
        );
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "echo \"$2\" > {}/prompt2.txt; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let r = repo();
        let mut o = opts(r.path(), &["grok", "cursor-agent"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        let stage1 = text.lines().find(|l| l.starts_with("stage 1")).unwrap();
        assert!(stage1.contains("ended with an error result"), "{stage1}");
        assert!(!stage1.contains("finished"), "{stage1}");
        assert!(
            stage1.contains("out of usage") && stage1.contains("usage limit reached"),
            "{stage1}"
        );
        let prompt = std::fs::read_to_string(rec.path().join("prompt2.txt")).unwrap();
        assert!(
            prompt.contains("did not finish normally")
                && prompt.contains("ran out of its plan's usage part way"),
            "{prompt}"
        );
        assert!(
            !prompt.contains("What the previous agent said")
                && !prompt.contains("usage limit reached"),
            "{prompt}"
        );
        assert!(
            prompt.contains("The agent's last error output:") && prompt.contains("boom details"),
            "{prompt}"
        );
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run_rec["stages"][0]["how"], "ended with an error result");
        assert_eq!(run_rec["stages"][0]["ended_early"], false);
        assert!(run_rec["stages"][0]["usage_limit"]
            .as_str()
            .unwrap()
            .contains("usage limit reached"));

        // As the last agent, an error result with exit 0 is not retried.
        let rec2 = tempfile::tempdir().unwrap();
        let agy_err = r#"{"event":"result","result":{"status":"ERROR","error":"boom"}}"#;
        script(
            bin.path(),
            "agy",
            &format!(
                "echo go >> {}/starts.txt\n{}\nexit 0",
                rec2.path().display(),
                echo_json(agy_err),
            ),
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["agy"], Duration::from_secs(20)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("ended with an error result"), "{text}");
        assert!(!text.contains("trying it once more"), "{text}");
        assert!(!text.contains("stage 2"), "{text}");
        let starts = std::fs::read_to_string(rec2.path().join("starts.txt")).unwrap();
        assert_eq!(starts.lines().count(), 1, "{starts}");

        // When acceptance passes despite an error result with exit 0, add the verdict caution.
        let logs2 = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            &format!("{}\necho fixed > state.txt\nexit 0", echo_json(agy_err)),
        );
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.log_root = Some(logs2.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        let stage_line = text
            .lines()
            .find(|l| l.contains("acceptance: PASSED"))
            .unwrap();
        assert!(
            stage_line.contains("ended with an error result"),
            "{stage_line}"
        );
        let expected =
            "the accepted stage ended with an error result: the agent may have been cut off, so the task may be unfinished";
        assert!(text.contains("Accepted, but check these first:"), "{text}");
        assert!(text.contains(expected), "{text}");
        assert!(!text.contains("Accepted. Review:"), "{text}");
        let run_rec = &crate::relay_log::runs(logs2.path())[0];
        let cautions = run_rec["cautions"].as_array().unwrap();
        assert!(
            cautions.iter().any(|c| c.as_str() == Some(expected)),
            "{cautions:?}"
        );
    }

    #[test]
    fn link_skips_ignored_avoids_duplicates_and_validates_all_paths_first() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "cat deps/x > state.txt");

        // Already ignored by .gitignore: nothing added to .git/info/exclude, nothing printed.
        let r = repo();
        std::fs::write(r.path().join(".gitignore"), "deps\n").unwrap();
        git(r.path(), &["add", "-A"]);
        git(r.path(), &["commit", "-q", "-m", "ignore deps"]);
        std::fs::create_dir_all(r.path().join("deps")).unwrap();
        std::fs::write(r.path().join("deps/x"), "fixed").unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.link = vec!["deps".into()];
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains(".git/info/exclude"), "{text}");
        let exclude_path = r.path().join(".git/info/exclude");
        let exclude_text = std::fs::read_to_string(&exclude_path).unwrap_or_default();
        assert!(
            !exclude_text.lines().any(|l| l == "/deps"),
            "{exclude_text}"
        );

        // Not ignored: first run adds once and prints the note; second run does not duplicate.
        let r = repo();
        std::fs::create_dir_all(r.path().join("deps")).unwrap();
        std::fs::write(r.path().join("deps/x"), "fixed").unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.link = vec!["deps".into()];
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("note: added /deps to .git/info/exclude of the repository"),
            "{text}"
        );
        let exclude_path = r.path().join(".git/info/exclude");
        let exclude_text = std::fs::read_to_string(&exclude_path).unwrap();
        assert_eq!(
            exclude_text.lines().filter(|&l| l == "/deps").count(),
            1,
            "{exclude_text}"
        );
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains(".git/info/exclude"), "{text}");
        let exclude_text = std::fs::read_to_string(&exclude_path).unwrap();
        assert_eq!(
            exclude_text.lines().filter(|&l| l == "/deps").count(),
            1,
            "{exclude_text}"
        );

        // Existing exclude file without a trailing newline is kept intact.
        let r = repo();
        std::fs::create_dir_all(r.path().join("deps")).unwrap();
        std::fs::write(r.path().join("deps/x"), "fixed").unwrap();
        let exclude_path = r.path().join(".git/info/exclude");
        std::fs::create_dir_all(exclude_path.parent().unwrap()).unwrap();
        std::fs::write(&exclude_path, "/existing").unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.link = vec!["deps".into()];
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let lines: Vec<String> = std::fs::read_to_string(&exclude_path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(lines, vec!["/existing", "/deps"]);

        // A bad later --link leaves nothing written for earlier valid ones.
        let r = repo();
        std::fs::create_dir_all(r.path().join("deps")).unwrap();
        std::fs::write(r.path().join("deps/x"), "fixed").unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.link = vec!["deps".into(), "nope".into()];
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 2);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("--link nope"), "{text}");
        assert!(git(r.path(), &["branch", "--list", "relay/*"])
            .trim()
            .is_empty());
        let exclude_text =
            std::fs::read_to_string(r.path().join(".git/info/exclude")).unwrap_or_default();
        assert!(
            !exclude_text.lines().any(|l| l == "/deps"),
            "{exclude_text}"
        );
    }

    #[test]
    fn stopping_during_worktree_create_cleans_up_without_linking_or_logging() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        std::fs::create_dir_all(r.path().join("deps")).unwrap();
        std::fs::write(r.path().join("deps/x"), "fixed").unwrap();
        let hook_pid_file = rec.path().join("hook.pid");
        let child_pid_file = rec.path().join("child.pid");
        let hook = r.path().join(".git/hooks/post-checkout");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\nsleep 30 &\nchild=$!\necho \"$child\" > {}\necho $$ > {}\nwait \"$child\"\n",
                child_pid_file.display(),
                hook_pid_file.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let before = git(r.path(), &["worktree", "list"]).lines().count();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.link = vec!["deps".into()];
        o.log_root = Some(logs.path().to_path_buf());
        let stop = StopFlag::new();
        let mut out = Vec::new();
        let (code, hook_pid, child_pid) = std::thread::scope(|s| {
            let stopper = s.spawn(|| {
                let hook_pid = wait_pid(&hook_pid_file, Duration::from_secs(5));
                let child_pid = wait_pid(&child_pid_file, Duration::from_secs(5));
                stop.request(130);
                (hook_pid, child_pid)
            });
            let code = run_with_stop(&mut out, bin.path().as_os_str(), &o, &stop);
            let (hook_pid, child_pid) = stopper.join().unwrap();
            (code, hook_pid, child_pid)
        });
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 130, "{text}");
        assert!(wait_gone(hook_pid, Duration::from_secs(2)), "hook alive");
        assert!(wait_gone(child_pid, Duration::from_secs(2)), "child alive");
        assert_eq!(git(r.path(), &["worktree", "list"]).lines().count(), before);
        assert!(git(r.path(), &["branch", "--list", "relay/*"])
            .trim()
            .is_empty());
        let exclude_text =
            std::fs::read_to_string(r.path().join(".git/info/exclude")).unwrap_or_default();
        assert!(
            !exclude_text.lines().any(|l| l == "/deps"),
            "link_into must not run: {exclude_text}"
        );
        assert!(
            crate::relay_log::runs(logs.path()).is_empty(),
            "RunLog::create must not run"
        );
    }

    const RESULT_OK: &str = r#"{"type":"result","is_error":false,"result":"all done"}"#;

    #[test]
    fn an_agent_that_does_not_exit_after_its_result_is_finished_not_silent() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            &format!("echo fixed > state.txt\n{}\nsleep 60", echo_json(RESULT_OK)),
        );
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(40));
        o.idle_timeout = Some(Duration::from_secs(1));
        o.result_grace = Duration::from_secs(2);
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("finished"), "{text}");
        assert!(text.contains("did not exit; relay stopped it"), "{text}");
        assert!(!text.contains("no activity"), "{text}");
        assert!(!text.contains("still working"), "{text}");
    }

    #[test]
    fn a_claude_waiting_for_a_background_task_is_not_stopped_after_its_first_result() {
        let bin = tempfile::tempdir().unwrap();
        let first = [
            r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b1","description":"slow build"}]}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Started."}"#,
        ];
        let second = [
            r#"{"type":"system","subtype":"background_tasks_changed","tasks":[]}"#,
            r#"{"type":"system","subtype":"init"}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"built"}"#,
        ];
        script(
            bin.path(),
            "claude",
            &format!(
                "cat <<'EOF'\n{}\nEOF\nsleep 4\necho fixed > state.txt\ncat <<'EOF'\n{}\nEOF\nsleep 60",
                first.join("\n"),
                second.join("\n"),
            ),
        );
        let r = repo();
        let mut o = opts(r.path(), &["claude"], Duration::from_secs(40));
        o.idle_timeout = Some(Duration::from_secs(1));
        o.result_grace = Duration::from_secs(2);
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("acceptance: PASSED"), "{text}");
        assert!(text.contains("did not exit; relay stopped it"), "{text}");
        assert!(!text.contains("no activity"), "{text}");
    }

    #[test]
    fn a_time_limit_after_the_result_is_not_an_unfinished_task() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            &format!("echo fixed > state.txt\n{}\nsleep 30", echo_json(RESULT_OK)),
        );
        let r = repo();
        let o = opts(r.path(), &["agy"], Duration::from_millis(2000));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(!text.contains("time limit"), "{text}");
        assert!(!text.contains("still working"), "{text}");
    }

    #[test]
    fn files_the_acceptance_command_changes_are_called_out() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept = "echo gen > Cargo.lock; grep -q fixed state.txt".into();
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("they were restored"), "{text}");
        assert!(text.contains("1 file(s) changed"), "{text}");
        assert!(text.contains("Accepted, but check these first:"), "{text}");
        assert!(
            text.contains("changed files that are not on the relay branch: Cargo.lock"),
            "{text}"
        );
    }

    #[test]
    fn what_a_failed_acceptance_left_is_not_the_next_agents_work() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "true");
        script(bin.path(), "cursor-agent", "true");
        let r = repo();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.accept = "echo x >> generated.txt; exit 1".into();
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("stage 2"), "{text}");
        assert_eq!(text.matches("0 file(s) changed").count(), 2, "{text}");
    }

    #[test]
    fn edits_inside_a_nested_repository_do_not_fail_the_stage() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "echo fixed > state.txt\ngit init -q sub && cd sub && echo a > f && git add f && git -c user.name=a -c user.email=a@a commit -qm s && echo dirty > g",
        );
        let r = repo();
        let o = opts(r.path(), &["agy"], Duration::from_secs(20));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("acceptance: PASSED"), "{text}");
        assert!(
            text.contains("edits inside sub (a submodule or nested repository) are not on"),
            "{text}"
        );
    }

    #[test]
    fn a_later_stage_may_go_back_to_the_branch_an_earlier_one_made() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "git checkout -q -b fix/foo && echo half > state.txt && git -c user.name=a -c user.email=a@a commit -qam half",
        );
        script(
            bin.path(),
            "cursor-agent",
            "git checkout -q fix/foo && grep -q half state.txt && echo fixed > state.txt",
        );
        let r = repo();
        let o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(!text.contains("your branch"), "{text}");
    }

    #[test]
    fn a_later_stage_that_undoes_an_earlier_branch_keeps_the_undo() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "git checkout -q -b fix/foo && echo half > state.txt && git -c user.name=a -c user.email=a@a commit -qam half",
        );
        script(bin.path(), "cursor-agent", "echo broken > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.accept = format!(
            "cat state.txt >> {}/seen; grep -q fixed state.txt",
            rec.path().display()
        );
        let mut out = Vec::new();
        run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        let seen = std::fs::read_to_string(rec.path().join("seen")).unwrap();
        assert_eq!(seen.lines().last(), Some("broken"), "{seen}{text}");
    }

    #[test]
    fn a_later_stages_own_branch_is_taken_after_an_earlier_stage_changed_files() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo half > state.txt");
        script(
            bin.path(),
            "cursor-agent",
            "git checkout -q -b fix/bar && echo fixed > state.txt && git -c user.name=a -c user.email=a@a commit -qam done && git checkout -q -",
        );
        let r = repo();
        let o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("it worked on fix/bar"), "{text}");
        // the empty checkpoint is not kept as if it were work
        let kept = git(r.path(), &["for-each-ref", "refs/pipishrimp/kept/"]);
        assert!(kept.trim().is_empty(), "{kept}");
    }

    #[test]
    fn a_later_branch_without_the_earlier_work_is_named_and_not_taken() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo half > state.txt");
        script(
            bin.path(),
            "cursor-agent",
            "git checkout -q -b fix/bar HEAD~1 && echo fixed > state.txt && git -c user.name=a -c user.email=a@a commit -qam done && git checkout -q -",
        );
        let r = repo();
        let o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("committed on fix/bar"), "{text}");
        let branch = git(r.path(), &["branch", "--list", "relay/*"])
            .trim()
            .trim_start_matches(['*', '+', ' '])
            .to_string();
        assert_eq!(
            git(r.path(), &["show", &format!("{branch}:state.txt")]).trim(),
            "half"
        );
    }

    #[test]
    fn the_acceptance_command_gets_no_stdin_and_keeps_the_order_of_its_output() {
        let dir = tempfile::tempdir().unwrap();
        let command = acceptance_command(
            dir.path(),
            "[ /dev/stdin -ef /dev/null ] || exit 3\necho one >&2; echo two; echo three >&2",
        );
        let o = run_limited(command, Duration::from_secs(20), None).unwrap();
        assert_eq!(o.exit, Some(0));
        assert_eq!(o.output().trim(), "one\ntwo\nthree");
    }

    #[test]
    fn a_failure_on_stdout_is_not_pushed_out_by_noise_on_stderr() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo changed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(10));
        o.accept = "printf '%04000d\\n' 0 >&2; echo 'assertion failed: the-thing'; exit 1".into();
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("assertion failed: the-thing"), "{text}");
    }

    #[test]
    fn a_large_change_is_cut_short_in_the_hand_off() {
        let short = " a.py | 2 +-\n 1 file changed\n";
        assert_eq!(handoff_stat(short, "abc"), short.trim());
        assert_eq!(handoff_stat("", "abc"), "");

        let mut long: String = (0..3000).map(|i| format!(" f{i} | 1 +\n")).collect();
        long.push_str(" 3000 files changed\n");
        let cut = handoff_stat(&long, "abc");
        assert!(cut.len() < 1500, "{}", cut.len());
        assert!(cut.contains("3000 files changed"), "{cut}");
        assert!(cut.contains("git diff --stat abc HEAD"), "{cut}");
    }

    #[test]
    fn new_work_on_an_earlier_branch_is_taken_after_switching_back() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "git checkout -q -b fix/foo && echo half > state.txt && git -c user.name=a -c user.email=a@a commit -qam half",
        );
        script(
            bin.path(),
            "cursor-agent",
            "echo broken > state.txt && git -c user.name=a -c user.email=a@a commit -qam undo && git checkout -q fix/foo && echo fixed > state.txt && git -c user.name=a -c user.email=a@a commit -qam done && git checkout -q -",
        );
        let r = repo();
        let o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("acceptance: PASSED"), "{text}");
    }

    const CLAUDE_STREAM: &str = include_str!("../../pipishrimp-core/testdata/claude_stream.jsonl");

    #[test]
    fn claude_is_read_as_events_and_its_answer_is_handed_on() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        // Stop with `Bash` and `Write` open, keep what status reads, then finish.
        let lines: Vec<&str> = CLAUDE_STREAM.lines().collect();
        let (head, tail) = (lines[..9].join("\n"), lines[9..].join("\n"));
        script(
            bin.path(),
            "claude",
            &format!(
                "echo \"$*\" > {rec}/args.txt\ncat <<'EOF'\n{head}\nEOF\nsleep 2\ncp {logs}/*/live.json {rec}/live.json\ncat <<'EOF'\n{tail}\nEOF",
                rec = rec.path().display(),
                logs = logs.path().display(),
            ),
        );
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "echo \"$2\" > {}/prompt2.txt; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let r = repo();
        let mut o = opts(
            r.path(),
            &["claude", "cursor-agent"],
            Duration::from_secs(20),
        );
        // Shorter than the sleep: the open tools must hold the idle limit off.
        o.idle_timeout = Some(Duration::from_secs(1));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(!text.contains("no activity"), "{text}");
        assert!(!text.contains("usage limit"), "{text}");
        let args = std::fs::read_to_string(rec.path().join("args.txt")).unwrap();
        assert!(
            args.contains("--output-format stream-json --verbose"),
            "{args}"
        );
        let live = std::fs::read_to_string(rec.path().join("live.json")).unwrap();
        let live: serde_json::Value = serde_json::from_str(&live).unwrap();
        assert_eq!(live["last_action"], "Write: /work/b.txt");
        assert_eq!(live["tool_calls"], 3);
        let prompt = std::fs::read_to_string(rec.path().join("prompt2.txt")).unwrap();
        assert!(
            prompt.contains("Done.") && !prompt.contains("rate_limit"),
            "{prompt}"
        );
    }

    #[test]
    fn a_rejected_claude_rate_limit_is_named_even_after_files_changed() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "claude",
            "echo half > state.txt\ncat <<'EOF'\n{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"rejected\",\"resetsAt\":1797991200}}\n{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"result\":\"stopped\"}\nEOF\nexit 1",
        );
        let r = repo();
        let o = opts(r.path(), &["claude"], Duration::from_secs(20));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(
            text.contains("out of usage: \"usage limit reached, resets at 20"),
            "{text}"
        );
    }

    #[test]
    fn an_older_claude_that_prints_plain_text_is_still_handed_on() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(bin.path(), "claude", "echo plain-answer-7c1");
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "echo \"$2\" > {}/prompt2.txt; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let r = repo();
        let o = opts(
            r.path(),
            &["claude", "cursor-agent"],
            Duration::from_secs(20),
        );
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(!text.contains("without a final answer"), "{text}");
        let prompt = std::fs::read_to_string(rec.path().join("prompt2.txt")).unwrap();
        assert!(prompt.contains("plain-answer-7c1"), "{prompt}");
    }

    #[test]
    fn parse_duration_arg_and_reset_times() {
        assert_eq!(parse_duration_arg("90m"), Ok(Duration::from_secs(90 * 60)));
        assert_eq!(parse_duration_arg("6h"), Ok(Duration::from_secs(6 * 3600)));
        assert_eq!(
            parse_duration_arg("1h30m"),
            Ok(Duration::from_secs(90 * 60))
        );
        assert_eq!(parse_duration_arg("45s"), Ok(Duration::from_secs(45)));
        assert_eq!(parse_duration_arg("3600"), Ok(Duration::from_secs(3600)));
        assert_eq!(parse_duration_arg("0"), Ok(Duration::ZERO));
        assert!(parse_duration_arg("").is_err());
        assert!(parse_duration_arg("bad").is_err());
        assert!(parse_duration_arg("-5m").is_err());
        assert!(parse_duration_arg("10x").is_err());

        let resolve = |_now: i64, h: u32, m: u32| Some(i64::from(h * 3600 + m * 60));
        assert_eq!(
            parse_reset_time_with(
                "You've hit your 5-hour limit · resets 9pm (America/Toronto)",
                1000,
                resolve
            ),
            Some(21 * 3600)
        );
        assert_eq!(
            parse_reset_time_with("Limit reached; resets at 5:30pm.", 1000, resolve),
            Some(17 * 3600 + 30 * 60)
        );
        assert_eq!(
            parse_reset_time_with("resets at 5:30 pm", 1000, resolve),
            Some(17 * 3600 + 30 * 60)
        );
        assert_eq!(
            parse_reset_time_with("resets in 2h 10m", 1000, resolve),
            Some(1000 + 2 * 3600 + 10 * 60)
        );
        assert_eq!(
            parse_reset_time_with("Individual quota reached. Resets in 2h10m", 1000, resolve),
            Some(1000 + 2 * 3600 + 10 * 60)
        );
        assert_eq!(
            parse_reset_time_with("resets in 45 minutes", 1000, resolve),
            Some(1000 + 45 * 60)
        );
        assert_eq!(
            parse_reset_time_with("Your quota will reset after 2h10m5s", 1000, resolve),
            Some(1000 + 2 * 3600 + 10 * 60 + 5)
        );
        assert_eq!(parse_reset_time_with("resets 12am", 1000, resolve), Some(0));
        assert_eq!(
            parse_reset_time_with("resets 12pm", 1000, resolve),
            Some(12 * 3600)
        );
        assert_eq!(
            parse_reset_time_with("resets at 17:30", 1000, resolve),
            Some(17 * 3600 + 30 * 60)
        );
        assert_eq!(
            parse_reset_time_with("reset required; resets at 9:15am", 1000, resolve),
            Some(9 * 3600 + 15 * 60)
        );
        for none_case in [
            "resets 5",
            "resets 2026-12-23",
            "presets 9pm",
            "resets 13pm",
            "resets 9:60",
            "resets 9:5",
            "no reset here",
        ] {
            assert_eq!(
                parse_reset_time_with(none_case, 1000, resolve),
                None,
                "{none_case}"
            );
        }
    }

    #[test]
    fn exact_claude_limit_message_with_passing_check_hands_over_and_second_can_do_nothing() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let msg = "You've hit your 5-hour limit · resets 9pm (America/Toronto)";
        script(
            bin.path(),
            "claude",
            &format!("echo fixed > state.txt\ncat <<'EOF'\n{msg}\nEOF\nexit 1"),
        );
        // Second agent makes no changes itself and finishes cleanly.
        script(
            bin.path(),
            "cursor-agent",
            &format!("echo \"$2\" > {}/prompt2.txt\nexit 0", rec.path().display()),
        );
        let r = repo();
        let mut o = opts(
            r.path(),
            &["claude", "cursor-agent"],
            Duration::from_secs(20),
        );
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        let stage1 = text.lines().find(|l| l.starts_with("stage 1")).unwrap();
        assert!(
            stage1.contains("out of usage")
                && stage1.contains(msg)
                && stage1.contains("acceptance: PASSED"),
            "{stage1}"
        );
        assert!(
            text.contains("stage 2") && text.contains("Accepted. Review:"),
            "{text}"
        );
        assert!(!text.contains("check these first"), "{text}");

        let prompt = std::fs::read_to_string(rec.path().join("prompt2.txt")).unwrap();
        assert!(
            prompt.contains("ran out of its plan's usage part way"),
            "{prompt}"
        );
        assert!(prompt.contains("already passes"), "{prompt}");
        assert!(prompt.contains("state.txt"), "{prompt}");
        assert!(
            prompt.contains("without making changes if nothing is missing"),
            "{prompt}"
        );
        assert!(!prompt.contains("still failing"), "{prompt}");

        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run_rec["accepted"], true);
        assert!(run_rec["out_of_usage"].is_null());
        assert_eq!(run_rec["stages"][0]["out_of_usage"], true);
        assert_eq!(run_rec["stages"][0]["accepted"], true);
        assert_eq!(run_rec["stages"][1]["accepted"], true);
    }

    #[test]
    fn same_binary_later_in_chain_is_skipped_when_out_of_usage() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let msg = "You've hit your 5-hour limit · resets 9pm (America/Toronto)";
        script(
            bin.path(),
            "claude",
            &format!(
                "echo go >> {}/starts.txt\necho fixed > state.txt\ncat <<'EOF'\n{msg}\nEOF\nexit 1",
                rec.path().display()
            ),
        );
        script(
            bin.path(),
            "cursor-agent",
            "echo verified > check.txt; exit 0",
        );
        let r = repo();
        let o = opts(
            r.path(),
            &["claude", "claude:opus", "cursor-agent"],
            Duration::from_secs(20),
        );
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("note: skipping claude:opus (claude already ran out of usage)"),
            "{text}"
        );
        let starts = std::fs::read_to_string(rec.path().join("starts.txt")).unwrap();
        assert_eq!(starts.lines().count(), 1, "{starts}");
        assert!(text.contains("cursor-agent"), "{text}");
    }

    #[test]
    fn only_agent_out_of_usage_with_passing_check_ends_not_finished_exit_one() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let msg = "You've hit your 5-hour limit · resets 9pm (America/Toronto)";
        script(
            bin.path(),
            "claude",
            &format!("echo fixed > state.txt\ncat <<'EOF'\n{msg}\nEOF\nexit 1"),
        );
        let r = repo();
        let mut o = opts(
            r.path(),
            &["claude", "claude:sonnet"],
            Duration::from_secs(20),
        );
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        let expected = format!(
            "Not finished: claude ran out of usage ({msg}). The acceptance command passes, but the task may be incomplete."
        );
        assert!(text.contains(&expected), "{text}");
        assert!(text.contains("Review:  git diff"), "{text}");
        assert!(text.contains("Keep it:  git merge"), "{text}");
        assert!(!text.contains("Accepted"), "{text}");
        assert!(
            text.contains("note: skipping claude:sonnet (claude already ran out of usage)"),
            "{text}"
        );
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run_rec["finished"], true);
        assert_eq!(run_rec["accepted"], false);
        assert_eq!(run_rec["out_of_usage"]["agent"], "claude");
        assert_eq!(run_rec["out_of_usage"]["message"], msg);
        assert!(run_rec["out_of_usage"]["resets_at"].is_i64());
    }

    #[test]
    fn assistant_text_mentioning_usage_limit_with_exit_zero_is_accepted() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let assistant = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"You've hit your usage limit in the fixture file"}]}}"#;
        let result = r#"{"type":"result","subtype":"success","is_error":false,"result":"Fixed the usage limit parser."}"#;
        script(
            bin.path(),
            "claude",
            &format!("echo fixed > state.txt\ncat <<'EOF'\n{assistant}\n{result}\nEOF\nexit 0"),
        );
        let r = repo();
        let mut o = opts(r.path(), &["claude"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("Accepted. Review:"), "{text}");
        assert!(!text.contains("out of usage"), "{text}");
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run_rec["accepted"], true);
        assert!(run_rec["out_of_usage"].is_null());

        // Plain stdout mentioning "usage limit" with exit 0 is also accepted.
        script(
            bin.path(),
            "claude",
            "echo fixed > state.txt\necho 'fixed the usage limit check'\nexit 0",
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["claude"], Duration::from_secs(20)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("Accepted. Review:"), "{text}");
        assert!(!text.contains("out of usage"), "{text}");
    }

    #[test]
    fn wait_for_limit_resumes_after_short_reset() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let saw = rec.path().join("saw");
        let reset_at = default_now_secs() + 1;
        let rl = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{reset_at},"rateLimitType":"five_hour"}}}}"#
        );
        let ok = r#"{"type":"result","subtype":"success","is_error":false,"result":"verified"}"#;
        script(
            bin.path(),
            "claude",
            &format!(
                "if [ -f {saw} ]; then\n\
echo \"$2\" > {rec}/prompt2.txt\n\
{ok}\n\
exit 0\n\
fi\n\
touch {saw}\n\
echo fixed > state.txt\n\
{rl}\n\
exit 1\n",
                saw = saw.display(),
                rec = rec.path().display(),
                ok = echo_json(ok),
                rl = echo_json(&rl),
            ),
        );
        let r = repo();
        let mut o = opts(r.path(), &["claude"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        o.wait_for_limit = Some(Duration::from_secs(60));
        let stop = StopFlag::new();
        let clock = WaitClock {
            now_secs: &default_now_secs,
            margin: Duration::ZERO,
            poll_step: Duration::from_millis(50),
            remote_retry_pause: Duration::from_millis(50),
        };
        let mut out = Vec::new();
        let code = run_inner(&mut out, bin.path().as_os_str(), &o, &stop, &clock);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("waiting for claude usage limit to reset until "),
            "{text}"
        );
        assert!(text.contains("Accepted. Review:"), "{text}");
        let prompt = std::fs::read_to_string(rec.path().join("prompt2.txt")).unwrap();
        assert!(
            prompt.contains("ran out of its plan's usage part way")
                && prompt.contains("already passes")
                && !prompt.contains("still failing"),
            "{prompt}"
        );
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run_rec["accepted"], true);
        assert!(!logs
            .path()
            .join(run_rec["id"].as_str().unwrap())
            .join("waiting.json")
            .exists());
    }

    #[test]
    fn wait_for_limit_does_not_wait_when_reset_is_beyond_budget_or_unknown() {
        let bin = tempfile::tempdir().unwrap();
        let far_reset = default_now_secs() + 7200;
        let rl = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{far_reset}}}}}"#
        );
        script(
            bin.path(),
            "claude",
            &format!("echo fixed > state.txt\n{}\nexit 1", echo_json(&rl)),
        );
        let r = repo();
        let mut o = opts(r.path(), &["claude"], Duration::from_secs(20));
        o.wait_for_limit = Some(Duration::from_secs(1800));
        let mut out = Vec::new();
        let started = Instant::now();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(started.elapsed() < Duration::from_secs(10), "{text}");
        assert!(
            text.contains("past the remaining --wait-for-limit budget")
                && text.contains("not waiting"),
            "{text}"
        );
        assert!(
            text.contains("Not finished: claude ran out of usage"),
            "{text}"
        );

        // Unknown reset time also refuses to wait and says so.
        script(
            bin.path(),
            "claude",
            "echo fixed > state.txt\necho \"You've hit your weekly limit\"\nexit 1",
        );
        let r = repo();
        let mut o = opts(r.path(), &["claude"], Duration::from_secs(20));
        o.wait_for_limit = Some(Duration::from_secs(1800));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(
            text.contains("no reset time is known for the usage limit; not waiting"),
            "{text}"
        );
    }

    #[test]
    fn cancel_during_wait_for_limit_stops_promptly_and_marks_interrupted() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let reset_at = default_now_secs() + 300;
        let rl = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{reset_at}}}}}"#
        );
        script(
            bin.path(),
            "claude",
            &format!("echo fixed > state.txt\n{}\nexit 1", echo_json(&rl)),
        );
        let r = repo();
        let mut o = opts(r.path(), &["claude"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        o.wait_for_limit = Some(Duration::from_secs(600));
        let stop = StopFlag::new();
        let clock = WaitClock {
            now_secs: &default_now_secs,
            margin: Duration::ZERO,
            poll_step: Duration::from_millis(50),
            remote_retry_pause: Duration::from_millis(50),
        };
        let mut out = Vec::new();
        let started = Instant::now();
        let code = std::thread::scope(|s| {
            let stopper = s.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let found = crate::relay_log::runs(logs.path()).into_iter().any(|r| {
                        r["id"]
                            .as_str()
                            .is_some_and(|id| logs.path().join(id).join("waiting.json").is_file())
                    });
                    if found || Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                stop.request(130);
            });
            let code = run_inner(&mut out, bin.path().as_os_str(), &o, &stop, &clock);
            stopper.join().unwrap();
            code
        });
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 130, "{text}");
        assert!(started.elapsed() < Duration::from_secs(10), "{text}");
        assert!(text.contains("Interrupted."), "{text}");
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run_rec["interrupted"], true);
        assert_eq!(run_rec["exit_code"], 130);
        assert_eq!(run_rec["finished"], false);
        assert_eq!(run_rec["interrupted_waiting"]["agent"], "claude");
        assert_eq!(run_rec["interrupted_waiting"]["until"], reset_at);
        assert!(!logs
            .path()
            .join(run_rec["id"].as_str().unwrap())
            .join("waiting.json")
            .exists());
    }

    #[test]
    fn wait_for_limit_caps_at_two_waits_per_run() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let now = default_now_secs();
        let rl = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{now}}}}}"#
        );
        script(
            bin.path(),
            "claude",
            &format!(
                "echo go >> {}/starts.txt\necho fixed > state.txt\n{}\nexit 1",
                rec.path().display(),
                echo_json(&rl)
            ),
        );
        let r = repo();
        let mut o = opts(r.path(), &["claude"], Duration::from_secs(20));
        o.wait_for_limit = Some(Duration::from_secs(60));
        let stop = StopFlag::new();
        let clock = WaitClock {
            now_secs: &default_now_secs,
            margin: Duration::ZERO,
            poll_step: Duration::from_millis(50),
            remote_retry_pause: Duration::from_millis(50),
        };
        let mut out = Vec::new();
        let code = run_inner(&mut out, bin.path().as_os_str(), &o, &stop, &clock);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        let starts = std::fs::read_to_string(rec.path().join("starts.txt")).unwrap();
        assert_eq!(starts.lines().count(), 3, "{text}\n{starts}");
        assert!(
            text.contains("already waited 2 times for usage limits; not waiting again"),
            "{text}"
        );
    }

    #[test]
    fn same_binary_runs_again_when_limit_has_already_reset() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let saw = rec.path().join("saw");
        let past_reset = default_now_secs() - 10;
        let rl = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{past_reset}}}}}"#
        );
        script(
            bin.path(),
            "claude",
            &format!(
                "echo go >> {rec}/starts.txt\nif [ -f {saw} ]; then echo fixed > state.txt; exit 0; fi\ntouch {saw}\n{rl}\nexit 1",
                rec = rec.path().display(),
                saw = saw.display(),
                rl = echo_json(&rl),
            ),
        );
        script(bin.path(), "cursor-agent", "exit 0");
        let r = repo();
        let o = opts(
            r.path(),
            &["claude", "cursor-agent", "claude"],
            Duration::from_secs(20),
        );
        let stop = StopFlag::new();
        let clock = WaitClock {
            now_secs: &default_now_secs,
            margin: Duration::ZERO,
            poll_step: Duration::from_millis(50),
            remote_retry_pause: Duration::from_millis(50),
        };
        let mut out = Vec::new();
        let code = run_inner(&mut out, bin.path().as_os_str(), &o, &stop, &clock);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("claude usage limit has reset; trying it again"),
            "{text}"
        );
        let starts = std::fs::read_to_string(rec.path().join("starts.txt")).unwrap();
        assert_eq!(starts.lines().count(), 2, "{starts}");
    }

    #[test]
    fn a_next_agent_that_crashes_does_not_settle_work_cut_off_by_a_usage_limit() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "claude",
            "echo fixed > state.txt\necho \"You've hit your weekly limit\"\nexit 1",
        );
        script(
            bin.path(),
            "cursor-agent",
            "echo 'not signed in' >&2; exit 1",
        );
        let r = repo();
        let o = opts(
            r.path(),
            &["claude", "cursor-agent"],
            Duration::from_secs(20),
        );
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(
            text.contains("Not finished: claude ran out of usage"),
            "{text}"
        );
        assert!(!text.contains("Accepted"), "{text}");
    }

    #[test]
    fn an_agent_refused_once_that_still_finished_is_accepted() {
        let bin = tempfile::tempdir().unwrap();
        let rl = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}"#;
        let ok = r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#;
        script(
            bin.path(),
            "claude",
            &format!(
                "echo fixed > state.txt\n{}\n{}\nexit 0",
                echo_json(rl),
                echo_json(ok)
            ),
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["claude"], Duration::from_secs(20)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(!text.contains("out of usage"), "{text}");
    }

    #[test]
    fn a_limit_phrase_far_above_the_end_of_the_output_is_not_a_usage_limit() {
        let far = format!("you have reached your usage limit\n{}", "work\n".repeat(9));
        assert_eq!(relay_log::usage_limit_line(&last_lines(&far)), None);
        let near = format!(
            "{}you have reached your usage limit\n\n",
            "work\n".repeat(9)
        );
        assert!(relay_log::usage_limit_line(&last_lines(&near)).is_some());
    }

    #[test]
    fn waits_for_the_first_agent_when_the_next_one_failed_the_check() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let reset = default_now_secs();
        let rl = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{reset}}}}}"#
        );
        script(
            bin.path(),
            "claude",
            &format!(
                "if [ -f {saw} ]; then echo fixed > state.txt; exit 0; fi\ntouch {saw}\n{rl}\nexit 1",
                saw = rec.path().join("saw").display(),
                rl = echo_json(&rl),
            ),
        );
        script(bin.path(), "cursor-agent", "exit 0");
        let r = repo();
        let mut o = opts(
            r.path(),
            &["claude", "cursor-agent"],
            Duration::from_secs(20),
        );
        o.wait_for_limit = Some(Duration::from_secs(60));
        let clock = WaitClock {
            now_secs: &default_now_secs,
            margin: Duration::ZERO,
            poll_step: Duration::from_millis(50),
            remote_retry_pause: Duration::from_millis(50),
        };
        let mut out = Vec::new();
        let code = run_inner(
            &mut out,
            bin.path().as_os_str(),
            &o,
            &StopFlag::new(),
            &clock,
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("waiting for claude"), "{text}");
    }

    fn fast_clock() -> WaitClock<'static> {
        WaitClock {
            now_secs: &default_now_secs,
            margin: Duration::ZERO,
            poll_step: Duration::from_millis(20),
            remote_retry_pause: Duration::from_millis(50),
        }
    }

    fn fake_ssh(bin: &Path) {
        script(
            bin,
            "ssh",
            r#"while [ $# -gt 0 ]; do
  case "$1" in
    -o) shift 2 ;;
    --) shift; break ;;
    *) break ;;
  esac
done
host="$1"
shift
exec sh -c "$*""#,
        );
    }

    fn init_remote_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(".gitignore"), "ignored.cache\n").unwrap();
        std::fs::write(dir.join("state.txt"), "remote-base\n").unwrap();
        git(dir, &["init", "-q"]);
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", "remote base"]);
    }

    fn check_refs(remote: &Path) -> String {
        git(remote, &["for-each-ref", "refs/heads/relay-check/"])
            .trim()
            .to_string()
    }

    #[test]
    fn remote_pass_and_fail_hand_output_over_and_delete_ref() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root.path().join("repo");
        init_remote_repo(&remote);
        fake_ssh(bin.path());
        script(bin.path(), "agy", "echo wrong > state.txt");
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
        o.accept =
            "if grep -q fixed state.txt; then exit 0; fi; echo 'remote-missing-fixed'; exit 1"
                .into();
        o.accept_host = Some(format!("fakehost:{}", remote.display()));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run_inner(
            &mut out,
            bin.path().as_os_str(),
            &o,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("checking on fakehost:"), "{text}");
        let prompt2 = std::fs::read_to_string(rec.path().join("prompt2.txt")).unwrap();
        assert!(prompt2.contains("remote-missing-fixed"), "{prompt2}");
        assert_eq!(check_refs(&remote), "", "relay-check ref should be deleted");
        let run = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run["accept_host"], format!("fakehost:{}", remote.display()));
        let mut log_out = Vec::new();
        assert_eq!(
            crate::relay_log::show(
                &mut log_out,
                logs.path(),
                Path::new(""),
                Some("last"),
                false,
                false
            ),
            0
        );
        let log_text = String::from_utf8(log_out).unwrap();
        assert!(log_text.contains("check on fakehost:"), "{log_text}");
    }

    #[test]
    fn remote_command_exiting_255_is_a_check_failure_not_ssh_failure() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root.path().join("repo");
        init_remote_repo(&remote);
        fake_ssh(bin.path());
        script(bin.path(), "agy", "echo almost > state.txt");
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "echo \"$2\" > {}/p2.txt; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let r = repo();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.accept =
            "if grep -q fixed state.txt; then exit 0; fi; echo 'cmd-exit-255'; exit 255".into();
        o.accept_host = Some(format!("fakehost:{}", remote.display()));
        let mut out = Vec::new();
        let code = run_inner(
            &mut out,
            bin.path().as_os_str(),
            &o,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("acceptance: FAILED"), "{text}");
        assert!(!text.contains("UNAVAILABLE"), "{text}");
        let p2 = std::fs::read_to_string(rec.path().join("p2.txt")).unwrap();
        assert!(p2.contains("cmd-exit-255"), "{p2}");
        assert_eq!(check_refs(&remote), "");
    }

    #[test]
    fn remote_ssh_always_failing_stops_without_using_up_chain() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "ssh",
            "echo 'ssh connect refused' >&2; exit 255",
        );
        script(
            bin.path(),
            "agy",
            &format!("touch {}/agy-ran", rec.path().display()),
        );
        script(
            bin.path(),
            "cursor-agent",
            &format!("touch {}/cursor-ran", rec.path().display()),
        );
        let r = repo();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.accept_host = Some("fakehost:/tmp/does-not-matter".into());
        let mut out = Vec::new();
        let code = run_inner(
            &mut out,
            bin.path().as_os_str(),
            &o,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("ssh exited 255"), "{text}");
        assert!(text.contains("ssh connect refused"), "{text}");
        assert!(!rec.path().join("agy-ran").exists());
        assert!(!rec.path().join("cursor-ran").exists());
    }

    #[test]
    fn remote_ssh_failure_after_stage_keeps_branch_and_does_not_advance_chain() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root.path().join("repo");
        init_remote_repo(&remote);
        let fail_flag = rec.path().join("fail-ssh");
        script(
            bin.path(),
            "ssh",
            &format!(
                "if [ -f {} ]; then echo 'lost connection' >&2; exit 255; fi\n\
while [ $# -gt 0 ]; do\n  case \"$1\" in\n    -o) shift 2 ;;\n    --) shift; break ;;\n    *) break ;;\n  esac\ndone\nhost=\"$1\"\nshift\nexec sh -c \"$*\"",
                fail_flag.display()
            ),
        );
        script(
            bin.path(),
            "agy",
            &format!("echo fixed > state.txt; touch {}", fail_flag.display()),
        );
        script(
            bin.path(),
            "cursor-agent",
            &format!("touch {}/cursor-ran", rec.path().display()),
        );
        let r = repo();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.accept_host = Some(format!("fakehost:{}", remote.display()));
        let mut out = Vec::new();
        let code = run_inner(
            &mut out,
            bin.path().as_os_str(),
            &o,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("lost connection"), "{text}");
        assert!(text.contains("chain was not used up"), "{text}");
        assert!(text.contains("Branch and worktree were kept"), "{text}");
        assert!(!rec.path().join("cursor-ran").exists());
    }

    #[test]
    fn remote_push_refused_stops_without_using_chain() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root.path().join("repo");
        init_remote_repo(&remote);
        let hook = remote.join(".git/hooks/pre-receive");
        std::fs::write(&hook, "#!/bin/sh\necho 'hook refused push' >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake_ssh(bin.path());
        script(
            bin.path(),
            "agy",
            &format!("touch {}/agy-ran", rec.path().display()),
        );
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept_host = Some(format!("fakehost:{}", remote.display()));
        let mut out = Vec::new();
        let code = run_inner(
            &mut out,
            bin.path().as_os_str(),
            &o,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("git push"), "{text}");
        assert!(text.contains("hook refused push"), "{text}");
        assert!(!rec.path().join("agy-ran").exists());
    }

    #[test]
    fn remote_ignored_files_survive_and_untracked_leftovers_do_not() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root.path().join("repo");
        init_remote_repo(&remote);
        fake_ssh(bin.path());
        script(bin.path(), "agy", "echo attempt1 > state.txt");
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        std::fs::write(r.path().join(".gitignore"), "ignored.cache\n").unwrap();
        git(r.path(), &["add", ".gitignore"]);
        git(r.path(), &["commit", "-q", "-m", "add gitignore"]);
        let check_log = rec.path().join("checks.log");
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.accept = format!(
            "if [ -f ignored.cache ]; then echo cache=yes >> '{log}'; else echo cache=no >> '{log}'; echo kept > ignored.cache; fi\n\
             if [ -f leftover.tmp ]; then echo leftover=yes >> '{log}'; else echo leftover=no >> '{log}'; fi\n\
             echo dirty > leftover.tmp\n\
             grep -q fixed state.txt",
            log = check_log.display()
        );
        o.accept_host = Some(format!("fakehost:{}", remote.display()));
        let mut out = Vec::new();
        let code = run_inner(
            &mut out,
            bin.path().as_os_str(),
            &o,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        let log = std::fs::read_to_string(&check_log).unwrap();
        assert_eq!(
            log,
            "cache=no\nleftover=no\ncache=yes\nleftover=no\ncache=yes\nleftover=no\n"
        );
        assert_eq!(check_refs(&remote), "");
    }

    #[test]
    fn remote_checkout_branch_and_dirty_files_are_untouched() {
        let bin = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root.path().join("repo");
        init_remote_repo(&remote);
        git(&remote, &["checkout", "-q", "-b", "custom-branch"]);
        std::fs::write(remote.join("state.txt"), "user-dirty\n").unwrap();
        std::fs::write(remote.join("user-untracked.txt"), "keep-me\n").unwrap();
        fake_ssh(bin.path());
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept_host = Some(format!("fakehost:{}", remote.display()));
        let mut out = Vec::new();
        let code = run_inner(
            &mut out,
            bin.path().as_os_str(),
            &o,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert_eq!(
            git(&remote, &["branch", "--show-current"]).trim(),
            "custom-branch"
        );
        assert_eq!(
            std::fs::read_to_string(remote.join("state.txt")).unwrap(),
            "user-dirty\n"
        );
        assert_eq!(
            std::fs::read_to_string(remote.join("user-untracked.txt")).unwrap(),
            "keep-me\n"
        );
        assert_eq!(check_refs(&remote), "");
    }

    #[test]
    fn remote_path_and_script_with_spaces_quotes_and_dollar() {
        let bin = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root
            .path()
            .join("dir with spaces")
            .join("it's $HOME repo");
        init_remote_repo(&remote);
        fake_ssh(bin.path());
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept =
            r#"test "$((2 + 2))" = "4" && printf "it's \"ok\" \$HOME\n" | grep -q 'ok' && grep -q fixed state.txt"#
                .into();
        o.accept_host = Some(format!("fakehost:{}", remote.display()));
        let mut out = Vec::new();
        let code = run_inner(
            &mut out,
            bin.path().as_os_str(),
            &o,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert_eq!(check_refs(&remote), "");
    }

    #[test]
    fn remote_refused_host_exits_2() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        for bad in ["-evil:/srv/repo", "bad host:/srv/repo", "no-colon", "host:"] {
            let mut o = opts(r.path(), &["agy"], Duration::from_secs(10));
            o.accept_host = Some(bad.into());
            let mut out = Vec::new();
            let code = run_inner(
                &mut out,
                bin.path().as_os_str(),
                &o,
                &StopFlag::new(),
                &fast_clock(),
            );
            assert_eq!(
                code,
                2,
                "bad host `{bad}`: {}",
                String::from_utf8(out).unwrap()
            );
        }
    }

    #[test]
    fn remote_ordinary_directory_at_worktree_path_is_refused_and_left_alone() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root.path().join("repo");
        init_remote_repo(&remote);
        let imposter = rem_root.path().join("repo-relay-check");
        std::fs::create_dir_all(&imposter).unwrap();
        std::fs::write(imposter.join("keep.txt"), "precious\n").unwrap();
        fake_ssh(bin.path());
        script(
            bin.path(),
            "agy",
            &format!("touch {}/agy-ran", rec.path().display()),
        );
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept_host = Some(format!("fakehost:{}", remote.display()));
        let mut out = Vec::new();
        let code = run_inner(
            &mut out,
            bin.path().as_os_str(),
            &o,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("repo-relay-check"), "{text}");
        assert!(text.contains("not a"), "{text}");
        assert_eq!(
            std::fs::read_to_string(imposter.join("keep.txt")).unwrap(),
            "precious\n"
        );
        assert!(!rec.path().join("agy-ran").exists());
    }

    #[test]
    fn remote_timeout_stops_the_remote_process() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root.path().join("repo");
        init_remote_repo(&remote);
        fake_ssh(bin.path());
        let pidfile = rec.path().join("remote.pid");
        script(bin.path(), "agy", "echo slow > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept = format!(
            "if grep -q slow state.txt; then echo $$ > '{}'; sleep 30; fi; grep -q fixed state.txt",
            pidfile.display()
        );
        o.accept_timeout = Duration::from_secs(3);
        o.accept_host = Some(format!("fakehost:{}", remote.display()));
        let mut out = Vec::new();
        let code = run_inner(
            &mut out,
            bin.path().as_os_str(),
            &o,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: signal 0 only checks whether the process still exists.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(
            !alive,
            "remote process {pid} should have been stopped on timeout"
        );
        assert_eq!(check_refs(&remote), "");
    }

    #[test]
    fn repair_succeeds_in_round_1_and_skips_next_agent() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let saw = rec.path().join("saw");
        script(
            bin.path(),
            "agy",
            &format!(
                "if [ ! -f '{saw}' ]; then touch '{saw}'; echo attempt1 > state.txt; exit 0; fi\n\
                 echo \"$2\" > '{prompt}'\n\
                 echo fixed > state.txt",
                saw = saw.display(),
                prompt = rec.path().join("repair.txt").display(),
            ),
        );
        script(
            bin.path(),
            "cursor-agent",
            &format!("touch {}/cursor-ran", rec.path().display()),
        );
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.accept =
            "if grep -q fixed state.txt; then exit 0; fi; echo 'missing-fixed'; exit 1".into();
        o.repair = 2;
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("repair 1/2"), "{text}");
        assert!(!rec.path().join("cursor-ran").exists());
        let prompt = std::fs::read_to_string(rec.path().join("repair.txt")).unwrap();
        assert!(prompt.contains("repair 1/2"), "{prompt}");
        assert!(prompt.contains("missing-fixed"), "{prompt}");
        let run = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run["stages"][1]["repair"], 1);
        assert_eq!(run["stages"][1]["repair_max"], 2);
        let mut log_out = Vec::new();
        assert_eq!(
            crate::relay_log::show(
                &mut log_out,
                logs.path(),
                Path::new(""),
                Some("last"),
                false,
                false
            ),
            0
        );
        assert!(String::from_utf8(log_out).unwrap().contains("repair 1/2"));
    }

    #[test]
    fn repair_exhausted_hands_over_to_next_agent() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let count = rec.path().join("agy.count");
        script(
            bin.path(),
            "agy",
            &format!(
                "n=$(cat '{count}' 2>/dev/null || echo 0)\n\
                 n=$((n + 1))\n\
                 echo \"$n\" > '{count}'\n\
                 echo \"attempt-$n\" > state.txt",
                count = count.display()
            ),
        );
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.repair = 2;
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert_eq!(std::fs::read_to_string(&count).unwrap().trim(), "3");
        assert!(text.contains("repair 1/2"), "{text}");
        assert!(text.contains("repair 2/2"), "{text}");
        assert!(
            text.contains("stage 4") && text.contains("cursor-agent"),
            "{text}"
        );
    }

    #[test]
    fn no_repair_after_no_change_round_or_usage_limit() {
        // No-change round goes straight to the next agent.
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let count = rec.path().join("agy.count");
        script(
            bin.path(),
            "agy",
            &format!(
                "n=$(cat '{count}' 2>/dev/null || echo 0); echo $((n + 1)) > '{count}'",
                count = count.display()
            ),
        );
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.repair = 2;
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert_eq!(std::fs::read_to_string(&count).unwrap().trim(), "1");
        assert!(!text.contains("repair 1/2"), "{text}");

        // Usage limit after changing files also goes straight to the next agent.
        let bin2 = tempfile::tempdir().unwrap();
        let rec2 = tempfile::tempdir().unwrap();
        let count2 = rec2.path().join("agy.count");
        script(
            bin2.path(),
            "agy",
            &format!(
                "n=$(cat '{count}' 2>/dev/null || echo 0); echo $((n + 1)) > '{count}'; echo partial > state.txt; echo 'Error: you have reached your usage limit' >&2; exit 1",
                count = count2.display()
            ),
        );
        script(bin2.path(), "cursor-agent", "echo fixed > state.txt");
        let r2 = repo();
        let mut o2 = opts(r2.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o2.repair = 2;
        let mut out2 = Vec::new();
        let code2 = run(&mut out2, bin2.path().as_os_str(), &o2);
        let text2 = String::from_utf8(out2).unwrap();
        assert_eq!(code2, 0, "{text2}");
        assert_eq!(std::fs::read_to_string(&count2).unwrap().trim(), "1");
        assert!(!text2.contains("repair 1/2"), "{text2}");
    }

    #[test]
    fn agy_error_step_limit_counts_when_unclean_and_not_when_clean() {
        let err_step = r#"{"event":"step_update","step_update":{"step_index":1,"state":"ERROR","step_type":"error","message":"Individual quota reached. Resets in 2h10m"}}"#;
        let ok_res = r#"{"event":"result","result":{"status":"SUCCESS","response":"done"}}"#;

        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            &format!("echo fixed > state.txt\n{}\nexit 1", echo_json(err_step)),
        );
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(
            text.contains("Not finished: agy ran out of usage"),
            "{text}"
        );
        let rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(rec["stages"][0]["out_of_usage"], true);
        assert!(rec["stages"][0]["resets_at"].as_i64().is_some(), "{rec}");

        let bin2 = tempfile::tempdir().unwrap();
        script(
            bin2.path(),
            "agy",
            &format!(
                "echo fixed > state.txt\n{}\n{}\nexit 0",
                echo_json(err_step),
                echo_json(ok_res)
            ),
        );
        let r2 = repo();
        let mut out2 = Vec::new();
        let code2 = run(
            &mut out2,
            bin2.path().as_os_str(),
            &opts(r2.path(), &["agy"], Duration::from_secs(20)),
        );
        let text2 = String::from_utf8(out2).unwrap();
        assert_eq!(code2, 0, "{text2}");
        assert!(!text2.contains("out of usage"), "{text2}");
    }

    #[test]
    fn plain_limit_on_early_exit_zero_is_out_of_usage() {
        let bin = tempfile::tempdir().unwrap();
        let init = r#"{"type":"system","subtype":"init"}"#;
        script(
            bin.path(),
            "claude",
            &format!(
                "echo fixed > state.txt\n{}\nprintf '%s\\n' \"You're out of extra usage\"\nexit 0",
                echo_json(init)
            ),
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["claude"], Duration::from_secs(20)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(
            text.contains("Not finished: claude ran out of usage"),
            "{text}"
        );
        assert!(!text.contains("Accepted"), "{text}");
    }

    #[test]
    fn failed_agy_result_uses_error_field_tail_and_ignores_prose() {
        let prose_only = r#"{"event":"result","result":{"status":"ERROR","response":"I documented the rate limit logic"}}"#;
        let with_error = r#"{"event":"result","result":{"status":"ERROR","response":"ordinary prose","error":{"message":"Individual quota reached"}}}"#;
        let far_error = serde_json::json!({
            "event": "result",
            "result": {
                "status": "ERROR",
                "error": {
                    "message": format!("you have reached your usage limit\n{}", "detail\n".repeat(9))
                }
            }
        })
        .to_string();

        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            &format!("echo fixed > state.txt\n{}\nexit 0", echo_json(prose_only)),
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
        assert!(!text.contains("out of usage"), "{text}");

        let bin2 = tempfile::tempdir().unwrap();
        script(
            bin2.path(),
            "agy",
            &format!("echo fixed > state.txt\n{}\nexit 0", echo_json(with_error)),
        );
        let r2 = repo();
        let mut out2 = Vec::new();
        let code2 = run(
            &mut out2,
            bin2.path().as_os_str(),
            &opts(r2.path(), &["agy"], Duration::from_secs(20)),
        );
        let text2 = String::from_utf8(out2).unwrap();
        assert_eq!(code2, 1, "{text2}");
        assert!(
            text2.contains("Not finished: agy ran out of usage"),
            "{text2}"
        );

        let bin3 = tempfile::tempdir().unwrap();
        script(
            bin3.path(),
            "agy",
            &format!("echo fixed > state.txt\n{}\nexit 0", echo_json(&far_error)),
        );
        let r3 = repo();
        let mut out3 = Vec::new();
        let code3 = run(
            &mut out3,
            bin3.path().as_os_str(),
            &opts(r3.path(), &["agy"], Duration::from_secs(20)),
        );
        let text3 = String::from_utf8(out3).unwrap();
        assert_eq!(code3, 0, "{text3}");
        assert!(!text3.contains("out of usage"), "{text3}");
    }

    #[test]
    fn later_unclean_pass_is_accepted_when_check_failed_as_usage_ran_out() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "claude",
            "printf '%s\\n' \"You've hit your weekly limit\"\nexit 1",
        );
        script(bin.path(), "cursor-agent", "echo fixed > state.txt\nexit 1");
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(
                r.path(),
                &["claude", "cursor-agent"],
                Duration::from_secs(20),
            ),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("Accepted, but check these first:"), "{text}");
        assert!(!text.contains("Not finished"), "{text}");
    }

    #[test]
    fn early_ended_agent_is_retried_when_remaining_entries_are_exhausted() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let rl = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}"#;
        let init = r#"{"type":"system","subtype":"init"}"#;
        let ok = r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#;
        script(
            bin.path(),
            "claude",
            &format!(
                "echo c >> {c}\n{rl}\nexit 1",
                c = rec.path().join("claude.starts").display(),
                rl = echo_json(rl),
            ),
        );
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "echo s >> {s}\nif [ -f {seen} ]; then echo fixed > state.txt; {ok}; exit 0; fi\ntouch {seen}\n{init}\nexit 0",
                s = rec.path().join("cursor.starts").display(),
                seen = rec.path().join("seen").display(),
                ok = echo_json(ok),
                init = echo_json(init),
            ),
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(
                r.path(),
                &["claude", "cursor-agent", "claude:sonnet"],
                Duration::from_secs(20),
            ),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        let claude_starts = std::fs::read_to_string(rec.path().join("claude.starts")).unwrap();
        let cursor_starts = std::fs::read_to_string(rec.path().join("cursor.starts")).unwrap();
        assert_eq!(claude_starts.lines().count(), 1, "{text}\n{claude_starts}");
        assert_eq!(cursor_starts.lines().count(), 2, "{text}\n{cursor_starts}");
    }

    #[test]
    fn over_budget_wait_note_includes_date_when_reset_is_another_day() {
        const FIXED_NOW: i64 = 1_797_991_200;
        fn fixed_now() -> i64 {
            FIXED_NOW
        }
        let reset_at = FIXED_NOW + 2 * 86_400;
        let expected = format_local_time(reset_at, FIXED_NOW).unwrap();
        assert!(expected.contains('-'), "{expected}");
        let rl = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{reset_at}}}}}"#
        );
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "claude",
            &format!("echo fixed > state.txt\n{}\nexit 1", echo_json(&rl)),
        );
        let r = repo();
        let mut o = opts(r.path(), &["claude"], Duration::from_secs(20));
        o.wait_for_limit = Some(Duration::from_secs(60));
        let clock = WaitClock {
            now_secs: &fixed_now,
            margin: Duration::ZERO,
            poll_step: Duration::from_millis(50),
            remote_retry_pause: Duration::from_millis(50),
        };
        let mut out = Vec::new();
        let code = run_inner(
            &mut out,
            bin.path().as_os_str(),
            &o,
            &StopFlag::new(),
            &clock,
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains(&format!("resets at {expected}")), "{text}");
    }

    #[test]
    fn remote_interrupt_during_command_keeps_output_and_reports_acceptance_interrupted() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root.path().join("repo");
        init_remote_repo(&remote);
        fake_ssh(bin.path());
        let running = rec.path().join("running");
        let stop = StopFlag::new();
        script(bin.path(), "agy", "echo attempt1 > state.txt");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept = format!(
            "if grep -q attempt1 state.txt; then echo partial-remote; touch '{}'; sleep 30; fi; exit 1",
            running.display()
        );
        o.accept_host = Some(format!("fakehost:{}", remote.display()));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = std::thread::scope(|s| {
            s.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !running.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if running.exists() {
                    std::thread::sleep(Duration::from_millis(50));
                    stop.request(130);
                }
            });
            run_inner(&mut out, bin.path().as_os_str(), &o, &stop, &fast_clock())
        });
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 130, "{text}");
        assert!(text.contains("acceptance interrupted"), "{text}");
        assert!(text.contains("acceptance: interrupted"), "{text}");
        assert!(!text.contains("acceptance: skipped"), "{text}");
        let accept_log = std::fs::read_to_string(
            logs.path()
                .join(
                    crate::relay_log::runs(logs.path())[0]["id"]
                        .as_str()
                        .unwrap(),
                )
                .join("stage1.accept.log"),
        )
        .unwrap();
        assert!(accept_log.contains("partial-remote"), "{accept_log}");
        assert!(!accept_log.contains("__PIPISHRIMP_"), "{accept_log}");
    }

    #[test]
    fn plain_and_stderr_limits_do_not_count_after_main_progress_on_timeout() {
        let bin = tempfile::tempdir().unwrap();
        let cont =
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"continuing"}]}}"#;
        // Plain limit followed by main-agent progress, then timeout: not out of usage.
        script(
            bin.path(),
            "claude",
            &format!(
                "echo \"You've hit your 5-hour limit\"\n{}\nsleep 10",
                echo_json(cont)
            ),
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["claude"], Duration::from_secs(1)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(!text.contains("out of usage"), "{text}");

        // Stderr limit with main-agent progress, then timeout: not out of usage.
        script(
            bin.path(),
            "claude",
            &format!(
                "echo \"You've hit your 5-hour limit\" >&2\n{}\nsleep 10",
                echo_json(cont)
            ),
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["claude"], Duration::from_secs(1)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(!text.contains("out of usage"), "{text}");

        // Stderr limit with no main-agent progress at all, then timeout: counts as out of usage.
        script(
            bin.path(),
            "claude",
            "echo \"You've hit your 5-hour limit\" >&2\nsleep 10",
        );
        let r = repo();
        let mut out = Vec::new();
        let code = run(
            &mut out,
            bin.path().as_os_str(),
            &opts(r.path(), &["claude"], Duration::from_secs(1)),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("out of usage"), "{text}");
    }

    #[test]
    fn reset_time_uses_stream_arrival_time_not_stop_time() {
        use std::sync::atomic::AtomicI64;
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let target = next_local_time_unix(default_now_secs(), 21, 0).unwrap();
        let t_before = target - 5 * 60;
        let bump_done = rec.path().join("bump_done");
        let retry = r#"{"type":"retry","message":"Individual quota reached. Resets 21:00"}"#;
        script(
            bin.path(),
            "agy",
            &format!(
                "{}\nwhile [ ! -f '{}' ]; do sleep 0.02; done\nexit 1",
                echo_json(retry),
                bump_done.display()
            ),
        );
        let clock_now = AtomicI64::new(t_before);
        let get_now = || clock_now.load(Ordering::SeqCst);
        let clock = WaitClock {
            now_secs: &get_now,
            margin: Duration::ZERO,
            poll_step: Duration::from_millis(20),
            remote_retry_pause: Duration::from_millis(50),
        };
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(10));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = std::thread::scope(|s| {
            s.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    let seen = crate::relay_log::runs(logs.path())
                        .first()
                        .is_some_and(|run| {
                            run["id"].as_str().is_some_and(|id| {
                                std::fs::read_to_string(
                                    logs.path().join(id).join("stage1.events.jsonl"),
                                )
                                .is_ok_and(|t| t.contains("Resets 21:00"))
                            })
                        });
                    if seen {
                        clock_now.store(t_before + 25 * 60, Ordering::SeqCst);
                        let _ = std::fs::write(&bump_done, "ok");
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = std::fs::write(&bump_done, "timeout");
            });
            run_inner(
                &mut out,
                bin.path().as_os_str(),
                &o,
                &StopFlag::new(),
                &clock,
            )
        });
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run_rec["stages"][0]["resets_at"].as_i64(), Some(target));
    }

    #[test]
    fn interrupted_repair_round_keeps_repair_label() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let saw = rec.path().join("saw");
        let in_repair = rec.path().join("in-repair");
        let stop = StopFlag::new();
        script(
            bin.path(),
            "agy",
            &format!(
                "if [ ! -f '{saw}' ]; then touch '{saw}'; echo attempt1 > state.txt; exit 0; fi\n\
                 touch '{in_repair}'\nsleep 30",
                saw = saw.display(),
                in_repair = in_repair.display(),
            ),
        );
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.repair = 2;
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = std::thread::scope(|s| {
            s.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !in_repair.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if in_repair.exists() {
                    stop.request(130);
                }
            });
            run_inner(&mut out, bin.path().as_os_str(), &o, &stop, &fast_clock())
        });
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 130, "{text}");
        assert!(
            text.contains("(repair 1/2)") && text.contains("acceptance: skipped"),
            "{text}"
        );
        let run = &crate::relay_log::runs(logs.path())[0];
        let stage2 = &run["stages"][1];
        assert_eq!(stage2["repair"], 1);
        assert_eq!(stage2["repair_max"], 2);
    }

    #[test]
    fn stage_line_and_record_separate_agent_and_check_times() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept = "if grep -q fixed state.txt; then sleep 2; exit 0; fi; exit 1".into();
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        let stage1 = text.lines().find(|l| l.starts_with("stage 1")).unwrap();
        assert!(
            stage1.contains("agent ") && stage1.contains("check "),
            "{stage1}"
        );
        let s = &crate::relay_log::runs(logs.path())[0]["stages"][0];
        let secs = s["secs"].as_u64().unwrap();
        let agent_secs = s["agent_secs"].as_u64().unwrap();
        let check_secs = s["check_secs"].as_u64().unwrap();
        assert!(check_secs >= 2, "stage record: {s}");
        assert!(agent_secs < secs, "stage record: {s}");
    }
}
