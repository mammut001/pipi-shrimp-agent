//! `pipishrimp relay`: run a task through a chain of other coding agents, verifying after each one.
//!
//! The first agent works in an isolated git worktree on a new branch. When it stops, THIS process runs
//! the acceptance command (what the agent says about its own work is never taken as the result). If it
//! passes, the relay is done; if not, the next agent gets a handoff packet made of facts (the files the
//! previous one changed according to git, and the real acceptance output) plus the previous agent's last
//! words, labelled as an unverified claim. The result is left on a branch for the user to review; nothing
//! is applied to the user's own checkout.

#[path = "relay_resume.rs"]
mod relay_resume;
#[path = "relay_review.rs"]
pub(crate) mod relay_review;

use crate::relay_log::{self, RunLog};
use crate::relay_remote::{self, AcceptHost, RemoteCheck};
use pipishrimp_core::agent_stream::{
    format_local_time, json_string_value, local_datetime_unix, next_local_time_unix, parse_line,
    starts_object, AgentEvent, StreamState, ITS_OWN_MODEL,
};
use pipishrimp_core::external::{
    capped_stat, clean_command, commit_failure, git, git_checked, run_limited,
    run_watched_until_result, scan, tail, unattended_argv_with_model, Found, Outcome, Settled,
    Worktree,
};
use pipishrimp_engine::models::ToolExecutionStatus;
use pipishrimp_engine::tools::output_sanitizer::sanitize_execute_code_output;
use serde_json::json;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::OsStr;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime};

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
    /// True only when `--accept` was omitted (no shell check runs; exit 3 on a normal diff).
    pub unchecked: bool,
    /// `"typed"` or `"picked"` (missing in older records means `"typed"`).
    pub chain_from: Option<String>,
    /// Printed as `agents: ...` right after the record exists when relay picked the chain.
    pub picked_note: Option<String>,
    /// Printed right after `where:  ...` when Codex was left out or put last for sign-in.
    pub codex_note: Option<String>,
    /// Printed next to `codex_note` (or in the header on `--resume`) when `agy` is not signed in.
    pub agy_note: Option<String>,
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
    /// The agent (`agent` or `agent:model`) that reads an accepted change (`None`: no review).
    pub review: Option<String>,
    /// How often its findings are sent back (`0..=3`).
    pub review_rounds: usize,
    /// True when this process is the detached child spawned by `relay_detach`.
    pub detached: bool,
}

/// Extra margin added past a reported reset time before resuming.
pub const LIMIT_RESET_MARGIN: Duration = Duration::from_secs(60);
/// Wall-clock check interval while waiting for a usage limit to reset (handles laptop sleep).
const LIMIT_WAIT_POLL_STEP: Duration = Duration::from_secs(15);
/// Maximum number of usage-limit waits allowed in a single run.
const MAX_LIMIT_WAITS: usize = 2;
/// Maximum allowed value for `--repair`.
pub const MAX_REPAIR_ROUNDS: usize = 5;
pub const DEFAULT_ACCEPT_TIMEOUT_SECS: u64 = 600;
pub const DEFAULT_STAGE_TIMEOUT_SECS: u64 = 2400;
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 600;
pub const DEFAULT_REPAIR_ROUNDS: usize = 0;
pub const PICKED_REPAIR_ROUNDS: usize = 1;
/// Maximum allowed value for `--review-rounds`.
pub const MAX_REVIEW_ROUNDS: usize = 3;
pub const DEFAULT_REVIEW_ROUNDS: usize = 1;

/// CLI overrides for `pipishrimp relay --resume <RUN>`.
#[derive(Default)]
pub struct ResumeOptions {
    pub run: String,
    pub cwd: PathBuf,
    pub log_root: Option<PathBuf>,
    /// Follow-up text saying what is still wrong or to change (`--resume <RUN> "<text>"`).
    pub followup: Option<String>,
    pub chain: Option<Vec<String>>,
    pub accept: Option<String>,
    pub accept_host: Option<String>,
    pub accept_timeout: Option<Duration>,
    pub stage_timeout: Option<Duration>,
    pub repair: Option<usize>,
    /// `Some(None)` explicitly turns idle timeout off (`--idle-timeout 0`); `None` keeps old run's value.
    pub idle_timeout: Option<Option<Duration>>,
    pub link: Option<Vec<String>>,
    pub wait_for_limit: Option<Duration>,
    /// `Some("none")` turns the review off; `None` keeps the old run's value.
    pub review: Option<String>,
    pub review_rounds: Option<usize>,
    /// True when this process is the detached child spawned by `relay_detach`.
    pub detached: bool,
}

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

/// Parse a reset time from a usage-limit message: relative (`resets in 2h 10m`), clock time
/// (`resets 9pm`, `resets at 5:30pm`, `resets at 17:30`), or Codex's `try again at <time>`
/// (`try again at 12:53 AM`, `try again at Dec 25th, 2026 12:53 AM`). Clock times without a date
/// resolve to the next such time in this machine's time zone.
pub fn parse_reset_time(message: &str, now_secs: i64) -> Option<i64> {
    parse_reset_time_full(message, now_secs, next_local_time_unix, local_datetime_unix)
}

#[cfg(test)]
fn parse_reset_time_with(
    message: &str,
    now_secs: i64,
    resolve_hhmm: impl Fn(i64, u32, u32) -> Option<i64>,
) -> Option<i64> {
    parse_reset_time_full(message, now_secs, resolve_hhmm, local_datetime_unix)
}

fn parse_reset_time_full(
    message: &str,
    now_secs: i64,
    resolve_hhmm: impl Fn(i64, u32, u32) -> Option<i64>,
    resolve_date: impl Fn(i32, u32, u32, u32, u32) -> Option<i64>,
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
    let mut from = 0;
    while let Some(pos) = find_try_again_at(&low[from..]) {
        let start = from + pos;
        let rest = low[start..].trim_start();
        from = start;
        if let Some((year, month, day, hour, min)) = parse_month_day_year_clock(rest) {
            if let Some(ts) = resolve_date(year, month, day, hour, min) {
                return Some(ts);
            }
        }
        if let Some((hour, min)) = parse_clock_hhmm(rest) {
            if let Some(ts) = resolve_hhmm(now_secs, hour, min) {
                return Some(ts);
            }
        }
    }
    None
}

/// Byte offset just past `"try again at "` on a word boundary.
fn find_try_again_at(low: &str) -> Option<usize> {
    const MARK: &str = "try again at";
    let mut from = 0;
    while let Some(rel) = low[from..].find(MARK) {
        let start = from + rel;
        let before_ok = !low[..start].ends_with(|c: char| c.is_ascii_alphanumeric());
        let tail = &low[start + MARK.len()..];
        if before_ok && tail.starts_with(|c: char| c.is_whitespace()) {
            let trimmed = tail.trim_start();
            if !trimmed.is_empty() {
                return Some(low.len() - trimmed.len());
            }
        }
        from = start + MARK.len();
    }
    None
}

/// Parse a date and clock time like `dec 25th, 2026 12:53 am` at the start of lowercase `input`.
fn parse_month_day_year_clock(input: &str) -> Option<(i32, u32, u32, u32, u32)> {
    let rest = input.trim_start();
    let m_end = rest
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(rest.len());
    let month = match &rest[..m_end] {
        "jan" | "january" => 1,
        "feb" | "february" => 2,
        "mar" | "march" => 3,
        "apr" | "april" => 4,
        "may" => 5,
        "jun" | "june" => 6,
        "jul" | "july" => 7,
        "aug" | "august" => 8,
        "sep" | "sept" | "september" => 9,
        "oct" | "october" => 10,
        "nov" | "november" => 11,
        "dec" | "december" => 12,
        _ => return None,
    };
    let rest = rest[m_end..].trim_start();
    let d_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if d_end == 0 || d_end > 2 {
        return None;
    }
    let day = rest[..d_end].parse::<u32>().ok()?;
    if !(1..=31).contains(&day) {
        return None;
    }
    let mut rest = &rest[d_end..];
    for suf in ["st", "nd", "rd", "th"] {
        if let Some(after) = rest.strip_prefix(suf) {
            rest = after;
            break;
        }
    }
    let rest = if let Some(after_comma) = rest.strip_prefix(',') {
        after_comma.trim_start()
    } else if rest.starts_with(|c: char| c.is_whitespace()) {
        rest.trim_start()
    } else {
        return None;
    };
    let y_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if y_end != 4 {
        return None;
    }
    let year = rest[..y_end].parse::<i32>().ok()?;
    let rest = &rest[y_end..];
    if !rest.starts_with(|c: char| c.is_whitespace()) {
        return None;
    }
    let (hour, min) = parse_clock_hhmm(rest)?;
    Some((year, month, day, hour, min))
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
        &PacketFacts::default(),
    )
}

/// What relay knows about the work so far, beyond the check's output. A missing fact is left out.
#[derive(Default)]
struct PacketFacts<'a> {
    base: Option<&'a str>,
    /// The paths the previous agent's own stage changed, already listed.
    previous_changed: Option<&'a str>,
    accept: Option<&'a str>,
    accept_remote: bool,
    accept_ended: Option<&'a str>,
    /// How the previous stage ended, when it did not finish normally.
    how: Option<&'a str>,
    /// True when the run has no `--accept` command.
    unchecked: bool,
    /// Note about commits brought in from the user's branch and/or unresolved conflict files.
    brought_in_note: Option<&'a str>,
}

/// The longest `--accept` text, stage line and report shown in a packet, in characters.
const PACKET_COMMAND_CHARS: usize = 1000;
const PACKET_HOW_CHARS: usize = 300;
const PACKET_CLAIM_CHARS: usize = 1200;
/// Of a longer report: this much of its start (the conclusion) and of its end.
const PACKET_CLAIM_HEAD_CHARS: usize = 700;
const PACKET_CLAIM_TAIL_CHARS: usize = 500;
/// A failed check's output up to this long is passed on whole.
const PACKET_OUTPUT_CHARS: usize = 6000;
/// Otherwise: this much of its end, and this much of the failures before that.
const PACKET_OUTPUT_PART_CHARS: usize = 3000;

/// At most the last `max` characters of `text`. It starts at a line boundary when one is near,
/// within the first quarter of those characters; a later one would drop most of them.
fn end_from_line_start(text: &str, max: usize) -> &str {
    let Some((at, _)) = text.char_indices().rev().nth(max) else {
        return text;
    };
    // `at` is the character just before the last `max`.
    match text[at..].find('\n') {
        Some(n) if at + n + 1 < text.len() && text[at..at + n].chars().count() <= max / 4 => {
            &text[at + n + 1..]
        }
        _ => {
            let skip = text[at..].chars().next().map_or(0, char::len_utf8);
            &text[at + skip..]
        }
    }
}

/// At most the first `max` characters of `text`, ending at a line boundary when one is near,
/// within the last quarter of those characters.
fn start_to_line_end(text: &str, max: usize) -> &str {
    let Some((end, _)) = text.char_indices().nth(max) else {
        return text;
    };
    // Through the character just after, so that a line ending exactly there is whole.
    let next = end + text[end..].chars().next().map_or(0, char::len_utf8);
    match text[..next].rfind('\n') {
        Some(n) if n > 0 && text[n..end].chars().count() <= max / 4 => &text[..n],
        _ => &text[..end],
    }
}

/// A report for the packet. Agents put the conclusion and what is not confirmed first and recap at
/// the end, so of a long one both ends are kept.
fn shown_claim(text: &str) -> String {
    if text.chars().count() <= PACKET_CLAIM_CHARS {
        return text.to_string();
    }
    let head = start_to_line_end(text, PACKET_CLAIM_HEAD_CHARS);
    let tail = end_from_line_start(text, PACKET_CLAIM_TAIL_CHARS);
    let omitted = text[head.len()..text.len() - tail.len()].chars().count();
    format!("{head}\n[... {omitted} characters omitted ...]\n{tail}")
}

/// `text` without ANSI escape sequences (colours, cursor moves, window titles, links).
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
        } else if chars.next_if_eq(&'[').is_some() {
            while chars.next_if(|c| matches!(c, ' '..='?')).is_some() {}
            chars.next_if(|c| matches!(c, '@'..='~'));
        } else if chars.next_if_eq(&']').is_some() {
            // Ends with BEL or `ESC \`; an unfinished one never takes the next line.
            while let Some(c) = chars.next_if(|c| *c != '\n') {
                if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                    break;
                }
            }
        } else {
            while chars.next_if(|c| matches!(c, ' '..='/')).is_some() {}
            chars.next_if(|c| matches!(c, '0'..='~'));
        }
    }
    out
}

/// What a failed check's output looks like on a screen: no escape sequences, and of a line that
/// was redrawn with `\r` only the last text.
fn as_shown(text: &str) -> String {
    strip_ansi(text)
        .split('\n')
        .map(|line| line.rsplit('\r').find(|s| !s.is_empty()).unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Output of an agent or a check, safe to print on a terminal: as [`as_shown`], and other control
/// characters as spaces. Line breaks and indentation stay; the log files stay raw.
pub(crate) fn printable(text: &str) -> String {
    as_shown(text)
        .chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// What a line that shows a failure contains.
const FAILURE_MARKS: [&str; 10] = [
    "error[",
    "error:",
    "error TS",
    "FAILED",
    "FAIL ",
    "--- FAIL",
    "panicked at",
    "●",
    "✕",
    "AssertionError",
];

/// A heading of Python's unittest above one failure: a rule of dashes is under it.
fn is_failure_heading(lines: &[&str], i: usize) -> bool {
    (lines[i].starts_with("ERROR: ") || lines[i].starts_with("FAIL: "))
        && lines
            .get(i + 1)
            .is_some_and(|next| next.starts_with("-----"))
}

/// A line that starts with an exception's name (`ValueError:`, `pkg.BadException:`), also after
/// pytest's `E   `.
fn is_exception_line(line: &str) -> bool {
    let line = line.strip_prefix("E ").map_or(line, str::trim_start);
    line.split_once(':').is_some_and(|(name, _)| {
        (name.ends_with("Error") || name.ends_with("Exception"))
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
    })
}

fn shows_a_failure(lines: &[&str], i: usize) -> bool {
    let line = lines[i];
    // A bare exception line can be a passing test's log: only pytest's `E ` makes it a reason.
    if is_exception_line(line) {
        return line.starts_with("E ");
    }
    FAILURE_MARKS.iter().any(|mark| line.contains(mark)) || is_failure_heading(lines, i)
}

/// A marked line that only names what failed; the reason is printed elsewhere.
fn only_lists_a_failure(line: &str) -> bool {
    let line = line.trim();
    line.ends_with("... FAILED") || line.starts_with("FAILED ") || line.starts_with("FAIL ")
}

/// At most 500 characters of a line, around its first mark.
fn shortened(line: &str) -> String {
    const MAX: usize = 500;
    let length = line.chars().count();
    if length <= MAX {
        return line.to_string();
    }
    let at = FAILURE_MARKS
        .iter()
        .filter_map(|mark| line.find(mark))
        .min()
        .unwrap_or(0);
    let start = line[..at]
        .chars()
        .count()
        .saturating_sub(100)
        .min(length - MAX);
    let part: String = line.chars().skip(start).take(MAX).collect();
    format!("{part} (cut)")
}

/// The output of a failed check. The end alone can hide the failure behind later passing
/// results, so lines before the end that show one are kept too.
fn failed_output(text: &str) -> String {
    let text = as_shown(text);
    if text.chars().count() <= PACKET_OUTPUT_CHARS {
        return text;
    }
    let end = end_from_line_start(&text, PACKET_OUTPUT_PART_CHARS);
    let before_end = &text[..text.len() - end.len()];
    let starts_inside_a_line = !before_end.ends_with('\n') && !end.starts_with('\n');
    let dropped: Vec<&str> = before_end.lines().collect();
    // Marked lines with what explains them, then the lines that only name a failure, then other
    // exception lines: a passing test can log those.
    let mut reasons = std::collections::BTreeSet::new();
    let mut listing = Vec::new();
    let mut weak = std::collections::BTreeSet::new();
    for (i, line) in dropped.iter().enumerate() {
        let shows = shows_a_failure(&dropped, i);
        if !shows && !is_exception_line(line) {
            continue;
        }
        if shows && only_lists_a_failure(line) {
            listing.push(i);
            continue;
        }
        // `go test -v` prints the reason before the `--- FAIL` line.
        let before = if line.trim_start().starts_with("--- FAIL") {
            2
        } else {
            0
        };
        let set = if shows { &mut reasons } else { &mut weak };
        set.extend(i.saturating_sub(before)..=i);
        let mut after = 0;
        for (j, next) in dropped.iter().enumerate().skip(i + 1) {
            if after == 3 {
                break;
            }
            set.insert(j);
            after += usize::from(!next.trim().is_empty());
        }
    }
    let mut picked = std::collections::BTreeMap::new();
    let mut room = PACKET_OUTPUT_PART_CHARS;
    'lines: for i in reasons.into_iter().chain(listing).chain(weak) {
        if room == 0 {
            break;
        }
        // A heading comes with its exception line, which can be far below it, or not at all.
        let exception = is_failure_heading(&dropped, i)
            .then(|| {
                (i + 1..dropped.len())
                    .take_while(|&j| {
                        !is_failure_heading(&dropped, j) && !dropped[j].starts_with("=====")
                    })
                    .filter(|&j| is_exception_line(dropped[j]))
                    .last()
            })
            .flatten();
        if let Some(j) = exception {
            let both =
                shortened(dropped[i]).chars().count() + shortened(dropped[j]).chars().count();
            if !picked.contains_key(&i) && both + 2 > room {
                break 'lines;
            }
        }
        for i in std::iter::once(i).chain(exception) {
            if room == 0 || picked.contains_key(&i) {
                continue;
            }
            let mut line = shortened(dropped[i]);
            let length = line.chars().count();
            if length > room {
                line = line.chars().take(room).collect();
                line.push_str(" (cut)");
            }
            room = room.saturating_sub(length + 1);
            picked.insert(i, line);
        }
    }
    let gap = |n: usize| format!("[... {n} lines omitted ...]\n");
    let mut out = String::new();
    let mut next = 0;
    for (i, line) in picked {
        if i > next {
            out.push_str(&gap(i - next));
        }
        out.push_str(&line);
        out.push('\n');
        next = i + 1;
    }
    if dropped.len() > next {
        out.push_str(&gap(dropped.len() - next));
    } else if starts_inside_a_line {
        out.push_str("[... part of a line omitted ...]\n");
    }
    out.push_str(end);
    out
}

/// How the acceptance command ended, for the packet.
fn check_ended(outcome: &Outcome, limit: Duration) -> String {
    if outcome.timed_out {
        return format!("stopped at the {} s limit", limit.as_secs());
    }
    match outcome.exit {
        Some(code) => format!("exit code {code}"),
        None => "killed by a signal".to_string(),
    }
}

/// The paths one stage changed, for the packet.
fn stage_paths(paths: &[String]) -> String {
    const MAX: usize = 15;
    if paths.is_empty() {
        return "(none)".to_string();
    }
    let mut out = paths[..paths.len().min(MAX)].join(", ");
    if paths.len() > MAX {
        out.push_str(&format!(", ... and {} more", paths.len() - MAX));
    }
    out
}

/// A stream state that shows paths inside `worktree` without it.
fn state_in(worktree: &std::path::Path) -> StreamState {
    let mut state = StreamState::default();
    state.in_worktree(&worktree.to_string_lossy());
    if let Ok(real) = worktree.canonicalize() {
        state.in_worktree(&real.to_string_lossy());
    }
    state
}

/// The longest a command moved to the background, with nobody waiting for it, holds the idle
/// limit off.
const BACKGROUND_SHELL_HOLD: Duration = Duration::from_secs(120);

/// Whether the idle limit is off after this line; `held` is how long it still is when it is not.
fn busy(state: &StreamState, held: &Cell<Duration>) -> bool {
    let lone = state.only_background_shells();
    held.set(if lone {
        BACKGROUND_SHELL_HOLD
    } else {
        Duration::ZERO
    });
    state.tool_running() && !lone
}

/// What grok says it stopped when its wait for background work ran out.
fn wait_ran_out(stderr: &str) -> Option<String> {
    const MARK: &str = "the wait for background work ran out after ";
    let line = stderr.lines().rev().find(|l| l.contains(MARK))?;
    let what = line
        .split_once('(')
        .and_then(|(_, rest)| rest.rsplit_once(')'))
        .map_or("grok did not name it", |(what, _)| what);
    Some(relay_log::one_line(&printable(what), REASON_CHARS))
}

/// An agent that had answered and was only waiting for commands it left in the background has
/// finished: `outcome` is made to say so, and the commands are returned.
fn left_a_command(
    agent: &str,
    streams: bool,
    state: &StreamState,
    outcome: &mut Outcome,
) -> Option<String> {
    if !streams || outcome.cancelled {
        return None;
    }
    let stopped = outcome.timed_out || outcome.stalled;
    let what = if stopped {
        state.commands_left_running().map(printable)?
    } else if agent == "grok"
        && outcome.exit == Some(1)
        && state.ended_with_text()
        && state.finished() != Some(false)
    {
        wait_ran_out(&outcome.stderr)?
    } else {
        return None;
    };
    outcome.exit = Some(0);
    outcome.timed_out = false;
    outcome.stalled = false;
    Some(what)
}

/// How a limit key names one entry's exact model.
fn exact_model_key(model: Option<&str>) -> String {
    model.map_or_else(|| "default-model".to_string(), |m| format!("model={m}"))
}

/// Whether the usage limit recorded under `key` (`claude`, or `claude:opus` when it covers one
/// model) stops a chain entry.
fn limit_blocks(key: &str, binary: &str, model: Option<&str>) -> bool {
    match key.split_once(':') {
        None => key == binary,
        // agy's limit on the models that are not Gemini; its default model may be one.
        Some(("agy", "third-party")) => {
            binary == "agy" && !model.is_some_and(|m| m.to_ascii_lowercase().contains("gemini"))
        }
        // A limit put on one model by its name: that entry's exact one.
        Some((of, of_model)) if of_model == "default-model" || of_model.starts_with("model=") => {
            of == binary && of_model == exact_model_key(model)
        }
        Some((of, family)) => {
            of == binary && model.is_some_and(|m| m.to_ascii_lowercase().contains(family))
        }
    }
}

/// The last sentence of a hand-off packet.
const CLOSING_PASSED: &str = "Continue from the current state of the files. Do not redo work that is already right. \
     The acceptance command already passes, so compare the current work against the task above, \
     finish anything that is still missing or broken, and finish without making changes if nothing is missing.";
const CLOSING_FAILING: &str =
    "Continue from the current state of the files. Do not redo work that is already right. \
     Finish when the acceptance command exits 0.";
const CLOSING_UNCHECKED: &str =
    "Continue from the current state of the files. Do not redo work that is already right. \
     Finish without changes if nothing is missing.";

fn format_accept_section(
    acceptance_output: &str,
    accept_passed: bool,
    facts: &PacketFacts<'_>,
    on_work: bool,
) -> String {
    let mut check = String::new();
    if let Some(command) = facts.accept {
        let cut = match command.char_indices().nth(PACKET_COMMAND_CHARS) {
            Some((at, _)) => format!("{} (cut)", &command[..at]),
            None => command.to_string(),
        };
        check.push_str(&format!("Acceptance command: {cut}\n"));
        if command.contains("RELAY_BASE") {
            if let Some(base) = facts.base {
                check.push_str(&format!(
                    "In it, RELAY_BASE is {base}; set it when you run the command yourself.\n"
                ));
            }
        }
        if facts.accept_remote {
            check.push_str("(It runs on another machine and may not work here.)\n");
        }
    }
    if let Some(ended) = facts.accept_ended {
        check.push_str(&format!("It ended: {ended}\n"));
    }
    let trimmed = acceptance_output.trim();
    let output = if trimmed.is_empty() {
        "(it printed nothing)".to_string()
    } else if accept_passed {
        tail(trimmed, 2500)
    } else {
        failed_output(trimmed)
    };
    let state = if accept_passed {
        "already passes"
    } else {
        "still failing"
    };
    let where_label = if on_work { " on that work" } else { "" };
    format!(
        "{check}Result of running the acceptance command{where_label} (run by the relay, {state}):\n{output}"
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
    facts: &PacketFacts<'_>,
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
    let mut work = String::new();
    // With nothing changed at all, neither "(none)" nor "already committed" says anything.
    let nothing = changed == "(no file was changed)";
    if let Some(paths) = facts
        .previous_changed
        .filter(|p| !(nothing && *p == "(none)"))
    {
        work.push_str(&format!(
            "\nChanged by the previous agent ({previous}): {paths}"
        ));
    }
    if let Some(base) = facts.base.filter(|_| !nothing) {
        work.push_str(&format!(
            "\nThe work is already committed; to see it: git diff {base} HEAD"
        ));
    }
    let accept_section = format_accept_section(acceptance_output, accept_passed, facts, true);
    let mut claim = match claim {
        Some(text) if !text.trim().is_empty() => {
            let text = text.trim();
            let shown = shown_claim(text);
            format!(
                "What the previous agent said (its own claim, NOT verified; check before relying on it):\n{shown}\n\n"
            )
        }
        Some(_) => "The previous agent finished and left no report.\n\n".to_string(),
        None if out_of_usage => {
            "The previous agent did not finish normally (it ran out of its plan's usage), so it left no report.\n\n"
                .to_string()
        }
        None => "The previous agent did not finish normally (it failed or was stopped), so it left no report.\n\n"
            .to_string(),
    };
    if let Some(how) = facts.how {
        let how: String = how.chars().take(PACKET_HOW_CHARS).collect();
        claim.insert_str(0, &format!("How the previous stage ended: {how}\n"));
    }
    let closing = if facts.unchecked {
        CLOSING_UNCHECKED
    } else if accept_passed {
        CLOSING_PASSED
    } else {
        CLOSING_FAILING
    };
    let merge_section = facts
        .brought_in_note
        .map(|n| format!("\n\n{n}"))
        .unwrap_or_default();
    if facts.unchecked {
        format!(
            "{task}\n\n---\n{intro}\n\
             All changes so far in this relay, by every stage (checked from git):\n{changed}{work}{merge_section}\n\n\
             {claim}{closing}"
        )
    } else {
        format!(
            "{task}\n\n---\n{intro}\n\
             All changes so far in this relay, by every stage (checked from git):\n{changed}{work}{merge_section}\n\n\
             {accept_section}\n\n\
             {claim}{closing}"
        )
    }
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
/// output is the end of what happened. `RELAY_BASE` is the commit the run started from.
fn acceptance_command(dir: &std::path::Path, script: &str, base: &str) -> Command {
    let mut command = Command::new("sh");
    command
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .env("RELAY_BASE", base)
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

const REASON_CHARS: usize = 200;

/// Whether a lowercase line of stderr says why the agent could not work.
fn names_a_reason(low: &str) -> bool {
    const MARKS: [&str; 5] = [
        "not signed in",
        "not logged in",
        "login",
        "unauthorized",
        "denied",
    ];
    MARKS.iter().any(|mark| low.contains(mark))
        || low.match_indices("error").any(|(at, word)| {
            // `Hooks loaded with 9 errors.` only counts them.
            let before = low[..at].trim_end();
            let counted = before.ends_with(|c: char| c.is_ascii_digit())
                && (low[at + word.len()..].starts_with('s') || before.ends_with(" 1"));
            !counted
        })
}

/// A stderr line that names a reason counts only this close to the end.
const REASON_TAIL_LINES: usize = 15;

/// `text` as one short line, with credentials hidden before the cut.
fn short_reason(text: &str) -> String {
    let clean = sanitize_execute_code_output(
        text.as_bytes(),
        b"",
        0,
        None,
        false,
        "",
        ToolExecutionStatus::Failed,
    )
    .stdout;
    relay_log::one_line(&clean, REASON_CHARS)
}

/// If `line` starts with an ISO-8601 timestamp, optional spaces, and a log level
/// (`ERROR`/`WARN`/`INFO`/`DEBUG`/`TRACE`), returns the message after the level and any
/// `a::b::c: ` module path.
fn log_line_message(line: &str) -> Option<&str> {
    let b = line.as_bytes();
    // YYYY-MM-DD[T ]HH:MM:SS
    if b.len() < 19
        || !b[0..4].iter().all(u8::is_ascii_digit)
        || b[4] != b'-'
        || !b[5..7].iter().all(u8::is_ascii_digit)
        || b[7] != b'-'
        || !b[8..10].iter().all(u8::is_ascii_digit)
        || !matches!(b[10], b'T' | b't' | b' ')
        || !b[11..13].iter().all(u8::is_ascii_digit)
        || b[13] != b':'
        || !b[14..16].iter().all(u8::is_ascii_digit)
        || b[16] != b':'
        || !b[17..19].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let mut i = 19;
    // Optional fractional seconds: .123456 (or ,123)
    if i < b.len() && matches!(b[i], b'.' | b',') {
        let start = i + 1;
        i = start;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return None;
        }
    }
    // Optional timezone: Z / z / ±HH:MM / ±HHMM / ±HH
    if i < b.len() && matches!(b[i], b'Z' | b'z') {
        i += 1;
    } else if i < b.len() && matches!(b[i], b'+' | b'-') {
        i += 1;
        if i + 2 > b.len() || !b[i..i + 2].iter().all(u8::is_ascii_digit) {
            return None;
        }
        i += 2;
        if i < b.len() && b[i] == b':' {
            i += 1;
            if i + 2 > b.len() || !b[i..i + 2].iter().all(u8::is_ascii_digit) {
                return None;
            }
            i += 2;
        } else if i + 2 <= b.len() && b[i..i + 2].iter().all(u8::is_ascii_digit) {
            i += 2;
        }
    }
    let after_ts = line[i..].trim_start_matches([' ', '\t']);
    let level = ["ERROR", "WARN", "INFO", "DEBUG", "TRACE"]
        .into_iter()
        .find(|lvl| after_ts.starts_with(lvl))?;
    let after_level = &after_ts[level.len()..];
    if !after_level.is_empty() && !after_level.starts_with([' ', '\t']) {
        return None;
    }
    let body = after_level.trim_start_matches([' ', '\t']);
    let msg = match body.split_once(": ") {
        Some((target, rest))
            if target.contains("::")
                && target.split("::").all(|seg| {
                    !seg.is_empty()
                        && seg
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
                }) =>
        {
            rest.trim_start_matches([' ', '\t'])
        }
        _ => body,
    };
    Some(msg)
}

/// Why an agent could not work, as one short line: a late line of stderr that names a reason, else
/// the result event's error, else the last line of stderr. A program's own log line is weaker than
/// `error_text`, and without `error_text` loses its timestamp, level, and module path.
fn failure_reason(stderr: &str, error_text: Option<&str>) -> Option<String> {
    let lines: Vec<String> = as_shown(stderr)
        .lines()
        .map(|l| relay_log::one_line(l, usize::MAX))
        .filter(|l| !l.is_empty() && l != "Reading additional input from stdin...")
        .collect();
    let lines = &lines[lines.len().saturating_sub(REASON_TAIL_LINES)..];
    let error = error_text.map(strip_ansi).filter(|t| !t.trim().is_empty());
    let line = match lines.iter().position(|l| names_a_reason(&l.to_lowercase())) {
        Some(at) => {
            let line = &lines[at];
            if let Some(msg) = log_line_message(line) {
                match error {
                    Some(err) => err,
                    None if msg.is_empty() => line.clone(),
                    None => msg.to_string(),
                }
            } else {
                let message = line
                    .ends_with('{')
                    .then(|| {
                        lines[at + 1..]
                            .iter()
                            .find_map(|l| json_string_value(l, "message"))
                    })
                    .flatten()
                    .map(|m| strip_ansi(&m));
                match message {
                    Some(message) => format!("{line} {message}"),
                    None => line.clone(),
                }
            }
        }
        None => error.or_else(|| {
            lines.last().map(|last| match log_line_message(last) {
                Some(msg) if !msg.is_empty() => msg.to_string(),
                _ => last.clone(),
            })
        })?,
    };
    Some(short_reason(&line)).filter(|l| !l.is_empty())
}

/// What to do about a reason, when relay knows.
fn reason_hint(reason: &str, agent: &str, files: usize, id: Option<&str>) -> String {
    reason_hint_with(reason, agent, files, id, |name| {
        std::env::var_os(name).is_some_and(|v| !v.is_empty())
    })
}

/// Sign-in variables of `claude` that `clean_command` removes from every agent.
const CLAUDE_SIGN_IN_VARS: [&str; 3] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

/// Whether `reason` says that `agent` is not signed in on this machine.
fn needs_sign_in(reason: &str, agent: &str) -> bool {
    let low = reason.to_lowercase();
    ["not signed in", "not logged in"]
        .iter()
        .any(|mark| low.contains(mark))
        || (agent == "claude" && low.contains("please run /login"))
        || (agent == "agy"
            && [
                "authentication timed out",
                "authentication required",
                "please sign in",
            ]
            .iter()
            .any(|mark| low.contains(mark)))
        || (agent == "codex"
            && [
                "401 unauthorized",
                "access token could not be refreshed",
                "sign in again",
            ]
            .iter()
            .any(|mark| low.contains(mark)))
}

/// List the agents that could not work and why.
fn list_could_not_work<W: Write>(w: &mut W, could_not_work: &[(usize, String, String)]) {
    let _ = writeln!(w, "No agent could work:");
    for (_, agent, why) in could_not_work {
        let _ = writeln!(w, "  {agent}: {}", printable(why));
    }
}

/// [`reason_hint`], asking `is_set` about the variables of the session relay runs in.
fn reason_hint_with(
    reason: &str,
    agent: &str,
    files: usize,
    id: Option<&str>,
    is_set: impl Fn(&str) -> bool,
) -> String {
    let low = reason.to_lowercase();
    if needs_sign_in(reason, agent) {
        let unpassed: Vec<&str> = CLAUDE_SIGN_IN_VARS
            .into_iter()
            .filter(|name| agent == "claude" && is_set(name))
            .collect();
        let unpassed = if unpassed.is_empty() {
            String::new()
        } else {
            format!(
                "; relay does not pass {} on; claude needs its own saved login",
                unpassed.join(", ")
            )
        };
        // The command ends the line, so that it can be copied as printed.
        let resume = id
            .map(|id| format!(", then: pipishrimp relay --resume {id}"))
            .unwrap_or_default();
        let how = if agent == "codex" && is_set("CODEX_API_KEY") {
            "codex used CODEX_API_KEY: correct it or unset it".to_string()
        } else if agent == "codex" {
            format!("sign in to {agent} on this machine with `codex login`")
        } else {
            format!("sign in to {agent} on this machine")
        };
        return format!(" ({how}{unpassed}){resume}");
    }
    let refused = [
        "unexpected argument",
        "unknown option",
        "unrecognized option",
    ];
    let refused = refused.iter().any(|mark| low.contains(mark))
        || (low.contains("invalid value") && low.contains(" for '--"));
    if files == 0 && refused {
        if low.contains("--model") {
            return format!(
                " (the chain names a model {agent} does not know; change `{agent}:<model>` in --chain)"
            );
        }
        return format!(
            " (this version of {agent} does not know an option relay needs; update it)"
        );
    }
    String::new()
}

/// After a stage that left no claim, the next agent gets the line that says why. One line, cut
/// short, so a long dump cannot blow the prompt. A headless run cannot approve a command; say so
/// when the line is that refusal.
fn last_error_note(stderr: &str, reason: Option<&str>) -> Option<String> {
    let shown = match reason {
        Some(reason) => short_reason(reason),
        None => failure_reason(stderr, None)?,
    };
    let mut note = format!("The agent's last error output:\n{shown}\n\n");
    let last = stderr.lines().rev().find(|l| !l.trim().is_empty());
    let last = last.unwrap_or_default();
    let low = format!("{shown}\n{last}").to_lowercase();
    if low.contains("permission") || low.contains("approval") {
        note.push_str(
            "Nobody can approve commands in this run: avoid the refused command and work with simple commands and your edit tools.\n\n",
        );
    }
    Some(note)
}

fn attach_last_error(mut packet: String, stderr: &str, reason: Option<&str>) -> String {
    let Some(note) = last_error_note(stderr, reason) else {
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
/// A line that does not start like a JSON object is kept as itself. A known event with nothing to say
/// (the echoed prompt, thinking, a shell moved to the background) is not: its raw JSON
/// would make the task text look like the agent's own words. Tool calls are not either.
fn spoken_on_line(line: &str) -> Vec<String> {
    let events = parse_line(line);
    if events.is_empty() {
        if !plain_line(line) {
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
    if plain_line(line) {
        plain.push_line(line);
    }
}

/// A blank line is not a report. A `{` line is an event, even when we kept none of its text or
/// it did not parse: what it quotes is not the agent's own words.
fn plain_line(line: &str) -> bool {
    !line.is_empty() && !starts_object(line)
}

/// `final_text`, then every plain stdout line (already joined by newlines).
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

/// The line in the last lines of an agent's own words that says it was refused. Naming a limit is
/// not enough: a task can be about rate limits.
fn refusal_line(spoken: &str) -> Option<String> {
    last_lines(spoken)
        .lines()
        .find(|line| {
            let low = line.to_lowercase().replace('’', "'");
            let said: String = sentences(&low)
                .into_iter()
                .filter(|s| !is_conditional(s))
                .collect();
            says_refused(&said)
        })
        .map(|line| line.trim().chars().take(160).collect())
}

/// A period inside a word (`relay.rs`) ends no sentence.
fn sentences(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = line;
    while !rest.is_empty() {
        let end = rest
            .char_indices()
            .map(|(at, c)| (c, at + c.len_utf8()))
            .find(|&(c, after)| {
                matches!(c, '.' | '!' | '?')
                    && !rest[after..].starts_with(|next: char| !next.is_whitespace())
            })
            .map_or(rest.len(), |(_, after)| after);
        let (sentence, after) = rest.split_at(end);
        out.push(sentence);
        rest = after;
    }
    out
}

/// A sentence that says what would happen is not a refusal.
fn is_conditional(sentence: &str) -> bool {
    let first = sentence
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .split(|c: char| !c.is_alphanumeric())
        .next();
    matches!(first, Some("if" | "when" | "once" | "should"))
}

fn says_refused(low: &str) -> bool {
    [
        "limit reached",
        "quota reached",
        "out of usage",
        "out of extra usage",
        "quota exceeded",
        "limit exceeded",
    ]
    .iter()
    .any(|p| low.contains(p))
        || ["you've", "you have", "you"].iter().any(|you| {
            ["hit", "reached"].iter().any(|verb| {
                low.split_once(&format!("{you} {verb} your "))
                    .is_some_and(|(_, what)| {
                        what.split(|c: char| !c.is_alphanumeric())
                            .any(|w| ["limit", "limits", "quota", "cap"].contains(&w))
                    })
            })
        })
}

/// What stops a retry when nothing was changed: a refusal in the agent's words, or a limit phrase
/// in stderr. Not the event stream.
fn limit_in_words(spoken: &str, stderr: &str) -> Option<String> {
    refusal_line(spoken).or_else(|| relay_log::usage_limit_line(stderr))
}

/// One chain entry: `agent` or `agent:model` (the model goes to the agent's own model flag).
pub(crate) fn resolve_chain<'a>(
    chain: &[String],
    found: &'a [Found],
) -> Result<Vec<(&'a Found, Option<String>)>, String> {
    let mut out = Vec::new();
    let usable: Vec<&str> = crate::agents::KNOWN
        .iter()
        .filter(|a| a.unattended.is_some())
        .map(|a| a.binary)
        .collect();
    let usable = usable.join(", ");
    for entry in chain {
        let (name, model) = match entry.split_once(':') {
            Some((n, m)) => (
                n.trim(),
                Some(m.trim().to_string()).filter(|m| !m.is_empty()),
            ),
            None => (entry.trim(), None),
        };
        let Some(f) = found.iter().find(|f| f.agent.binary == name) else {
            return Err(format!(
                "`{name}` was not found on PATH (relay can start: {usable}; `pipishrimp agents` lists the ones installed here)"
            ));
        };
        if f.agent.unattended.is_none() {
            return Err(format!(
                "`{name}` has no verified unattended mode yet, so relay will not start it; usable: {usable}"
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

/// A directory that ignores itself (`.pytest_cache/`, `.venv/`): its own `.gitignore` says `*`.
fn ignores_itself(dir: &std::path::Path, entry: &str) -> bool {
    entry.ends_with('/')
        && std::fs::read_to_string(dir.join(entry).join(".gitignore"))
            .is_ok_and(|text| text.lines().any(|line| line.trim_end() == "*"))
}

const TOOL_CACHE_DIRS: [&str; 4] = ["__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache"];

/// Ignored entries that only tools fill: cache directories at any depth and `*.pyc` files.
fn is_tool_cache_path(entry: &str) -> bool {
    (!entry.ends_with('/') && entry.ends_with(".pyc"))
        || entry
            .trim_end_matches('/')
            .split('/')
            .any(|part| TOOL_CACHE_DIRS.contains(&part))
}

/// Last non-blank line of a check's output, safe to print, at most 160 characters.
/// What `npm error ...` (`npm ERR! ...` before npm 10) says after its prefix.
fn npm_error_text(line: &str) -> Option<&str> {
    line.strip_prefix("npm error")
        .or_else(|| line.strip_prefix("npm ERR!"))
        .map(str::trim)
}

/// A line npm adds that says nothing about the failure: an update notice, or where its log is.
fn is_npm_chatter(line: &str) -> bool {
    line.starts_with("npm notice")
        || npm_error_text(line).is_some_and(|t| t.starts_with("A complete log of this run"))
}

/// The line of a check's output that says best why it failed: the last one, or, when npm itself
/// gave up, the first line of its closing block that names the reason.
fn last_check_line(text: &str) -> Option<String> {
    let text = printable(text);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let telling: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| !is_npm_chatter(l))
        .collect();
    let reason = telling
        .iter()
        .rev()
        .map_while(|l| npm_error_text(l).map(|t| (*l, t)))
        .filter(|(_, t)| !t.is_empty() && !t.starts_with("code "))
        .last()
        .map(|(l, _)| l);
    reason
        .or_else(|| telling.last().copied())
        .or_else(|| lines.last().copied())
        .map(|l| l.chars().take(160).collect())
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn match_iso_date(b: &[u8], i: usize) -> Option<usize> {
    if i > 0 && is_word_byte(b[i - 1]) {
        return None;
    }
    let s = b.get(i..i + 10)?;
    let is_digits = |r: std::ops::Range<usize>| s[r].iter().all(u8::is_ascii_digit);
    if is_digits(0..4) && s[4] == b'-' && is_digits(5..7) && s[7] == b'-' && is_digits(8..10) {
        let mut end = i + 10;
        if b.get(end).is_some_and(u8::is_ascii_digit) {
            return None;
        }
        if matches!(b.get(end), Some(b'T' | b'_' | b'-')) {
            let mut p = end + 1;
            let mut saw_digit = false;
            while let Some(&c) = b.get(p) {
                if c.is_ascii_digit() {
                    saw_digit = true;
                    p += 1;
                } else if matches!(c, b'_' | b':' | b'.' | b'-') {
                    p += 1;
                } else {
                    break;
                }
            }
            if saw_digit
                && b.get(p) == Some(&b'Z')
                && !b.get(p + 1).is_some_and(u8::is_ascii_alphanumeric)
            {
                end = p + 1;
            }
        }
        return Some(end);
    }
    None
}

fn match_temp_dir(b: &[u8], i: usize) -> Option<usize> {
    if i > 0 && is_word_byte(b[i - 1]) {
        return None;
    }
    let prefix = b.get(i..i + 4)?;
    if prefix != b"tmp." && prefix != b".tmp" {
        return None;
    }
    let mut end = i + 4;
    while b.get(end).is_some_and(u8::is_ascii_alphanumeric) {
        end += 1;
    }
    (end > i + 4).then_some(end)
}

fn match_clock_time(b: &[u8], i: usize) -> Option<usize> {
    if i > 0 && b[i - 1].is_ascii_digit() {
        return None;
    }
    let s = b.get(i..i + 8)?;
    let is_digits = |r: std::ops::Range<usize>| s[r].iter().all(u8::is_ascii_digit);
    if !(is_digits(0..2) && s[2] == b':' && is_digits(3..5) && s[5] == b':' && is_digits(6..8)) {
        return None;
    }
    let mut end = i + 8;
    if b.get(end) == Some(&b'.') && b.get(end + 1).is_some_and(u8::is_ascii_digit) {
        end += 1;
        while b.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
    }
    if b.get(end).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    Some(end)
}

fn match_hex_addr(b: &[u8], i: usize) -> Option<usize> {
    if i > 0 && is_word_byte(b[i - 1]) {
        return None;
    }
    if b.get(i) != Some(&b'0') || !matches!(b.get(i + 1), Some(b'x' | b'X')) {
        return None;
    }
    let mut end = i + 2;
    while b.get(end).is_some_and(u8::is_ascii_hexdigit) {
        end += 1;
    }
    if end == i + 2 || b.get(end).is_some_and(|c| is_word_byte(*c)) {
        return None;
    }
    Some(end)
}

fn match_duration(b: &[u8], i: usize) -> Option<usize> {
    if i > 0 && (is_word_byte(b[i - 1]) || b[i - 1] == b'.') {
        return None;
    }
    let mut pos = i;
    while b.get(pos).is_some_and(u8::is_ascii_digit) {
        pos += 1;
    }
    if pos == i {
        return None;
    }
    if b.get(pos) == Some(&b'.') && b.get(pos + 1).is_some_and(u8::is_ascii_digit) {
        pos += 1;
        while b.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
    }
    if matches!(b.get(pos), Some(b' ' | b'\t')) {
        pos += 1;
    }
    // Longest units first so e.g. `seconds` matches before `s` and `min` before `m`.
    for unit in ["seconds", "secs", "sec", "min", "ms", "s", "m"] {
        let u = unit.as_bytes();
        if b.get(pos..pos + u.len()) == Some(u)
            && !b.get(pos + u.len()).is_some_and(|c| is_word_byte(*c))
        {
            return Some(pos + u.len());
        }
    }
    None
}

fn strip_volatile_tokens(line: &str) -> String {
    let b = line.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if let Some(end) = match_iso_date(b, i)
            .or_else(|| match_clock_time(b, i))
            .or_else(|| match_hex_addr(b, i))
            .or_else(|| match_duration(b, i))
        {
            i = end;
        } else if let Some(end) = match_temp_dir(b, i) {
            out.extend_from_slice(&b[i..i + 4]);
            i = end;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    // Every dropped span consists solely of ASCII bytes, so the remainder is valid UTF-8.
    String::from_utf8(out).unwrap_or_default()
}

/// Normalize a check's output for comparison across runs: drops durations, clock times, ISO dates,
/// hexadecimal addresses, and trailing blanks. Returns `None` when the output is empty or only
/// blanks.
fn same_check_key(text: &str) -> Option<String> {
    let shown = printable(text);
    if shown.trim().is_empty() {
        return None;
    }
    // npm shows its update notice only now and then.
    let mut lines: Vec<String> = shown
        .lines()
        .filter(|l| !l.trim_start().starts_with("npm notice"))
        .map(|l| strip_volatile_tokens(l).trim_end().to_string())
        .collect();
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Relative directory (with a trailing `/`) of a leading `cd <dir>` followed by `&&` or `;`
/// in an acceptance command (plain or quoted, relative, no variables).
fn leading_cd(command: &str) -> Option<String> {
    let s = command.trim_start();
    let rest = s.strip_prefix("cd")?;
    if !rest.starts_with(|c: char| c.is_ascii_whitespace()) {
        return None;
    }
    let rest = rest.trim_start();
    let (raw, after) = match rest.as_bytes().first()? {
        b'\'' => {
            let end = rest[1..].find('\'')?;
            let inner = &rest[1..1 + end];
            if inner.contains(['$', '`']) {
                return None;
            }
            (inner, &rest[2 + end..])
        }
        b'"' => {
            let end = rest[1..].find('"')?;
            let inner = &rest[1..1 + end];
            if inner.contains(['$', '`', '\\']) {
                return None;
            }
            (inner, &rest[2 + end..])
        }
        _ => {
            let end = rest
                .find(|c: char| c.is_ascii_whitespace() || matches!(c, ';' | '&'))
                .unwrap_or(rest.len());
            let word = &rest[..end];
            if word.is_empty()
                || word.contains(['$', '`', '\\', '\'', '"', '|', '<', '>', '(', ')'])
            {
                return None;
            }
            (word, &rest[end..])
        }
    };
    let after = after.trim_start();
    if !after.starts_with("&&") && !after.starts_with(';') {
        return None;
    }
    if raw.is_empty() || raw == "-" || raw.starts_with('/') || raw.starts_with('~') {
        return None;
    }
    let mut parts = Vec::new();
    for c in std::path::Path::new(raw).components() {
        match c {
            std::path::Component::Normal(p) => parts.push(p.to_str()?),
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| format!("{}/", parts.join("/")))
}

/// Normalize a relative path for `git cat-file -e <base>:<path>` (drops `.` and resolves `..`).
fn normalize_git_rel(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for c in std::path::Path::new(path).components() {
        match c {
            std::path::Component::Normal(p) => parts.push(p.to_str()?),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop()?;
            }
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// True when a shell's exit-127 message names a relative path containing `/` (for example
/// `./check.sh` or `scripts/test.sh`), which the task itself may create. One that the user's
/// checkout has (ignored by git, like `node_modules/.bin/jest`) is not the task's to create,
/// unless `base` has it too (meaning the relay's own work removed it).
fn missing_relative_program(
    output: &str,
    repo: &std::path::Path,
    base: &str,
    prefix: &str,
    accept: &str,
) -> bool {
    let cd = leading_cd(accept);
    let checkout = repo.join(prefix);
    let has_in_base = |rel: &str| {
        if base.is_empty() {
            return false;
        }
        let Some(norm) = normalize_git_rel(&format!("{prefix}{rel}")) else {
            return false;
        };
        git_checked(repo, &["cat-file", "-e", &format!("{base}:{norm}")]).is_some()
    };
    let is_rel_path = |tok: &str| {
        let tok = tok
            .trim()
            .trim_matches(|c| matches!(c, '\'' | '"' | '`' | ',' | ';'));
        let tok = tok
            .strip_prefix("can't open ")
            .or_else(|| tok.strip_prefix("cannot open "))
            .unwrap_or(tok)
            .trim()
            .trim_matches(|c| matches!(c, '\'' | '"' | '`'));
        if tok.is_empty() || tok.starts_with('/') || !tok.contains('/') {
            return false;
        }
        let candidates: Vec<String> = match &cd {
            Some(dir) => vec![format!("{dir}{tok}"), tok.to_string()],
            None => vec![tok.to_string()],
        };
        if let Some(found) = candidates.iter().find(|rel| checkout.join(rel).exists()) {
            return has_in_base(found);
        }
        true
    };
    output.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        let trimmed = lower.trim_end();
        if let Some(before) = trimmed
            .strip_suffix(": not found")
            .or_else(|| trimmed.strip_suffix(": no such file or directory"))
            .or_else(|| trimmed.strip_suffix(": no such file"))
        {
            let orig_before = &line[..before.len()];
            if let Some(tok) = orig_before.rsplit(':').next() {
                if is_rel_path(tok) {
                    return true;
                }
            }
        }
        if let Some((_, after)) = trimmed.split_once("no such file or directory:") {
            let trimmed_line = line.trim_end();
            let idx = trimmed_line.len() - after.len();
            if is_rel_path(&trimmed_line[idx..]) {
                return true;
            }
        }
        false
    })
}

/// What every worktree of a repository shares with the user's own checkout.
struct SharedSettings {
    config: BTreeMap<String, Vec<String>>,
    /// Size and modification time of each hook file.
    hooks: BTreeMap<String, (u64, Option<SystemTime>)>,
}

/// `None` when git cannot say.
fn shared_settings(repo: &std::path::Path) -> Option<SharedSettings> {
    let listed = git_checked(repo, &["config", "--local", "--list", "-z"])?;
    let common = git_checked(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let mut config: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in listed.split('\0').filter(|e| !e.is_empty()) {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
        if !key.starts_with("branch.") && !key.starts_with("submodule.") {
            config
                .entry(key.to_string())
                .or_default()
                .push(value.to_string());
        }
    }
    let hooks = std::fs::read_dir(std::path::Path::new(common.trim()).join("hooks"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let file = std::fs::metadata(entry.path())
                .or_else(|_| entry.metadata())
                .ok()?;
            (!file.is_dir() && !name.ends_with(".sample"))
                .then(|| (name, (file.len(), file.modified().ok())))
        })
        .collect();
    Some(SharedSettings { config, hooks })
}

/// A config key as it may be shown: a URL with a user in it can be a token.
fn setting_name(key: &str) -> String {
    match (key.find('.'), key.rfind('.')) {
        (Some(first), Some(last)) if first < last && key[first..last].contains('@') => {
            format!("{}.….{}", &key[..first], &key[last + 1..])
        }
        _ => relay_log::one_line(key, 120),
    }
}

/// The names of what differs, never the values.
fn changed_settings(before: &SharedSettings, after: &SharedSettings) -> Vec<String> {
    let keys: BTreeSet<&String> = before.config.keys().chain(after.config.keys()).collect();
    let hooks: BTreeSet<&String> = before.hooks.keys().chain(after.hooks.keys()).collect();
    keys.into_iter()
        .filter(|key| before.config.get(*key) != after.config.get(*key))
        .map(|key| setting_name(key))
        .chain(
            hooks
                .into_iter()
                .filter(|name| before.hooks.get(*name) != after.hooks.get(*name))
                .map(|name| format!("hooks/{}", relay_log::one_line(name, 80))),
        )
        .collect()
}

fn settings_sentence(when: &str, names: &[String]) -> String {
    let mut listed = names[..names.len().min(5)].join(", ");
    if names.len() > 5 {
        listed.push_str(&format!(" and {} more", names.len() - 5));
    }
    format!(
        "the repository's shared git settings changed during {when} ({listed}); they apply to your own checkout too"
    )
}

/// Say what of the shared settings changed since `before`, and add it to the run's names.
fn note_settings<W: Write>(
    w: &mut W,
    repo: &std::path::Path,
    before: Option<&SharedSettings>,
    when: &str,
    all: &mut Vec<String>,
) -> Vec<String> {
    let Some((before, after)) = before.zip(shared_settings(repo)) else {
        return Vec::new();
    };
    let changed = changed_settings(before, &after);
    if !changed.is_empty() {
        let _ = writeln!(w, "note: {}", settings_sentence(when, &changed));
    }
    for name in &changed {
        if !all.contains(name) {
            all.push(name.clone());
        }
    }
    changed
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

/// Ignored dependency directories of the user's checkout, at its top, where relay was started
/// (`prefix`), and below a leading `cd <dir>` in `accept`, that the worktree does not have and
/// `--link` does not name.
#[cfg(unix)]
fn unlinked_dependencies(wt: &Worktree, prefix: &str, accept: &str, links: &[&str]) -> Vec<String> {
    let mut places = vec![String::new()];
    if !prefix.is_empty() {
        places.push(prefix.to_string());
    }
    if let Some(cd) = leading_cd(accept) {
        let cd_place = format!("{prefix}{cd}");
        if !places.contains(&cd_place) {
            places.push(cd_place);
        }
    }
    places
        .iter()
        .flat_map(|place| ["node_modules", ".venv", "venv"].map(|dir| format!("{place}{dir}")))
        .filter(|name| {
            !links.contains(&name.as_str())
                && wt.repo.join(name).is_dir()
                && wt.path.join(name).symlink_metadata().is_err()
                && is_ignored(&wt.repo, name)
        })
        .collect()
}

/// Says that `name` is not in the worktree, and how to link it where `--link` can take it.
fn not_linked_note(name: &str) -> String {
    let note = format!("note: {name} is not in the relay worktree");
    // `--link` splits its value at commas.
    if name.contains(',') {
        return note;
    }
    let plain = |c: char| c.is_ascii_alphanumeric() || "_./-".contains(c);
    let arg = if name.chars().all(plain) {
        name.to_string()
    } else {
        relay_remote::sh_quote(name)
    };
    format!("{note}; --link {arg} links yours in")
}

#[cfg(not(unix))]
fn unlinked_dependencies(
    _wt: &Worktree,
    _prefix: &str,
    _accept: &str,
    _links: &[&str],
) -> Vec<String> {
    Vec::new()
}

/// Append `line` with its line break in one `write_all` call so concurrent relays do not tear it.
#[cfg(unix)]
fn append_exclude_line(exclude: &std::path::Path, line: &str) -> Result<(), String> {
    let existing = std::fs::read_to_string(exclude).unwrap_or_default();
    let entry = if !existing.is_empty() && !existing.ends_with('\n') {
        format!("\n{line}\n")
    } else {
        format!("{line}\n")
    };
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(exclude)
        .map_err(|e| e.to_string())?;
    f.write_all(entry.as_bytes()).map_err(|e| e.to_string())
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
    append_exclude_line(&exclude, &line)?;
    if !is_ignored(&wt.path, name) {
        append_exclude_line(&exclude, &line)?;
    }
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
    // Again, for a registration whose directory only went just now. Never a prune: it would also
    // drop the user's own worktrees whose disk is not mounted.
    git(
        &wt.repo,
        &["worktree", "remove", "--force", "--force", &path],
    );
    git(&wt.repo, &["branch", "-D", &wt.branch]);
}

fn note_log<W: Write>(w: &mut W, log: &Option<RunLog>) {
    if let Some(log) = log {
        let _ = writeln!(
            w,
            "Log:  {}   (pipishrimp relay-log {})",
            log.dir().display(),
            log.id().unwrap_or("last")
        );
        if let Some(id) = log.id() {
            for line in log.excluded() {
                let _ = writeln!(
                    w,
                    "note: {line} stays in .git/info/exclude, so git hides it in your own checkout too, until: pipishrimp relay-clean {id} --yes"
                );
            }
        }
        note_unwritten(w, log);
    }
}

fn note_unwritten<W: Write>(w: &mut W, log: &RunLog) {
    if let Some(e) = log.save_error() {
        let _ = writeln!(
            w,
            "note: the run record could not be written ({e}); relay-log and relay-status may show this run wrongly"
        );
    }
}

fn note_continue<W: Write>(w: &mut W, log: &Option<RunLog>) {
    if let Some(line) = log.as_ref().and_then(RunLog::continue_command) {
        let _ = writeln!(w, "{line}");
    }
}

fn next_limit_reset(exhausted: &HashMap<String, ExhaustedAgent>) -> Option<(i64, String, usize)> {
    exhausted
        .iter()
        .filter_map(|(key, ex)| {
            let chain_index = ex.chain_index?;
            let t = ex.resets_at?;
            // A model's reset is no use while the whole plan stays out for longer.
            let plan = key
                .split_once(':')
                .and_then(|(binary, _)| exhausted.get(binary));
            if plan.is_some_and(|p| p.resets_at.is_none() || p.resets_at > Some(t)) {
                return None;
            }
            Some((t, key.clone(), chain_index))
        })
        .min_by_key(|(t, _, _)| *t)
}

fn note_continue_or_wait<W: Write>(
    w: &mut W,
    log: &Option<RunLog>,
    opts: &RelayOptions,
    exhausted: &HashMap<String, ExhaustedAgent>,
    only_waiting_left: bool,
    clock: &WaitClock<'_>,
) {
    if only_waiting_left && opts.wait_for_limit.is_none() {
        if let (Some(id), Some((resets_at, _, _))) = (
            log.as_ref().and_then(RunLog::id),
            next_limit_reset(exhausted),
        ) {
            let now = (clock.now_secs)();
            let target = resets_at.saturating_add(clock.margin.as_secs() as i64);
            let wait_secs = target.saturating_sub(now).max(0) as u64;
            let hours = wait_secs.div_ceil(3600) + 1;
            let when = format_hhmm(target, now);
            let cmd = log
                .as_ref()
                .and_then(RunLog::continue_command)
                .unwrap_or_else(|| format!("Continue:  pipishrimp relay --resume {id}"));
            let marker = format!("--resume {id}");
            let base = match cmd.split_once(&marker) {
                Some((head, tail)) if !tail.split_whitespace().any(|tok| tok == "--detach") => {
                    format!("{head}{marker} --detach{tail}")
                }
                Some(_) => cmd,
                None => format!("{cmd} --detach"),
            };
            let _ = writeln!(
                w,
                "{base} --wait-for-limit {hours}h   (waits until {when}, then goes on by itself)"
            );
            return;
        }
    }
    note_continue(w, log);
}

fn note_ask_again<W: Write>(w: &mut W, log: &Option<RunLog>) {
    if let Some(id) = log.as_ref().and_then(RunLog::id) {
        let _ = writeln!(
            w,
            "Ask again, more exactly:  pipishrimp relay --resume {id} \"<what to change, and in which file>\""
        );
    }
}

/// Right after the merge command of an accepted run.
fn note_after_merge<W: Write>(w: &mut W, log: &Option<RunLog>) {
    if let Some(id) = log.as_ref().and_then(|log| log.id()) {
        let _ = writeln!(w, "After merging:  pipishrimp relay-clean {id} --yes");
    }
}

/// After the clean-up command of a run that went on from another one.
fn note_clean_takes_all<W: Write>(w: &mut W, log: &Option<RunLog>, went_on: bool) {
    if went_on && log.as_ref().and_then(RunLog::id).is_some() {
        let _ = writeln!(w, "(that relay-clean also removes the earlier rounds)");
    }
}

/// After the merge line (or where it would be) on endings that leave work on a branch.
fn note_change_it<W: Write>(w: &mut W, log: &Option<RunLog>) {
    if let Some(id) = log.as_ref().and_then(|log| log.id()) {
        let longer_accept = log
            .as_ref()
            .and_then(RunLog::accept_timeout_flag)
            .unwrap_or_default();
        let _ = writeln!(
            w,
            "Change it:  pipishrimp relay --resume {id}{longer_accept} \"<what is still wrong>\""
        );
    }
}

/// After the merge command: what to do when the user signs their commits.
fn note_unsigned<W: Write>(w: &mut W, wt: &Worktree) {
    let commits = format!("{}..{}", wt.base, wt.branch);
    if git(&wt.repo, &["config", "--type=bool", "commit.gpgsign"]).trim() == "true"
        && git(&wt.repo, &["rev-list", "--count", &commits]).trim() != "0"
    {
        let _ = writeln!(
            w,
            "relay's commits are unsigned; for one commit of your own (stops when something is staged): git diff --cached --quiet && git merge --squash {} && git commit",
            wt.branch
        );
    }
}

/// Current branch name of `repo`, or `None` when detached or git fails.
fn checkout_branch(repo: &std::path::Path) -> Option<String> {
    let out = git_checked(
        repo,
        &[
            "--no-optional-locks",
            "symbolic-ref",
            "--quiet",
            "--short",
            "HEAD",
        ],
    )?;
    let name = out.trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn head_label(repo: &std::path::Path) -> Option<String> {
    if let Some(branch) = checkout_branch(repo) {
        return Some(branch);
    }
    let sha = git_checked(
        repo,
        &["--no-optional-locks", "rev-parse", "--short", "HEAD"],
    )?;
    let sha = sha.trim();
    (!sha.is_empty()).then(|| format!("a detached HEAD ({sha})"))
}

fn git_name_set(repo: &std::path::Path, args: &[&str]) -> Option<BTreeSet<String>> {
    let mut full = vec!["--no-optional-locks", "-c", "core.quotepath=false"];
    full.extend_from_slice(args);
    let out = git_checked(repo, &full)?;
    Some(
        out.lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

fn overlapping_uncommitted(
    repo: &std::path::Path,
    relay_changed: &BTreeSet<String>,
    relay_added: &BTreeSet<String>,
) -> (Vec<String>, Vec<String>) {
    let Some(out) = git_checked(
        repo,
        &[
            "--no-optional-locks",
            "-c",
            "core.quotepath=false",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
        ],
    ) else {
        return (Vec::new(), Vec::new());
    };
    let mut tracked = BTreeSet::new();
    let mut untracked = BTreeSet::new();
    let mut iter = out.split('\0');
    while let Some(entry) = iter.next() {
        let bytes = entry.as_bytes();
        if bytes.len() < 4 || bytes[2] != b' ' || !entry.is_char_boundary(3) {
            continue;
        }
        let xy = &entry[..2];
        let path = &entry[3..];
        if xy == "??" {
            if relay_added.contains(path) {
                untracked.insert(path.to_string());
            }
            continue;
        }
        if relay_changed.contains(path) {
            tracked.insert(path.to_string());
        }
        if matches!(bytes[0], b'R' | b'C') || matches!(bytes[1], b'R' | b'C') {
            if let Some(orig) = iter.next() {
                if relay_changed.contains(orig) {
                    tracked.insert(orig.to_string());
                }
            }
        }
    }
    (
        tracked.into_iter().map(|p| printable(&p)).collect(),
        untracked.into_iter().map(|p| printable(&p)).collect(),
    )
}

fn git_path_exists(repo: &std::path::Path, name: &str) -> Option<PathBuf> {
    let raw = git_checked(
        repo,
        &["--no-optional-locks", "rev-parse", "--git-path", name],
    )?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = repo.join(trimmed);
    path.exists().then_some(path)
}

/// Detect an unfinished git operation owned by the user in `repo`.
/// Returns `(noun, abort_cmd)` when one is in progress; a `MERGE_HEAD` pointing at a `relay/*`
/// branch tip is treated as relay's own merge and ignored.
fn unfinished_checkout_op(repo: &std::path::Path) -> Option<(&'static str, &'static str)> {
    if let Some(merge_head) = git_path_exists(repo, "MERGE_HEAD") {
        let heads: Vec<String> = std::fs::read_to_string(&merge_head)
            .ok()
            .map(|text| {
                text.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let is_relay_merge = heads.len() == 1
            && git_checked(
                repo,
                &[
                    "--no-optional-locks",
                    "for-each-ref",
                    "--format=%(objectname)",
                    "refs/heads/relay/",
                ],
            )
            .is_some_and(|out| out.lines().any(|tip| tip.trim() == heads[0]));
        if !is_relay_merge {
            return Some(("a merge", "git merge --abort"));
        }
        return None;
    }
    if git_path_exists(repo, "rebase-merge").is_some()
        || git_path_exists(repo, "rebase-apply").is_some()
    {
        return Some(("a rebase", "git rebase --abort"));
    }
    if git_path_exists(repo, "CHERRY_PICK_HEAD").is_some() {
        return Some(("a cherry-pick", "git cherry-pick --abort"));
    }
    if git_path_exists(repo, "REVERT_HEAD").is_some() {
        return Some(("a revert", "git revert --abort"));
    }
    None
}

enum MergedState {
    Oid(Option<String>),
    Bytes(Vec<u8>),
}

fn git_blob_bytes(repo: &std::path::Path, oid: &str) -> Option<Vec<u8>> {
    let out = Command::new("git")
        .current_dir(repo)
        .stdin(std::process::Stdio::null())
        .args(["--no-optional-locks", "cat-file", "blob", oid])
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

/// Run `git merge-file -p` on `(user, base, relay)` blobs in temporary files.
/// Returns `None` if `git merge-file` fails (`exit < 0`, i.e. > 127 on Unix).
fn merge_file_bytes(
    repo: &std::path::Path,
    user_oid: &str,
    base_oid: &str,
    relay_oid: &str,
) -> Option<Vec<u8>> {
    let user_bytes = git_blob_bytes(repo, user_oid)?;
    let base_bytes = git_blob_bytes(repo, base_oid)?;
    let relay_bytes = git_blob_bytes(repo, relay_oid)?;
    let dir = tempfile::tempdir().ok()?;
    let user_path = dir.path().join("user");
    let base_path = dir.path().join("base");
    let relay_path = dir.path().join("relay");
    std::fs::write(&user_path, &user_bytes).ok()?;
    std::fs::write(&base_path, &base_bytes).ok()?;
    std::fs::write(&relay_path, &relay_bytes).ok()?;
    let out = Command::new("git")
        .current_dir(repo)
        .stdin(std::process::Stdio::null())
        .args(["merge-file", "-p"])
        .arg(&user_path)
        .arg(&base_path)
        .arg(&relay_path)
        .output()
        .ok()?;
    match out.status.code() {
        Some(code) if (0..=127).contains(&code) => Some(out.stdout),
        _ => None,
    }
}

fn diff_added_lines(repo: &std::path::Path, from: &str, to: &str, path: &str) -> Vec<Vec<u8>> {
    let Ok(out) = Command::new("git")
        .current_dir(repo)
        .stdin(std::process::Stdio::null())
        .args([
            "--no-optional-locks",
            "-c",
            "core.quotepath=false",
            "--literal-pathspecs",
            "diff",
            "--no-renames",
            "-U0",
            from,
            to,
            "--",
            path,
        ])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let mut in_hunk = false;
    let mut added = Vec::new();
    for line in out.stdout.split(|&b| b == b'\n') {
        if line.starts_with(b"@@ ") {
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            continue;
        }
        if let Some(rest) = line.strip_prefix(b"+") {
            added.push(rest.to_vec());
        }
    }
    added
}

fn blob_lines(bytes: &[u8]) -> std::collections::HashSet<&[u8]> {
    if bytes.is_empty() {
        return std::collections::HashSet::new();
    }
    bytes
        .strip_suffix(b"\n")
        .unwrap_or(bytes)
        .split(|&b| b == b'\n')
        .collect()
}

/// Caution and compare line when the user's branch no longer contains `origin_base` and merging
/// `target_ref` into it would bring back or delete at least one path changed between the
/// merge-base and `origin_base`.
fn origin_base_gone_caution(
    repo: &std::path::Path,
    started_on: Option<&str>,
    origin_base: &str,
    relay_branch: &str,
    target_ref: &str,
) -> Option<(String, String)> {
    let branch = match started_on.filter(|b| relay_resume::branch_exists(repo, b)) {
        Some(b) => b.to_string(),
        None => checkout_branch(repo).filter(|b| !b.starts_with("relay/"))?,
    };
    let branch_ref = format!("refs/heads/{branch}");
    if git_checked(
        repo,
        &[
            "--no-optional-locks",
            "merge-base",
            "--is-ancestor",
            origin_base,
            &branch_ref,
        ],
    )
    .is_some()
    {
        return None;
    }
    let mb = git_checked(
        repo,
        &[
            "--no-optional-locks",
            "merge-base",
            &branch_ref,
            origin_base,
        ],
    )?;
    let mb = mb.trim();
    if mb.is_empty() {
        return None;
    }
    let merge_m = git_checked(
        repo,
        &["--no-optional-locks", "merge-base", &branch_ref, target_ref],
    )?;
    let merge_m = merge_m.trim();
    if merge_m.is_empty() {
        return None;
    }
    let diff_out = git_checked(
        repo,
        &[
            "--no-optional-locks",
            "-c",
            "core.quotepath=false",
            "diff",
            "--no-renames",
            "--name-only",
            "-z",
            mb,
            origin_base,
        ],
    )?;
    let mut brings_back: Vec<String> = Vec::new();
    let mut deletes: Vec<String> = Vec::new();
    for path in diff_out.split('\0').filter(|p| !p.is_empty()) {
        let Some(origin_state) = relay_resume::path_oid_state(repo, origin_base, path) else {
            continue;
        };
        let Some(user_state) = relay_resume::path_oid_state(repo, &branch_ref, path) else {
            continue;
        };
        if user_state == origin_state {
            continue;
        }
        let Some(relay_state) = relay_resume::path_oid_state(repo, target_ref, path) else {
            continue;
        };
        let Some(m_state) = relay_resume::path_oid_state(repo, merge_m, path) else {
            continue;
        };
        let result = if relay_state == m_state {
            MergedState::Oid(user_state.clone())
        } else if user_state == m_state {
            MergedState::Oid(relay_state.clone())
        } else if let (Some(u), Some(m), Some(r)) = (
            user_state.as_deref(),
            m_state.as_deref(),
            relay_state.as_deref(),
        ) {
            match merge_file_bytes(repo, u, m, r) {
                Some(bytes) => MergedState::Bytes(bytes),
                None => MergedState::Oid(relay_state.clone()),
            }
        } else {
            MergedState::Oid(relay_state.clone())
        };
        match result {
            MergedState::Oid(ref res_oid) if res_oid == &user_state => continue,
            MergedState::Bytes(ref res_bytes) => {
                let user_bytes = user_state.as_deref().and_then(|u| git_blob_bytes(repo, u));
                if user_bytes.as_ref() == Some(res_bytes) {
                    continue;
                }
                let o_added = diff_added_lines(repo, mb, origin_base, path);
                let res_lines = blob_lines(res_bytes);
                let user_lines = user_bytes.as_deref().map(blob_lines).unwrap_or_default();
                if o_added
                    .iter()
                    .any(|l| res_lines.contains(l.as_slice()) && !user_lines.contains(l.as_slice()))
                {
                    brings_back.push(printable(path));
                }
            }
            MergedState::Oid(None) if user_state.is_some() => {
                deletes.push(printable(path));
            }
            MergedState::Oid(_) => {
                brings_back.push(printable(path));
            }
        }
    }
    if brings_back.is_empty() && deletes.is_empty() {
        return None;
    }
    brings_back.sort();
    deletes.sort();
    let mut parts = Vec::new();
    if !brings_back.is_empty() {
        parts.push(format!("merging brings it back: {}", some_of(&brings_back)));
    }
    if !deletes.is_empty() {
        parts.push(format!("merging deletes: {}", some_of(&deletes)));
    }
    let short: String = origin_base.chars().take(7).collect();
    let shown_branch = printable(&branch);
    let caution = format!(
        "{shown_branch} no longer contains {short}, the commit relay started from (amended, rebased or reset); {}",
        parts.join("; ")
    );
    let compare = format!("Compare with {shown_branch}:  git diff {shown_branch}..{relay_branch}");
    Some((caution, compare))
}

/// Read-only notes after the merge lines about what is in the user's checkout right now.
fn note_merge_target<W: Write>(
    w: &mut W,
    wt: &Worktree,
    started_on: Option<&str>,
    normalized: Option<&str>,
    went_back: Option<&str>,
    run_id: Option<&str>,
    bring_in_failed: bool,
) {
    if wt.bare {
        return;
    }
    let unfinished = unfinished_checkout_op(&wt.repo);
    let started_exists = started_on.is_some_and(|s| relay_resume::branch_exists(&wt.repo, s));
    let mut switched = false;
    let mut advised = false;
    if let Some(started) = started_on {
        if let Some(now) = head_label(&wt.repo) {
            if now != started {
                switched = true;
                if started_exists {
                    let range = format!("HEAD..refs/heads/{started}");
                    let extra = git_checked(
                        &wt.repo,
                        &["--no-optional-locks", "rev-list", "--count", &range],
                    )
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .filter(|&n| n > 0)
                    .map(|n| {
                        format!(
                            " (merging into {} would also bring in {n} commit(s) of {})",
                            printable(&now),
                            printable(started)
                        )
                    })
                    .unwrap_or_default();
                    let _ = writeln!(
                        w,
                        "note: your checkout is on {} now; the relay started from {}. Switch back before you merge: git switch {}{extra}",
                        printable(&now),
                        printable(started),
                        printable(started)
                    );
                } else {
                    let _ = writeln!(
                        w,
                        "note: your checkout is on {} now; the relay started from {}",
                        printable(&now),
                        printable(started)
                    );
                }
            }
        }
    }
    let from = normalized
        .filter(|_| wt.start == wt.base)
        .unwrap_or(&wt.base);
    let target = went_back.unwrap_or(&wt.branch);
    if let Some(started) = started_on {
        let branch_ref = format!("refs/heads/{started}");
        let range = format!("{target}..{branch_ref}");
        if let Some(count_out) = git_checked(
            &wt.repo,
            &["--no-optional-locks", "rev-list", "--count", &range],
        ) {
            if let Ok(n) = count_out.trim().parse::<u64>() {
                if n > 0 {
                    if bring_in_failed {
                        advised = true;
                        let _ = writeln!(
                            w,
                            "note: {} has {n} new commit(s) that relay could not bring in; merge by hand",
                            printable(started)
                        );
                    } else {
                        let mb = git_checked(
                            &wt.repo,
                            &["--no-optional-locks", "merge-base", target, &branch_ref],
                        )
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                        if let Some(mb) = mb {
                            if let (Some(relay_side), Some(started_side)) = (
                                git_name_set(
                                    &wt.repo,
                                    &["diff", "--no-renames", "--name-only", &mb, target],
                                ),
                                git_name_set(
                                    &wt.repo,
                                    &["diff", "--no-renames", "--name-only", &mb, &branch_ref],
                                ),
                            ) {
                                let both: Vec<String> = started_side
                                    .intersection(&relay_side)
                                    .map(|p| printable(p))
                                    .collect();
                                if both.is_empty() {
                                    let _ = writeln!(
                                        w,
                                        "note: {} has {n} new commit(s) since the relay started",
                                        printable(started)
                                    );
                                } else {
                                    advised = true;
                                    let advice = if unfinished.is_some() || switched {
                                        String::new()
                                    } else {
                                        match run_id {
                                            Some(id) => format!(
                                                ". If it does: git merge --abort, then: pipishrimp relay --resume {id} \"keep both changes\""
                                            ),
                                            None => String::new(),
                                        }
                                    };
                                    let _ = writeln!(
                                        w,
                                        "note: {} has {n} new commit(s) since the relay started; it also changed {}, so the merge may conflict{advice}",
                                        printable(started),
                                        some_of(&both)
                                    );
                                }
                            }
                        } else {
                            let _ = writeln!(
                                w,
                                "note: {} has {n} new commit(s) since the relay started",
                                printable(started)
                            );
                        }
                    }
                }
            }
        }
    }
    let Some(relay_changed) = git_name_set(
        &wt.repo,
        &["diff", "--no-renames", "--name-only", from, target],
    ) else {
        return;
    };
    let Some(relay_added) = git_name_set(
        &wt.repo,
        &[
            "diff",
            "--no-renames",
            "--name-only",
            "--diff-filter=A",
            from,
            target,
        ],
    ) else {
        return;
    };
    let (tracked, untracked) = overlapping_uncommitted(&wt.repo, &relay_changed, &relay_added);
    if !tracked.is_empty() {
        let _ = writeln!(
            w,
            "note: your checkout has uncommitted changes in {}; git merge will refuse until they are committed or stashed",
            some_of(&tracked)
        );
    }
    if !untracked.is_empty() {
        let _ = writeln!(
            w,
            "note: untracked files in your checkout are in the way: {}; git merge will refuse until they are moved",
            some_of(&untracked)
        );
    }
    // The user's branch may move after this ending; git's own message then says to edit by hand.
    if let Some((what, abort_cmd)) = unfinished {
        let _ = writeln!(
            w,
            "note: {what} of your own is not finished in your checkout; finish it before you merge relay's work ({abort_cmd} would throw it away)"
        );
    } else if let (false, false, false, true, Some(id)) =
        (advised, switched, bring_in_failed, started_exists, run_id)
    {
        let _ = writeln!(
            w,
            "If the merge conflicts:  git merge --abort, then: pipishrimp relay --resume {id} \"keep both changes\""
        );
    }
}

fn only_new_commits_caution(branch: &str) -> String {
    format!(
        "no file changed since you asked for more; only the new commits of {} came in",
        printable(branch)
    )
}

fn build_brought_in_note(
    wt: &Worktree,
    brought_in: Option<&relay_resume::BroughtIn>,
    open_conflicts: &[relay_resume::OpenConflict],
) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut marked_now: Vec<String> = Vec::new();
    let mut check_too: Vec<String> = Vec::new();

    if let Some(b) = brought_in {
        lines.push(format!(
            "The relay merged {} new commit(s) of {} into this branch before you started.",
            b.commits,
            printable(&b.branch)
        ));
        if !b.undone.is_empty() {
            let shown: Vec<String> = b.undone.iter().map(|p| printable(p)).collect();
            lines.push(format!(
                "{} has undone the earlier work in: {}. This round starts without it; put back what is still wanted.",
                printable(&b.branch),
                some_of(&shown)
            ));
        }
    }
    for c in open_conflicts {
        let updated = if c.kind == relay_resume::ConflictKind::BothRenamed {
            match relay_resume::refresh_both_renamed(&wt.path, "HEAD", c) {
                Some(u) => u,
                None => continue,
            }
        } else if !relay_resume::conflict_still_open(&wt.path, "HEAD", c) {
            continue;
        } else {
            c.clone()
        };
        let path = printable(&updated.path);
        let branch = printable(&updated.branch);
        match updated.kind {
            relay_resume::ConflictKind::Markers => marked_now.push(path),
            relay_resume::ConflictKind::BothChanged => check_too.push(format!(
                "{path} (relay's version is in place; {branch} also changed it)"
            )),
            relay_resume::ConflictKind::DeletedThere => check_too.push(format!(
                "{path} ({branch} deleted it; relay's version is in place)"
            )),
            relay_resume::ConflictKind::DeletedHere => check_too.push(format!(
                "{path} (relay had deleted it; {branch}'s version is in place)"
            )),
            relay_resume::ConflictKind::Unplaced => check_too.push(format!(
                "{path} (new on one side; git could not decide where it belongs, keep it and check the place)"
            )),
            relay_resume::ConflictKind::BothRenamed if updated.names.len() == 2 => {
                check_too.push(format!(
                    "{path} (renamed on both sides: {} here, {} on {branch}; keep one of the two and remove the other)",
                    printable(&updated.names[0]),
                    printable(&updated.names[1]),
                ))
            }
            relay_resume::ConflictKind::BothRenamed => {}
        }
    }
    if !marked_now.is_empty() {
        let lead = if brought_in.is_some() {
            "They conflict in"
        } else {
            "Conflict markers are still in"
        };
        lines.push(format!(
            "{lead}: {}. Resolve every conflict block (<<<<<<<, =======, >>>>>>>) in these files so that both changes stay, and remove the markers.",
            marked_now.join(", ")
        ));
    }
    if !check_too.is_empty() {
        lines.push(format!(
            "Check these too, git could not merge them: {}.",
            check_too.join(", ")
        ));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn build_conflict_cautions(
    repo: &std::path::Path,
    rev: &str,
    open_conflicts: &[relay_resume::OpenConflict],
    remaining: &[relay_resume::OpenConflict],
    resume_cmd_id: Option<&str>,
) -> Vec<String> {
    let mut marked: Vec<String> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for c in open_conflicts {
        let updated = remaining
            .iter()
            .find(|r| r.path == c.path && r.kind == c.kind);
        let still_open = updated.is_some();
        let c = updated.unwrap_or(c);
        let path = printable(&c.path);
        let branch = printable(&c.branch);
        match c.kind {
            relay_resume::ConflictKind::Markers if still_open => marked.push(path),
            relay_resume::ConflictKind::BothChanged if still_open => out.push(format!(
                "{branch} also changed {path}, but relay's version replaces it: compare them before merging"
            )),
            relay_resume::ConflictKind::DeletedThere if still_open => out.push(format!(
                "{branch} deleted {path}, but it is back with relay's version"
            )),
            relay_resume::ConflictKind::DeletedHere if still_open => out.push(format!(
                "relay had deleted {path}, but {branch}'s version is in place"
            )),
            relay_resume::ConflictKind::Unplaced if still_open => out.push(format!(
                "git could not decide where {path} belongs: check the place"
            )),
            relay_resume::ConflictKind::Unplaced
                if relay_resume::new_file_missing(repo, rev, c)
                    && !relay_resume::settled_with_branch(repo, rev, c) =>
            {
                out.push(format!(
                    "the new file {path} of {branch} is not on the relay branch"
                ));
            }
            relay_resume::ConflictKind::BothRenamed if still_open && c.names.len() == 2 => {
                if relay_resume::both_renamed_missing(repo, rev, c) {
                    out.push(format!(
                        "{path} ({} here, {} on {branch}) is not on the relay branch any more",
                        printable(&c.names[0]),
                        printable(&c.names[1]),
                    ));
                } else {
                    out.push(format!(
                        "{path} has two names now, {} and {}: keep one",
                        printable(&c.names[0]),
                        printable(&c.names[1]),
                    ));
                }
            }
            _ => {}
        }
    }
    if !marked.is_empty() {
        let files = some_of(&marked);
        let msg = match resume_cmd_id {
            Some(id) => format!(
                "conflict markers are still in {files}: pipishrimp relay --resume {id} \"resolve the conflict markers that are left\""
            ),
            None => format!("conflict markers are still in {files}"),
        };
        out.insert(0, msg);
    }
    out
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

/// When the check had already passed, for a pass that shows nothing.
fn passed_before(on_base: bool) -> &'static str {
    if on_base {
        "before any agent ran"
    } else {
        "on the carried-over work, before this run's agents"
    }
}

/// What a stage line says after the agent's name: the review it follows, the repair it is.
fn stage_note(after_review: Option<usize>, repair: Option<(usize, usize)>) -> String {
    let mut note = after_review.map_or_else(String::new, |n| format!(" (after review {n})"));
    if let Some((round, max)) = repair {
        note.push_str(&format!(" (repair {round}/{max})"));
    }
    note
}

fn note_after_review(info: &mut serde_json::Value, after_review: Option<usize>) {
    if let (Some(n), Some(obj)) = (after_review, info.as_object_mut()) {
        obj.insert("after_review".to_string(), json!(n));
    }
}

fn note_needs_sign_in(info: &mut serde_json::Value, signed_out: bool, agent: &str) {
    if let (true, Some(obj)) = (signed_out, info.as_object_mut()) {
        obj.insert("needs_sign_in".to_string(), json!(true));
        if agent == "codex" && crate::relay_defaults::codex_api_key_set() {
            obj.insert("codex_api_key".to_string(), json!(true));
        }
    }
}

fn note_could_not_work(info: &mut serde_json::Value, could_not_work: bool) {
    if let (true, Some(obj)) = (could_not_work, info.as_object_mut()) {
        obj.insert("could_not_work".to_string(), json!(true));
    }
}

/// Keep `finished: false` and `accepted: null` so relay-log, relay-status and relay-clean
/// recognize the stopped run as interrupted once this process exits.
fn finish_interrupted<W: Write>(
    w: &mut W,
    wt: &Worktree,
    log: &mut Option<RunLog>,
    code: i32,
    passed: Option<&str>,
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
    if let Some(commit) = passed {
        let short = git(&wt.repo, &["rev-parse", "--short", commit]);
        let short = short.trim();
        let _ = writeln!(
            w,
            "The check had already passed on {short}; to take that work: git merge --no-edit {short}"
        );
    }
    note_log(w, log);
    note_continue(w, log);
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
    let reason = printable(reason);
    let (base, branch, work) = (&wt.base, &wt.branch, wt.path.display());
    let next = if log.as_ref().and_then(|l| l.id()).is_some() {
        "Once the host is usable again, use the Continue command below or check the branch directly."
    } else {
        "Once the host is usable again, re-run `pipishrimp relay` or check the branch directly."
    };
    let _ = writeln!(
        w,
        "\nAcceptance check could not run on {}: {reason}\n\
         This is not treated as the agent's fault and the chain was not used up.\n\
         Branch and worktree were kept: {branch} ({work})\n\
         Review:  git diff {base}..{branch}\n\
         {next}",
        host.raw
    );
    note_log(w, log);
    note_continue(w, log);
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

/// Ends every agent prompt: linked worktrees have one stash list between them.
const STASH_NOTE: &str = "This worktree shares `git stash` with other worktrees, so do not use it; to compare with older code use `git show <commit>:<path>`.";
const ALONE_NOTE: &str = "You work alone: nobody can answer questions or approve commands. Work only in the current directory; do not commit unless the task asks for it.";
const UNCHECKED_NOTE: &str = "Where the project has tests, add or change one that fails without your change, run the related tests, and end by saying what you ran and what it printed.";

fn uncommitted_summary(repo: &std::path::Path) -> String {
    let paths: Vec<String> = git_checked(
        repo,
        &[
            "--no-optional-locks",
            "-c",
            "core.quotepath=false",
            "status",
            "--porcelain",
        ],
    )
    .unwrap_or_default()
    .lines()
    .map(|l| printable(status_path(l)))
    .filter(|p| !p.is_empty())
    .collect();
    let shown: Vec<&str> = paths.iter().take(5).map(String::as_str).collect();
    let more = match paths.len().saturating_sub(5) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    format!("{}{more}", shown.join(", "))
}

fn branch_diff_files(wt: &Worktree, normalized: Option<&str>) -> Vec<String> {
    match normalized {
        Some(own) if wt.start == wt.base => git(
            &wt.path,
            &[
                "-c",
                "core.quotepath=false",
                "diff",
                "--name-only",
                own,
                "HEAD",
            ],
        )
        .lines()
        .map(str::to_string)
        .collect(),
        _ => wt.changed_files(),
    }
}

fn branch_unchanged(wt: &Worktree, normalized: Option<&str>, went_back: Option<&str>) -> bool {
    if let Some(to) = went_back {
        let from = normalized
            .filter(|_| wt.start == wt.base)
            .unwrap_or(&wt.base);
        git(&wt.repo, &["diff", "--name-only", from, to])
            .trim()
            .is_empty()
    } else {
        branch_diff_files(wt, normalized).is_empty()
    }
}

fn branch_diff_from_start_empty(wt: &Worktree, from: Option<&str>) -> bool {
    let from = from.unwrap_or(&wt.start);
    git(
        &wt.path,
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "--name-only",
            from,
            "HEAD",
        ],
    )
    .trim()
    .is_empty()
}

/// `(sha, subject)` of the repository's stash entries.
fn stash_entries(dir: &std::path::Path) -> Vec<(String, String)> {
    git(dir, &["stash", "list", "--format=%H%x00%gs"])
        .lines()
        .filter_map(|l| l.split_once('\0'))
        .map(|(sha, subject)| (sha.to_string(), subject.to_string()))
        .collect()
}

/// Made in the worktree of a relay: an agent's own entry, which it or the next agent may take
/// back. (Git 2.34 and older name only the last part of `relay/<run>`.)
fn stashed_in_a_relay(subject: &str) -> bool {
    let Some(rest) = subject
        .strip_prefix("WIP on ")
        .or_else(|| subject.strip_prefix("On "))
    else {
        return false;
    };
    let branch = rest.split(':').next().unwrap_or_default();
    let run = branch.strip_prefix("relay/").unwrap_or(branch);
    let parts: Vec<&str> = run.split('-').collect();
    // `<seconds since 1970>-<pid>-<count>`: the user's own branch can be named `2026-12-24`.
    parts.len() == 3
        && parts[0].len() >= 10
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Put back the user's stash entries missing since `before`, oldest first so the order stays.
fn restore_missing_stash(dir: &std::path::Path, before: &[(String, String)]) -> Vec<String> {
    if before.is_empty() {
        return Vec::new();
    }
    let after = stash_entries(dir);
    let mut restored = Vec::new();
    for (sha, subject) in before.iter().rev() {
        if stashed_in_a_relay(subject) || after.iter().any(|(cur, _)| cur == sha) {
            continue;
        }
        if git_checked(dir, &["stash", "store", "-m", subject, sha]).is_some() {
            restored.push(subject.clone());
        }
    }
    restored
}

fn note_restored_stash<W: Write>(
    w: &mut W,
    dir: &std::path::Path,
    before: &[(String, String)],
    who: &str,
    after_agent: bool,
) {
    // The user may have taken it in the meantime: relay cannot tell.
    let tail = if after_agent {
        " (what it held may be in the work; if you took it yourself, drop it again)"
    } else {
        " (if you took it yourself, drop it again)"
    };
    for subject in restore_missing_stash(dir, before) {
        let _ = writeln!(
            w,
            "note: an entry of your git stash disappeared while {who} ran; it was put back: {}{tail}",
            printable(&subject)
        );
    }
}

/// After a local acceptance command: if it left HEAD detached or on another branch, check the
/// relay branch out again before restoring files.
fn ensure_on_relay_branch<W: Write>(w: &mut W, wt: &Worktree) {
    if !wt.path.join(".git").exists() {
        return;
    }
    let head = git(&wt.path, &["rev-parse", "--abbrev-ref", "HEAD"])
        .trim()
        .to_string();
    if !head.is_empty() && head != wt.branch {
        git(&wt.path, &["checkout", "-f", "-q", &wt.branch]);
        let _ = writeln!(
            w,
            "note: the acceptance command left the worktree on another commit; relay went back to its branch"
        );
    }
}

/// Pass `--add-dir <worktree root>` to `codex` when it runs inside a subfolder of the worktree,
/// so its `workspace-write` sandbox can edit files elsewhere in the worktree too.
pub(crate) fn codex_add_worktree_dir(
    command: &mut Command,
    binary: &str,
    work_dir: &std::path::Path,
    worktree_root: &std::path::Path,
) {
    if binary == "codex" && work_dir != worktree_root {
        command.arg("--add-dir").arg(worktree_root);
    }
}

/// Picks the working directory in the worktree before each agent and check, falling back to the
/// worktree root when the starting subdirectory is missing (printing the note once per change).
struct WorkDirChoice<'a> {
    root: &'a std::path::Path,
    prefix: &'a str,
    using_root: bool,
}

impl<'a> WorkDirChoice<'a> {
    fn new(root: &'a std::path::Path, prefix: &'a str, already_at_root: bool) -> Self {
        Self {
            root,
            prefix,
            using_root: already_at_root,
        }
    }

    fn choose<W: Write>(&mut self, w: &mut W) -> PathBuf {
        if self.prefix.is_empty() {
            return self.root.to_path_buf();
        }
        let sub = self.root.join(self.prefix);
        if sub.is_dir() {
            self.using_root = false;
            sub
        } else {
            if !self.using_root {
                self.using_root = true;
                let _ = writeln!(
                    w,
                    "note: {} does not exist in the worktree; running at the top of the worktree instead",
                    self.prefix
                );
            }
            self.root.to_path_buf()
        }
    }
}

/// Entries made since `before` while on `branch`: what the agent stashed. Never touched.
/// Git 2.34 and older name only the last part of the branch (`WIP on <n>:` for `relay/<n>`).
fn stashed_since(dir: &std::path::Path, before: &[(String, String)], branch: &str) -> Vec<String> {
    let short = branch.rsplit('/').next().unwrap_or(branch);
    let made_on = |subject: &str| {
        subject
            .strip_prefix("WIP on ")
            .or_else(|| subject.strip_prefix("On "))
            .and_then(|rest| rest.split_once(':'))
            .is_some_and(|(name, _)| name == branch || name == short)
    };
    stash_entries(dir)
        .into_iter()
        .filter(|(sha, subject)| made_on(subject) && !before.iter().any(|(old, _)| old == sha))
        .map(|(sha, _)| sha)
        .collect()
}

/// Submodules (gitlinks) whose directory has no checkout: git sees nothing written there.
fn absent_submodules(dir: &std::path::Path) -> Vec<String> {
    git(dir, &["ls-files", "-s", "-z"])
        .split('\0')
        .filter(|entry| entry.starts_with("160000 "))
        .filter_map(|entry| entry.split_once('\t'))
        .map(|(_, path)| path.to_string())
        .filter(|path| !dir.join(path).join(".git").exists())
        .collect()
}

fn has_entries(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some())
}

/// The run directory's note that the check waits for another relay's: `relay-status` shows it.
/// Removed when the check starts, and on drop however the call ends.
struct LockWait {
    dir: Option<std::path::PathBuf>,
    since: Option<Instant>,
    waited: Duration,
}

impl LockWait {
    fn new(log: &Option<RunLog>) -> Self {
        Self {
            dir: log.as_ref().map(|l| l.dir().to_path_buf()),
            since: None,
            waited: Duration::ZERO,
        }
    }

    fn begin(&mut self, host: &str) {
        // Again after a dropped connection: the wait goes on.
        if self.since.is_some() {
            return;
        }
        self.since = Some(Instant::now());
        if let Some(dir) = &self.dir {
            let note = json!({ "host": host, "since": default_now_secs() });
            let _ = std::fs::write(dir.join("lockwait.json"), note.to_string());
        }
    }

    fn end(&mut self) {
        let Some(since) = self.since.take() else {
            return;
        };
        self.waited += since.elapsed();
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_file(dir.join("lockwait.json"));
            // `relay-status` counts "checking ... for" from this file's time.
            if let Ok(file) = std::fs::File::options()
                .write(true)
                .open(dir.join("checking.json"))
            {
                let _ = file.set_modified(std::time::SystemTime::now());
            }
        }
    }
}

impl Drop for LockWait {
    fn drop(&mut self) {
        self.end();
    }
}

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

/// `pipishrimp relay --resume <RUN>`. Returns 0 when accepted, 1 when not, 2 when refused or
/// could not start.
pub fn run_resume<W: Write>(w: &mut W, path_var: &OsStr, req: &ResumeOptions) -> i32 {
    let stop = StopFlag::new();
    run_resume_with_stop(w, path_var, req, &stop)
}

/// Like [`run_resume`], stopping cleanly when `stop` is requested.
pub fn run_resume_with_stop<W: Write>(
    w: &mut W,
    path_var: &OsStr,
    req: &ResumeOptions,
    stop: &StopFlag,
) -> i32 {
    run_resume_inner(w, path_var, req, stop, &WaitClock::default())
}

/// Task text a follow-up run will record, for the start lock and same-task guard.
pub fn followup_guard_task(
    root: &std::path::Path,
    cwd: &std::path::Path,
    run_ref: &str,
    followup: &str,
) -> Option<String> {
    relay_resume::followup_guard_task(root, cwd, run_ref, followup)
}

fn run_resume_inner<W: Write>(
    w: &mut W,
    path_var: &OsStr,
    req: &ResumeOptions,
    stop: &StopFlag,
    clock: &WaitClock<'_>,
) -> i32 {
    let (mut opts, plan) = match relay_resume::prepare(req, clock) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = writeln!(w, "relay: {e}");
            return 2;
        }
    };
    if stop.exit_code().is_none()
        && req.chain.is_none()
        && opts.chain_from.as_deref() == Some("picked")
    {
        let now = (clock.now_secs)();
        if let Some(note) = crate::relay_defaults::reorder_resumed_chain(
            &mut opts.chain,
            path_var,
            opts.log_root.as_deref(),
            now,
        ) {
            opts.agy_note = Some(note);
        }
    }
    run_inner_with_resume(w, path_var, &opts, stop, clock, Some(plan))
}

struct ExhaustedAgent {
    chain_index: Option<usize>,
    resets_at: Option<i64>,
    message: Option<String>,
}

fn exhausted_json(exhausted: &HashMap<String, ExhaustedAgent>) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for (binary, ex) in exhausted {
        map.insert(binary.clone(), json!(ex.resets_at));
    }
    serde_json::Value::Object(map)
}

fn is_usable_now(
    binary: &str,
    model: Option<&str>,
    exhausted: &HashMap<String, ExhaustedAgent>,
    clock: &WaitClock<'_>,
    now: i64,
) -> bool {
    exhausted
        .iter()
        .filter(|(key, _)| limit_blocks(key, binary, model))
        .all(|(_, ex)| {
            ex.resets_at
                .is_some_and(|t| now >= t.saturating_add(clock.margin.as_secs() as i64))
        })
}

struct PreviousRun {
    name: String,
    outcome: Outcome,
    /// Ended without a final answer, with an error result, or out of usage.
    no_claim: bool,
    out_of_usage: bool,
    accept_passed: bool,
    /// The stage line's words, when the stage did not finish normally.
    how: Option<String>,
    /// The paths that stage changed, listed; `None` when not known.
    changed: Option<String>,
    /// Why the stage's agent could not work, as `failure_reason` gave it. The run record keeps it
    /// under the same name, so a resumed run hands on the same words.
    error_text: Option<String>,
    /// False when the stage changed no file and was out of usage or needed a sign-in.
    worked: bool,
}

fn could_not_work_label(chain: &[(&Found, Option<String>)], idx: usize, binary: &str) -> String {
    let distinct: BTreeSet<Option<&str>> = chain
        .iter()
        .filter(|(f, _)| f.agent.binary == binary)
        .map(|(_, m)| m.as_deref())
        .collect();
    if distinct.len() > 1 {
        if let Some(model) = chain.get(idx).and_then(|(_, m)| m.as_deref()) {
            return format!("{binary}:{model}");
        }
    }
    binary.to_string()
}

fn join_and(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [first, last] => format!("{first} and {last}"),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

fn next_picked_agent<'a>(
    found: &'a [Found],
    path_var: &OsStr,
    opts: &RelayOptions,
    chain: &[(&Found, Option<String>)],
    exhausted: &HashMap<String, ExhaustedAgent>,
    clock: &WaitClock<'_>,
) -> Option<(&'a Found, Option<String>, String)> {
    let tried: Vec<&str> = chain.iter().map(|(f, _)| f.agent.binary).collect();
    let now = (clock.now_secs)();
    let next = crate::relay_defaults::next_agent(
        path_var,
        opts.log_root.as_deref(),
        &opts.repo,
        &tried,
        |spec| {
            let (bin, model) = match spec.split_once(':') {
                Some((n, m)) => (n.trim(), Some(m.trim()).filter(|m| !m.is_empty())),
                None => (spec.trim(), None),
            };
            !is_usable_now(bin, model, exhausted, clock, now)
        },
        now,
    )?;
    let (f, model) = resolve_chain(std::slice::from_ref(&next.spec), found)
        .ok()?
        .into_iter()
        .next()?;
    Some((f, model, next.spec))
}

fn run_inner<W: Write>(
    w: &mut W,
    path_var: &OsStr,
    opts: &RelayOptions,
    stop: &StopFlag,
    clock: &WaitClock<'_>,
) -> i32 {
    run_inner_with_resume(w, path_var, opts, stop, clock, None)
}

fn run_inner_with_resume<W: Write>(
    w: &mut W,
    path_var: &OsStr,
    opts: &RelayOptions,
    stop: &StopFlag,
    clock: &WaitClock<'_>,
    resume: Option<relay_resume::ResumePlan>,
) -> i32 {
    if opts.task.trim().is_empty() {
        let _ = writeln!(
            w,
            "relay: the task is empty (give a prompt, or `-` with the task on stdin)"
        );
        return 2;
    }
    if opts.unchecked {
        if opts.review.is_some() {
            let _ = writeln!(
                w,
                "relay: --review needs --accept '<command>' (a review follows a passed check)"
            );
            return 2;
        }
        if opts.accept_host.is_some() {
            let _ = writeln!(
                w,
                "relay: --accept-host needs --accept '<command>' (the command to run on that host)"
            );
            return 2;
        }
    } else if opts.accept.trim().is_empty() {
        let _ = writeln!(
            w,
            "relay: the acceptance command is empty (it would pass for any work)"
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
    if opts.review_rounds > MAX_REVIEW_ROUNDS {
        let _ = writeln!(
            w,
            "relay: --review-rounds must be between 0 and {MAX_REVIEW_ROUNDS}"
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
    let mut chain = match resolve_chain(&opts.chain, &found) {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(w, "relay: {e}");
            return 2;
        }
    };
    let mut chain_specs = opts.chain.clone();
    let picked_chain = opts.chain_from.as_deref() == Some("picked");
    let mut reviews = match &opts.review {
        Some(spec) => match resolve_chain(std::slice::from_ref(spec), &found) {
            Ok(mut one) => one
                .pop()
                .map(|(f, model)| relay_review::Reviews::new(f, model)),
            Err(e) => {
                let _ = writeln!(w, "relay: --review: {e}");
                return 2;
            }
        },
        None => None,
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
                    "relay: acceptance host {} is not usable: {}",
                    host.raw,
                    printable(&reason)
                );
                return 1;
            }
        }
    }
    let carry = if let Some(plan) = &resume {
        match relay_resume::carry_over_commit(plan) {
            Ok(c) => Some(c),
            Err(e) => {
                let _ = writeln!(w, "relay: {e}");
                return 2;
            }
        }
    } else {
        None
    };
    let wt_result = match (&resume, &carry) {
        (Some(plan), Some(c)) => Worktree::create_from_with_cancel(
            &plan.repo_dir,
            &c.start_commit,
            &plan.original_base,
            Some(stop.as_cancel()),
        ),
        _ => Worktree::create_with_cancel(&opts.repo, Some(stop.as_cancel())),
    };
    let mut wt = match wt_result {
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
    let mut started_on: Option<String> = match &resume {
        Some(plan) => plan.started_on.clone(),
        None if !wt.bare => checkout_branch(&wt.repo),
        None => None,
    };
    let origin_base: String = match &resume {
        Some(plan) => plan
            .origin_base
            .clone()
            .unwrap_or_else(|| plan.original_base.clone()),
        None => wt.base.clone(),
    };
    let prior_open_conflicts: Vec<relay_resume::OpenConflict> = resume
        .as_ref()
        .map(|p| p.prior_open_conflicts.clone())
        .unwrap_or_default();
    let mut bring_in_note: Option<String> = None;
    let mut brought_in: Option<relay_resume::BroughtIn> = None;
    let mut bring_in_failed = false;
    if let (Some(plan), Some(c)) = (&resume, &carry) {
        // Only for a text given now: a plain resume of an open follow-up goes on where it was.
        if plan.is_followup && plan.followup_from.is_none() && !wt.bare {
            let is_ancestor = |anc: &str, desc: &str| {
                git_checked(
                    &wt.repo,
                    &[
                        "--no-optional-locks",
                        "merge-base",
                        "--is-ancestor",
                        anc,
                        desc,
                    ],
                )
                .is_some()
            };
            let has_merge_base = |a: &str, b: &str| {
                git_checked(&wt.repo, &["--no-optional-locks", "merge-base", a, b])
                    .is_some_and(|s| !s.trim().is_empty())
            };
            let now_branch = checkout_branch(&wt.repo);
            let started_has_old_tip = started_on.as_deref().is_some_and(|s| {
                relay_resume::branch_exists(&wt.repo, s)
                    && is_ancestor(&plan.old_tip, &format!("refs/heads/{s}"))
            });
            let moved_to = now_branch
                .as_deref()
                .filter(|b| {
                    !b.starts_with("relay/")
                        && started_on.as_deref() != Some(*b)
                        && !started_has_old_tip
                        && is_ancestor(&plan.old_tip, &format!("refs/heads/{b}"))
                })
                .map(str::to_string);
            let existing_branch = started_on
                .as_deref()
                .filter(|b| relay_resume::branch_exists(&wt.repo, b))
                .map(str::to_string);
            let res = if let Some(branch) = moved_to {
                started_on = Some(branch.clone());
                Some(relay_resume::bring_in_branch_from(
                    &wt.path,
                    &c.start_commit,
                    &branch,
                    Some(origin_base.as_str()),
                ))
            } else if let Some(branch) = existing_branch {
                Some(relay_resume::bring_in_branch_from(
                    &wt.path,
                    &c.start_commit,
                    &branch,
                    Some(origin_base.as_str()),
                ))
            } else if let Some(branch) = now_branch.as_deref().filter(|b| {
                let now_ref = format!("refs/heads/{b}");
                !b.starts_with("relay/")
                    && (is_ancestor(&origin_base, &now_ref)
                        || (started_on.is_some() && has_merge_base(&origin_base, &now_ref)))
            }) {
                started_on = Some(branch.to_string());
                Some(relay_resume::bring_in_branch_from(
                    &wt.path,
                    &c.start_commit,
                    branch,
                    Some(origin_base.as_str()),
                ))
            } else if now_branch.is_none() {
                let head_sha = git_checked(
                    &wt.repo,
                    &[
                        "--no-optional-locks",
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        "HEAD",
                    ],
                )
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
                if let Some(sha) = head_sha.filter(|sha| {
                    git_checked(
                        &wt.repo,
                        &[
                            "--no-optional-locks",
                            "merge-base",
                            "--is-ancestor",
                            &origin_base,
                            sha,
                        ],
                    )
                    .is_some()
                }) {
                    let label = head_label(&wt.repo).unwrap_or_else(|| "a detached HEAD".into());
                    Some(relay_resume::bring_in_commit(
                        &wt.path,
                        &c.start_commit,
                        &sha,
                        &label,
                        Some(origin_base.as_str()),
                    ))
                } else {
                    None
                }
            } else {
                None
            };
            match res {
                Some(relay_resume::BringInResult::Nothing) => {}
                Some(relay_resume::BringInResult::Done(b)) => {
                    wt.base = b.commit.clone();
                    wt.start = b.start_commit.clone();
                    let line = format!(
                        "note: brought in {} new commit(s) of {}",
                        b.commits,
                        printable(&b.branch)
                    );
                    let mut note = if b.conflicts.is_empty() {
                        line
                    } else {
                        let shown: Vec<String> = b.conflicts.iter().map(|p| printable(p)).collect();
                        format!(
                            "{line}; conflicts in {} are left for the agent to resolve",
                            some_of(&shown)
                        )
                    };
                    if !b.undone.is_empty() {
                        let shown: Vec<String> = b.undone.iter().map(|p| printable(p)).collect();
                        note.push_str(&format!(
                            "\nnote: {} contains the earlier work but has undone it in: {}",
                            printable(&b.branch),
                            some_of(&shown)
                        ));
                    }
                    bring_in_note = Some(note);
                    brought_in = Some(b);
                }
                Some(relay_resume::BringInResult::Failed { branch, reason }) => {
                    bring_in_failed = true;
                    bring_in_note = Some(format!(
                        "note: could not bring in the new commits of {}: {}",
                        printable(&branch),
                        printable(&reason)
                    ));
                }
                None => {
                    if let Some(old_branch) = started_on.as_deref() {
                        bring_in_note = Some(format!(
                            "note: {} no longer exists, so no new commits were brought in",
                            printable(old_branch)
                        ));
                    }
                }
            }
        }
    }
    let open_conflicts: Vec<relay_resume::OpenConflict> = {
        let mut merged = if prior_open_conflicts.is_empty() {
            Vec::new()
        } else {
            let still_open =
                relay_resume::keep_open_conflicts(&wt.path, &wt.start, &prior_open_conflicts);
            still_open
                .into_iter()
                .filter(|c| !relay_resume::settled_with_branch(&wt.path, &wt.start, c))
                .collect()
        };
        if let Some(b) = &brought_in {
            for c in &b.open_conflicts {
                if let Some(slot) = merged
                    .iter_mut()
                    .find(|existing| existing.path == c.path && existing.kind == c.kind)
                {
                    *slot = c.clone();
                } else {
                    merged.push(c.clone());
                }
            }
        }
        merged.sort_by(|a, b| a.path.cmp(&b.path));
        merged
    };
    if let Some(code) = stop.exit_code() {
        remove_fresh_worktree(&wt);
        let _ = writeln!(w, "\nInterrupted.");
        return code;
    }
    if resume.is_none() && wt.user_uncommitted > 0 {
        let list = uncommitted_summary(&wt.repo);
        if list.is_empty() {
            let _ = writeln!(w, "note: uncommitted changes in your checkout are not part of the relay (it starts from the last commit)");
        } else {
            let _ = writeln!(w, "note: uncommitted changes in your checkout are not part of the relay (it starts from the last commit): {list}. If the task needs them, stop this run, commit, and start again");
        }
    }
    // Tab completion leaves a trailing slash.
    let links: Vec<&str> = opts.link.iter().map(|n| n.trim_end_matches('/')).collect();
    for &name in &links {
        if let Err(e) = check_link(&wt, name) {
            let _ = writeln!(w, "relay: --link {name}: {e}");
            remove_fresh_worktree(&wt);
            return 2;
        }
    }
    // The lines this run adds to `.git/info/exclude`: relay-clean takes them out again.
    let mut excluded = Vec::new();
    for &name in &links {
        match link_into(&wt, name) {
            Ok(true) => {
                wt.record_link(name);
                excluded.push(format!("/{name}"));
                let _ = writeln!(
                    w,
                    "note: added /{name} to .git/info/exclude of the repository"
                );
            }
            Ok(false) => {
                wt.record_link(name);
            }
            Err(e) => {
                let _ = writeln!(w, "relay: --link {name}: {e}");
                remove_fresh_worktree(&wt);
                return 2;
            }
        }
    }
    // Started from a subdirectory (a package of a monorepo): the agent and the acceptance command
    // work in the same subdirectory of the worktree, as they would in the user's checkout.
    let (work_dir, prefix, missing_prefix) =
        match resume.as_ref().and_then(|p| p.subdir_override.as_deref()) {
            Some("") => (wt.path.clone(), String::new(), false),
            Some(sub) => {
                let p = if sub.ends_with('/') {
                    sub.to_string()
                } else {
                    format!("{sub}/")
                };
                if wt.path.join(&p).is_dir() {
                    (wt.path.join(&p), p, false)
                } else {
                    (wt.path.clone(), p, true)
                }
            }
            None => wt.work_dir_for(&opts.repo),
        };
    let mut work_dir_choice = WorkDirChoice::new(&wt.path, &prefix, missing_prefix);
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
    if let (Some(plan), Some(c)) = (&resume, &carry) {
        let _ = writeln!(w, "resuming {}", plan.old_id);
        if let Some(note) = &bring_in_note {
            let _ = writeln!(w, "{note}");
        }
        if let Some(next) = &plan.continued_as {
            let _ = writeln!(
                w,
                "note: {} was already continued as {next}; to go on from its work resume that one",
                plan.old_id
            );
        }
        if plan.report_gone {
            let _ = writeln!(
                w,
                "note: the earlier run's logs were removed; the previous agent's report is gone"
            );
        }
        for note in &c.notes {
            let _ = writeln!(w, "{note}");
        }
        if c.carried_over {
            let _ = writeln!(
                w,
                "note: uncommitted changes from the old worktree were carried over as a commit"
            );
        }
    }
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
    if !wt.unseen_case.is_empty() {
        let _ = writeln!(
            w,
            "note: paths that differ only in case ({}): this disk holds only one of them, and changes to them are not seen",
            printable(&some_of(&wt.unseen_case))
        );
    }
    // Before any check or agent: what differs already is nobody's work (CRLF in a commit under
    // `text` attributes, for one).
    let mut normalized: Option<String> = None;
    // Untracked files are not among them: they are removed before the first agent.
    let dirty: Vec<String> = wt
        .status_lines()
        .into_iter()
        .filter(|l| !l.starts_with("??"))
        .collect();
    if !dirty.is_empty() {
        let paths: Vec<String> = dirty.iter().map(|l| status_path(l).to_string()).collect();
        match wt
            .commit_checkout_changes("relay: files git reports as modified right after checkout")
        {
            Ok(()) => {
                normalized = Some(git(&wt.path, &["rev-parse", "HEAD"]).trim().to_string());
                let _ = writeln!(
                    w,
                    "note: git reports files as modified right after checkout ({}); relay committed them itself, no agent's work",
                    some_of(&paths)
                );
            }
            Err(why) => {
                let _ = writeln!(
                    w,
                    "note: git reports files as modified right after checkout ({}); they could not be committed ({})",
                    some_of(&paths),
                    commit_failure(&why)
                );
            }
        }
    }
    let absent = absent_submodules(&wt.path);
    if !absent.is_empty() {
        let shown = absent[..absent.len().min(5)].join(", ");
        let more = match absent.len().saturating_sub(5) {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        let fetch = if opts.unchecked {
            ""
        } else {
            "; start --accept with `git submodule update --init` to fetch them"
        };
        let _ = writeln!(
            w,
            "note: submodules are not checked out in the relay worktree ({shown}{more}), and files written there are not on the relay branch{fetch}"
        );
    }
    // A run killed while its agent worked never said this, and carrying over does not take it.
    // Asked again after each stage: the old agent can outlive its killed relay and stash later.
    let old_run = resume
        .as_ref()
        .map(|plan| (plan.old_id.clone(), plan.old_branch.clone()));
    let mut old_stashes: Vec<(String, String)> = Vec::new();
    if let Some((id, branch)) = &old_run {
        for sha in stashed_since(&wt.repo, &old_stashes, branch) {
            let _ = writeln!(
                w,
                "note: the earlier run {id} left work in git stash: git stash show -p {sha}"
            );
            old_stashes.push((sha, String::new()));
        }
    }
    let initial_adopted = match &resume {
        Some(plan) => relay_resume::filter_adopted(&wt.repo, &wt.start, &plan.adopted_candidates),
        None => Vec::new(),
    };
    let mut unrecorded = "no data directory available (set PIPI_SHRIMP_DATA_DIR)".to_string();
    let mut log = opts.log_root.as_deref().and_then(|root| {
        let mut meta = json!({
            "task": opts.task,
            "chain": chain_specs,
            "chain_from": if picked_chain { "picked" } else { "typed" },
            "accept": if opts.unchecked { serde_json::Value::Null } else { json!(opts.accept) },
            "accept_timeout": opts.accept_timeout.as_secs(),
            "stage_timeout": opts.stage_timeout.as_secs(),
            "idle_timeout": opts.idle_timeout.map_or(0, |d| d.as_secs()),
            "repair": opts.repair,
            "link": links,
            "wait_for_limit": opts.wait_for_limit.map(|d| d.as_secs()),
            "repo": opts.repo.display().to_string(),
            "subdir": prefix.trim_end_matches('/'),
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
        if let Some(obj) = meta.as_object_mut() {
            if let Some(branch) = &started_on {
                obj.insert("started_on".to_string(), json!(branch));
            }
            obj.insert("origin_base".to_string(), json!(origin_base));
            if opts.unchecked {
                obj.insert("unchecked".to_string(), json!(true));
            }
            if opts.detached {
                obj.insert("detached".to_string(), json!(true));
            }
            if !excluded.is_empty() {
                obj.insert("excluded".to_string(), json!(excluded));
            }
            if let Some(host) = &accept_host {
                obj.insert("accept_host".to_string(), json!(host.raw));
            }
            if let Some(spec) = &opts.review {
                obj.insert("review".to_string(), json!(spec));
                obj.insert("review_rounds".to_string(), json!(opts.review_rounds));
            }
            if let Some((agent, findings)) = resume.as_ref().and_then(|p| p.from_review.as_ref()) {
                obj.insert(
                    "from_review".to_string(),
                    json!({"agent": agent, "findings": findings}),
                );
            }
            if let Some(plan) = &resume {
                obj.insert("resumed_from".to_string(), json!(plan.old_id));
                if plan.from_unchecked {
                    obj.insert("from_unchecked".to_string(), json!(true));
                }
                if let Some(from) = plan.followup_from.as_deref().or_else(|| {
                    plan.is_followup
                        .then(|| normalized.as_deref().unwrap_or(wt.start.as_str()))
                }) {
                    obj.insert("followup_from".to_string(), json!(from));
                }
                if carry.as_ref().is_some_and(|c| c.carried_over) {
                    obj.insert("carried_over".to_string(), json!(true));
                }
                if !plan.exhausted.is_empty() {
                    obj.insert("exhausted".to_string(), exhausted_json(&plan.exhausted));
                }
                if brought_in.is_none() {
                    if let Some(passes) = plan.base_passes {
                        obj.insert("base_passes".to_string(), json!(passes));
                    }
                }
                if let Some(b) = &brought_in {
                    obj.insert(
                        "brought_in".to_string(),
                        json!({
                            "branch": b.branch,
                            "commit": b.commit,
                            "commits": b.commits,
                            "conflicts": b.conflicts,
                        }),
                    );
                }
                if !open_conflicts.is_empty()
                    || !plan.prior_open_conflicts.is_empty()
                    || brought_in.is_some()
                {
                    obj.insert(
                        "open_conflicts".to_string(),
                        relay_resume::open_conflicts_json(&open_conflicts),
                    );
                }
                if !initial_adopted.is_empty() {
                    obj.insert("adopted".to_string(), json!(initial_adopted));
                }
            }
        }
        RunLog::try_create(root, &wt.branch, meta)
            .map_err(|e| unrecorded = e.to_string())
            .ok()
    });
    match &log {
        Some(log) => note_unwritten(w, log),
        None => {
            let _ = writeln!(
                w,
                "note: this run is not recorded ({unrecorded}); relay-status, relay-log and --resume will not know it"
            );
        }
    }
    if let Some(id) = log.as_ref().and_then(|l| l.id()) {
        let _ = writeln!(w, "run:    {id}");
    }
    if let Some(note) = &opts.picked_note {
        let _ = writeln!(w, "{note}");
        let _ = writeln!(
            w,
            "where:  a separate copy of your last commit; your own files stay as they are until you merge"
        );
        if let Some(codex_note) = &opts.codex_note {
            let _ = writeln!(w, "{codex_note}");
        }
        if let Some(agy_note) = &opts.agy_note {
            let _ = writeln!(w, "{agy_note}");
        }
    } else if let Some(agy_note) = &opts.agy_note {
        let _ = writeln!(w, "{agy_note}");
    }
    if opts.unchecked {
        let _ = writeln!(
            w,
            "check:  none given; you review the diff and run the tests at the end"
        );
    }
    match opts.idle_timeout {
        Some(d) => {
            let _ = writeln!(
                w,
                "limits: {}s per agent, {}s of silence",
                opts.stage_timeout.as_secs(),
                d.as_secs()
            );
        }
        None => {
            let _ = writeln!(
                w,
                "limits: {}s per agent, no silence limit",
                opts.stage_timeout.as_secs()
            );
        }
    }

    let mut previous: Option<PreviousRun> = None;
    let mut accepted = false;
    let mut not_checked_settled = false;
    let mut last_stage_summary: Option<(&'static str, String, String)> = None;
    let mut last_stage_clean = false;
    let mut last_accept_passed = false;
    let mut last_taken = true;
    // Why the last stage's work was not taken.
    let mut last_settle_note: Option<String> = None;
    // Edits of the last stage inside a submodule or nested repository.
    let mut last_nested: Vec<String> = Vec::new();
    // Each stage's agent, and whether it failed because it was not signed in.
    let mut stage_sign_ins: Vec<(&str, bool)> = Vec::new();
    // The last check passed on work that was not taken: why, and whether the commit failed.
    let mut passed_not_taken: Option<(String, bool)> = None;
    let mut acceptance_output = String::new();
    let mut accept_timed_out = false;
    let mut accept_ended: Option<String> = None;
    // The check passed on the untouched checkout, before any agent of this or an earlier run.
    let mut base_passes =
        brought_in.is_none() && resume.as_ref().and_then(|p| p.base_passes) == Some(true);
    // Set when the stage we accepted was killed while it was still working.
    let mut accepted_stop: Option<&'static str> = None;
    // Set when the stage we accepted exited 0 without a final answer.
    let mut accepted_early = false;
    // Set when the stage we accepted ended with a non-zero exit code or a signal.
    let mut accepted_cut_off: Option<String> = None;
    let mut accepted_left: Option<String> = None;
    // Work an agent left when its usage ran out and that no later agent finished cleanly.
    let mut ended_out_of_usage: Option<(String, String, Option<i64>)> = None;
    // True when the check already passed at the moment usage ran out; a later unclean pass then
    // proves nothing and is refused.
    let mut out_of_usage_passed = false;
    // Agent binaries that have run out of usage (shared plan across model variants).
    let mut exhausted: HashMap<String, ExhaustedAgent> = HashMap::new();
    // Branches an earlier stage made: a later one may go back to them.
    let mut adopted: Vec<String> = initial_adopted;
    // What the accepted stage's result depends on that is not on the relay branch.
    let mut accepted_off_branch: Vec<String> = Vec::new();
    // Shared git settings that any stage changed.
    let mut settings_changed: Vec<String> = Vec::new();
    let mut accepted_without_agent = false;
    let mut pre_accept_passed = false;
    // Normalized output and last non-blank line when the untouched check failed with output.
    let mut untouched_check: Option<(String, String)> = None;
    let mut same_check_noted = false;
    // Last non-blank line when the most recent stage's check matched `untouched_check`.
    let mut last_check_same: Option<String> = None;
    // Normalized output and last line when the check exited 127 before any agent ran.
    let mut pre_exit_127: Option<(Option<String>, String)> = None;
    // Set when the most recent stage's check exited 127 with the same output as before any agent
    // ran.
    let mut check_cannot_run: Option<String> = None;
    let mut any_stage_checked = false;
    // The agent (and how it ended) of a last stage whose pass shows nothing: the check passed
    // before any agent ran, and this one did not finish.
    let mut unproven: Option<(&str, String)> = None;
    let mut unproven_no_followup_change = false;
    // The acceptance command on the untouched checkout (or carried-over work on resume): if it
    // already passes it cannot tell whether the task was done, and if it cannot even run (exit
    // 126/127) no agent can satisfy it.
    if let Some(code) = stop.exit_code() {
        if !wt.status_lines().is_empty() {
            wt.restore_all();
        }
        return finish_interrupted(w, &wt, &mut log, code, None);
    }
    let can_accept_without_agent = !opts.unchecked
        && resume
            .as_ref()
            .zip(carry.as_ref())
            .is_some_and(|(p, c)| p.can_accept_without_agent_base && !c.carried_over);
    // A resume that does not know the answer on the base gets it here if nothing was carried over.
    let unknown_resume = resume
        .as_ref()
        .is_some_and(|p| p.base_passes.is_none() || brought_in.is_some());
    let on_base = resume.is_none() || (unknown_resume && wt.changed_files().is_empty());
    // The check passed on carried-over work, and nobody knows whether it passes on the base.
    let mut carried_passes = false;
    let from_unchecked = resume.as_ref().is_some_and(|p| p.from_unchecked);
    let is_followup = resume.as_ref().is_some_and(|p| p.is_followup);
    let inherited_followup_from = resume.as_ref().and_then(|p| p.followup_from.clone());
    let followup_diff_base = inherited_followup_from.as_deref().or(normalized.as_deref());
    if opts.unchecked {
        for name in unlinked_dependencies(&wt, &prefix, &opts.accept, &links) {
            let _ = writeln!(w, "{}", not_linked_note(&name));
        }
    } else {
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
                let mut lock_wait = LockWait::new(&log);
                let mut notify_wait = |waiting: bool| {
                    if !waiting {
                        lock_wait.end();
                        return;
                    }
                    lock_wait.begin(&host.raw);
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
                    &wt.start,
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
                    if !wt.status_lines().is_empty() {
                        wt.restore_all();
                    }
                    return finish_interrupted(
                        w,
                        &wt,
                        &mut log,
                        stop.exit_code().unwrap_or(130),
                        None,
                    );
                }
                RemoteCheck::Unavailable(reason) => {
                    // What a checkout hook made would be carried over by a resume.
                    if !wt.status_lines().is_empty() {
                        wt.restore_all();
                    }
                    return finish_remote_unavailable(w, &wt, host, &reason, &mut log);
                }
            }
        } else {
            let pre_work_dir = work_dir_choice.choose(w);
            let pre_stash_before = stash_entries(&wt.repo);
            let pre = acceptance_command(&pre_work_dir, &opts.accept, &wt.base);
            if let Some(log) = &log {
                log.watch_check_spawn();
            }
            let outcome = run_limited(pre, opts.accept_timeout, Some(stop.as_cancel()));
            if let Some(log) = &log {
                log.end_preflight();
            }
            note_restored_stash(
                w,
                &wt.repo,
                &pre_stash_before,
                "the acceptance command",
                false,
            );
            ensure_on_relay_branch(w, &wt);
            outcome
        };
        let state_label = if resume.is_some() {
            "the carried-over work"
        } else {
            "the untouched checkout"
        };
        // Only a resumed run can hand this check's result to an agent.
        if resume.is_some() {
            accept_ended = match &pre_outcome {
                Ok(o) => Some(check_ended(o, opts.accept_timeout)),
                Err(e) => Some(format!("could not run ({})", printable(&e.to_string()))),
            };
        }
        // A local check of the untouched checkout that ran and failed.
        let failed_untouched = resume.is_none()
            && accept_host.is_none()
            && matches!(&pre_outcome, Ok(o) if !o.cancelled && !o.timed_out && o.exit != Some(0));
        // A check of the untouched checkout (local or remote) that ran and failed normally.
        let pre_failed = resume.is_none()
            && matches!(
                &pre_outcome,
                Ok(o) if !o.cancelled
                    && !o.timed_out
                    && !matches!(o.exit, None | Some(0 | 126))
                    && (o.exit != Some(127)
                        || missing_relative_program(
                            &o.output(),
                            &wt.repo,
                            &origin_base,
                            &prefix,
                            &opts.accept,
                        ))
            );
        if pre_failed {
            if let Ok(o) = &pre_outcome {
                let out = o.output();
                let last = last_check_line(&out);
                match last.as_deref() {
                    Some(line) => {
                        let _ = writeln!(
                            w,
                            "check:  fails now, as expected before the work; it says: {line}"
                        );
                    }
                    None => {
                        let _ = writeln!(w, "check:  fails now, as expected before the work");
                    }
                }
                if let (Some(key), Some(line)) = (same_check_key(&out), last) {
                    untouched_check = Some((key, line));
                }
            }
        }
        if let Ok(o) = &pre_outcome {
            if !o.cancelled && !o.timed_out && o.exit == Some(127) {
                let out = o.output();
                if !missing_relative_program(&out, &wt.repo, &origin_base, &prefix, &opts.accept) {
                    let line =
                        last_check_line(&out).unwrap_or_else(|| "(it printed nothing)".to_string());
                    pre_exit_127 = Some((same_check_key(&out), line));
                }
            }
        }
        // A check that was stopped or could not run gave no answer.
        if let Ok(o) = &pre_outcome {
            if !o.cancelled && !o.timed_out && !matches!(o.exit, None | Some(126 | 127)) {
                if on_base {
                    base_passes = o.exit == Some(0);
                    if let Some(l) = log.as_mut() {
                        l.set("base_passes", json!(base_passes));
                    }
                } else if unknown_resume {
                    carried_passes = o.exit == Some(0);
                }
            }
        }
        match pre_outcome {
            Ok(o) if o.cancelled => {
                if !wt.status_lines().is_empty() {
                    wt.restore_all();
                }
                return finish_interrupted(w, &wt, &mut log, stop.exit_code().unwrap_or(130), None);
            }
            Ok(o) if o.timed_out => {
                let _ = writeln!(
                    w,
                    "note: the acceptance command did not finish within {}s on {state_label}; use --accept-timeout to give it longer",
                    opts.accept_timeout.as_secs()
                );
                if resume.is_some() {
                    acceptance_output = o.output();
                    accept_timed_out = true;
                }
                if let Some(l) = log.as_mut() {
                    l.set("preflight", json!("timed out"));
                }
            }
            Ok(o) if o.exit == Some(0) => {
                pre_accept_passed = true;
                if can_accept_without_agent {
                    if reviews.is_some() {
                        acceptance_output = o.output();
                    }
                    accepted = true;
                    accepted_without_agent = true;
                    if let Some(plan) = &resume {
                        let _ = writeln!(
                            w,
                            "Accepted without another agent: the acceptance check passed on the work from {}.",
                            plan.old_id
                        );
                    }
                    if let Some(l) = log.as_mut() {
                        l.set("accepted_without_agent", json!(true));
                    }
                } else {
                    if resume.is_some() {
                        let _ = writeln!(
                            w,
                            "note: the acceptance command already passes on the carried-over work"
                        );
                        acceptance_output = o.output();
                    } else {
                        let _ = writeln!(
                            w,
                            "note: the acceptance command already passes before any agent ran, so a pass will not show the task was done"
                        );
                    }
                    if let Some(l) = log.as_mut() {
                        l.set("preflight", json!("passes"));
                    }
                }
            }
            Ok(o)
                if matches!(o.exit, Some(126) | Some(127))
                    && !(o.exit == Some(127)
                        && missing_relative_program(
                            &o.output(),
                            &wt.repo,
                            &origin_base,
                            &prefix,
                            &opts.accept,
                        )) =>
            {
                let _ = writeln!(
                    w,
                    "note: the acceptance command could not run (exit {}): {}",
                    o.exit.unwrap_or(0),
                    tail(printable(&o.output()).trim(), 200).trim()
                );
                if resume.is_some() {
                    acceptance_output = o.output();
                }
                if let Some(l) = log.as_mut() {
                    l.set("preflight", json!("cannot run"));
                }
            }
            Ok(o) if resume.is_some() => {
                acceptance_output = o.output();
            }
            Err(e) => {
                let err = printable(&e.to_string());
                let _ = writeln!(w, "note: the acceptance command could not run ({err})");
                if resume.is_some() {
                    acceptance_output = format!("could not run ({err})");
                }
                if let Some(l) = log.as_mut() {
                    l.set("preflight", json!("cannot run"));
                }
            }
            _ => {}
        }
        if failed_untouched {
            for name in unlinked_dependencies(&wt, &prefix, &opts.accept, &links) {
                let _ = writeln!(w, "{}", not_linked_note(&name));
            }
        }
    }
    if let Some(code) = stop.exit_code() {
        if !wt.status_lines().is_empty() {
            wt.restore_all();
        }
        return finish_interrupted(w, &wt, &mut log, code, None);
    }
    // The tree was fresh (or at the carried-over commit): whatever differs now would be committed
    // as the first agent's work (or is missing from the accepted branch).
    let left: Vec<String> = wt
        .status_lines()
        .into_iter()
        .filter(|l| !wt.is_link(status_path(l)))
        .collect();
    if !left.is_empty() {
        let paths: Vec<String> = left.iter().map(|l| status_path(l).to_string()).collect();
        if accepted_without_agent {
            let note = format!(
                "the acceptance command changed files that are not on the relay branch: {}; they were restored",
                some_of(&paths)
            );
            let _ = writeln!(w, "note: {note}");
            accepted_off_branch.push(note);
        } else {
            let label = if resume.is_some() {
                "the carried-over work"
            } else {
                "the untouched checkout"
            };
            let _ = writeln!(
                w,
                "note: the acceptance command changed files on {label} ({}); they were restored",
                some_of(&paths)
            );
        }
        wt.restore_all();
    }
    let mut some_stage_worked = false;
    // The same without work carried over from an earlier run.
    let mut worked_in_this_run = false;
    // The section about a review's findings in the prompts of the round that works on them.
    let mut review_section = resume
        .as_ref()
        .and_then(|p| p.from_review.as_ref())
        .map(|(agent, findings)| relay_review::findings_section(agent, findings));
    // The number of that review, when it is one of this run's.
    let mut after_review: Option<usize> = None;
    // The work the check passed on before it was last reviewed.
    let mut accepted_commit: Option<String> = None;
    let went_on = resume.is_some();
    let carried_over = carry.as_ref().is_some_and(|c| c.carried_over);
    if let Some(plan) = resume {
        if accepted_without_agent {
            // Who a review's findings go to is told what the last agent did.
            previous = Some(plan.make_previous(true));
            exhausted = plan.exhausted;
        } else {
            let has_changes = !wt.changed_files().is_empty();
            // Work carried over is work to check, whatever this run's agents manage.
            some_stage_worked = has_changes;
            if plan.has_stage || has_changes {
                let mut last = plan.make_previous_with_carry(pre_accept_passed, carried_over);
                // Carried-over edits are not in the old record's list of paths.
                if carried_over {
                    last.changed = None;
                }
                previous = Some(last);
            }
            exhausted = plan.exhausted;
            if plan.ended_out_of_usage.is_some() {
                ended_out_of_usage = plan.ended_out_of_usage;
                out_of_usage_passed = plan.out_of_usage_passed || pre_accept_passed;
                last_accept_passed = pre_accept_passed;
                // As restored here: a later resume of this run starts from it.
                if let (Some(l), Some((agent, message, resets_at))) =
                    (log.as_mut(), &ended_out_of_usage)
                {
                    l.set(
                        "usage_guard",
                        json!({
                            "agent": agent,
                            "message": message,
                            "resets_at": resets_at,
                            "passed": out_of_usage_passed,
                        }),
                    );
                }
            }
        }
    }
    // Agents whose stages changed nothing and did not finish normally: (chain index, agent with
    // its model where the chain has several, why).
    let mut could_not_work: Vec<(usize, String, String)> = Vec::new();
    let mut index = 0usize;
    let mut stage = 0usize;
    let mut retried = false;
    let mut repairs_done = 0usize;
    let mut current_repair: Option<(usize, usize)> = None;
    let mut waits_done = 0usize;
    let mut waited_total = Duration::ZERO;
    let followup_already_passes = is_followup && pre_accept_passed;
    loop {
        if accepted {
            if reviews.is_none() {
                break;
            }
            let branch = format!("refs/heads/{}", wt.branch);
            let tip = git(&wt.repo, &["rev-parse", &branch]).trim().to_string();
            if let Some(log) = log.as_mut() {
                log.set("accepted_commit", json!(tip));
            }
            accepted_commit = Some(tip);
        }
        if let Some(code) = stop.exit_code() {
            return finish_interrupted(w, &wt, &mut log, code, accepted_commit.as_deref());
        }
        if let (true, Some(reviews)) = (accepted, reviews.as_mut()) {
            let report = previous
                .as_ref()
                .filter(|p| !p.no_claim)
                .map_or("", |p| p.outcome.stdout.as_str());
            let review_dir = work_dir_choice.choose(w);
            let settings_before = shared_settings(&wt.repo);
            let scene = relay_review::Scene {
                wt: &wt,
                work_dir: &review_dir,
                opts,
                stop,
            };
            let writer = chain[index].0.agent.binary;
            let next = reviews.step(w, &scene, &mut log, stage, writer, report);
            note_settings(
                w,
                &wt.repo,
                settings_before.as_ref(),
                "this review",
                &mut settings_changed,
            );
            match next {
                relay_review::Step::Done => break,
                relay_review::Step::Stopped(code) => {
                    return finish_interrupted(w, &wt, &mut log, code, accepted_commit.as_deref());
                }
                relay_review::Step::SendBack(section, n) => {
                    review_section = Some(section);
                    after_review = Some(n);
                    accepted = false;
                    repairs_done = 0;
                    current_repair = None;
                    retried = false;
                    continue;
                }
            }
        }
        if index >= chain.len() {
            let can_extend = picked_chain
                && accepted_commit.is_none()
                && last_taken
                && !worked_in_this_run
                && !could_not_work.is_empty();
            let next = if can_extend {
                next_picked_agent(&found, path_var, opts, &chain, &exhausted, clock)
            } else {
                None
            };
            if let Some((f, model, spec)) = next {
                let failed: Vec<String> = could_not_work
                    .iter()
                    .map(|(_, agent, _)| agent.clone())
                    .collect();
                let _ = writeln!(
                    w,
                    "note: {} could not work; going on with {spec} (installed too)",
                    join_and(&failed)
                );
                chain.push((f, model));
                chain_specs.push(spec);
                if let Some(log) = log.as_mut() {
                    log.set("chain", json!(chain_specs));
                }
                repairs_done = 0;
                current_repair = None;
                retried = false;
                continue;
            }
            // With accepted work in hand, a round after a review is not worth a wait.
            if accepted_commit.is_some()
                || !last_taken
                || !exhausted.values().any(|ex| ex.chain_index.is_some())
            {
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
            let next_reset = next_limit_reset(&exhausted);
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
                return finish_interrupted(w, &wt, &mut log, code, accepted_commit.as_deref());
            }
            if let Some(log) = log.as_mut() {
                log.clear_waiting();
            }
            let elapsed_wall =
                Duration::from_secs((clock.now_secs)().saturating_sub(now).max(0) as u64);
            waited_total = waited_total.saturating_add(need.max(elapsed_wall));
            waits_done += 1;
            // The earliest entry of the chain that can run again, not just the one waited for.
            let now = (clock.now_secs)();
            index = exhausted
                .values()
                .filter_map(|ex| ex.chain_index)
                .filter(|&i| {
                    chain.get(i).is_some_and(|(f, model)| {
                        is_usable_now(f.agent.binary, model.as_deref(), &exhausted, clock, now)
                    })
                })
                .fold(resume_index, usize::min);
            exhausted.remove(&wait_agent);
            if let Some(log) = log.as_mut() {
                log.set("exhausted", exhausted_json(&exhausted));
            }
            repairs_done = 0;
            current_repair = None;
            continue;
        }
        let (f, model) = &chain[index];
        let blocking: Vec<(String, bool)> = {
            let now = (clock.now_secs)();
            exhausted
                .iter()
                .filter(|(key, _)| limit_blocks(key, f.agent.binary, model.as_deref()))
                .map(|(key, ex)| {
                    let is_reset = ex
                        .resets_at
                        .is_some_and(|t| now >= t.saturating_add(clock.margin.as_secs() as i64));
                    (key.clone(), is_reset)
                })
                .collect()
        };
        if let Some((key, _)) = blocking.iter().find(|(_, is_reset)| !is_reset) {
            let _ = writeln!(
                w,
                "note: skipping {} ({key} already ran out of usage)",
                chain_specs[index]
            );
            let why = match exhausted.get(key).and_then(|ex| ex.message.as_deref()) {
                Some(msg) if !msg.is_empty() => format!("out of usage: {msg}"),
                _ => "out of usage".to_string(),
            };
            could_not_work.retain(|(i, _, _)| *i != index);
            let label = could_not_work_label(&chain, index, f.agent.binary);
            could_not_work.push((index, label, why));
            index += 1;
            continue;
        }
        for (key, _) in &blocking {
            exhausted.remove(key);
            if let Some(log) = log.as_mut() {
                log.set("exhausted", exhausted_json(&exhausted));
            }
            let _ = writeln!(w, "note: {key} usage limit has reset; trying it again");
        }
        stage += 1;
        let merge_note = build_brought_in_note(&wt, brought_in.as_ref(), &open_conflicts);
        let no_prior_work = previous.as_ref().is_some_and(|p| !p.worked)
            && !some_stage_worked
            && !carried_over
            && wt.changed_files().is_empty();
        let prompt = match &previous {
            None => match &merge_note {
                Some(note) => format!("{}\n\n{note}", opts.task),
                None => opts.task.clone(),
            },
            Some(prev) if no_prior_work => {
                let mut packet = match &merge_note {
                    Some(note) => format!("{}\n\n{note}", opts.task),
                    None => opts.task.clone(),
                };
                if !opts.unchecked
                    && (accept_ended.is_some() || !acceptance_output.trim().is_empty())
                {
                    let check = format_accept_section(
                        &acceptance_output,
                        prev.accept_passed,
                        &PacketFacts {
                            base: Some(&wt.base),
                            accept: Some(opts.accept.as_str()),
                            accept_remote: accept_host.is_some(),
                            accept_ended: accept_ended.as_deref(),
                            ..PacketFacts::default()
                        },
                        false,
                    );
                    packet.push_str("\n\n");
                    packet.push_str(&check);
                }
                let packet = if !opts.unchecked && accept_timed_out {
                    attach_stopped_note(packet, &opts.task, opts.accept_timeout)
                } else {
                    packet
                };
                match &review_section {
                    Some(section) => relay_review::add_findings(packet, section),
                    None => packet,
                }
            }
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
                    &PacketFacts {
                        base: Some(&wt.base),
                        previous_changed: prev.changed.as_deref(),
                        accept: (!opts.unchecked).then_some(opts.accept.as_str()),
                        accept_remote: accept_host.is_some(),
                        accept_ended: accept_ended.as_deref(),
                        how: prev.how.as_deref(),
                        unchecked: opts.unchecked,
                        brought_in_note: merge_note.as_deref(),
                    },
                );
                let packet = if !opts.unchecked && accept_timed_out {
                    attach_stopped_note(packet, &opts.task, opts.accept_timeout)
                } else {
                    packet
                };
                let packet = if claim.is_none() {
                    attach_last_error(packet, &prev.outcome.stderr, prev.error_text.as_deref())
                } else {
                    packet
                };
                match &review_section {
                    Some(section) => relay_review::add_findings(packet, section),
                    None => packet,
                }
            }
        };
        let prompt = if opts.unchecked {
            format!("{prompt}\n\n{STASH_NOTE}\n{ALONE_NOTE}\n{UNCHECKED_NOTE}")
        } else {
            format!("{prompt}\n\n{STASH_NOTE}\n{ALONE_NOTE}")
        };
        let work_dir = work_dir_choice.choose(w);
        let mut command = clean_command(&f.path);
        command
            .current_dir(&work_dir)
            .env("RELAY_BASE", &wt.base)
            .env("PIPISHRIMP_IN_RELAY", "1")
            .args(unattended_argv_with_model(
                f.agent,
                &prompt,
                model.as_deref(),
            ));
        if let Some(extra) = f.agent.stream_args {
            command.args(extra);
        }
        codex_add_worktree_dir(&mut command, f.agent.binary, &work_dir, &wt.path);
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
        let stash_before = stash_entries(&wt.repo);
        let settings_before = shared_settings(&wt.repo);
        let tip_before = git(&wt.path, &["rev-parse", &wt.branch]).trim().to_string();
        let started = Instant::now();
        let mut state = state_in(&wt.path);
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
        let idle_held = Cell::new(Duration::ZERO);
        // `live` must not outlive this block: the stage record below borrows `log` again.
        let watched = {
            let _ = writeln!(w, "{} started (stage {stage})", f.agent.binary);
            let _ = w.flush();
            let mut live = log.as_mut().map(|l| {
                l.start_repair_stage(stage, f.agent.binary, model.as_deref(), current_repair)
            });
            if let Some(live) = live.as_mut() {
                if let Some(n) = after_review {
                    live.after_review(n);
                }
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
                    if !state.raw_piece() && plain_line(line) {
                        if let Some(msg) = relay_log::usage_limit_line(line) {
                            plain_limit = Some((msg, (clock.now_secs)(), 0));
                        } else if let Some((_, _, lines_after)) = plain_limit.as_mut() {
                            *lines_after = lines_after.saturating_add(1);
                        }
                    }
                    let waiting = state.background_running();
                    result_seen.set(streams && state.finished().is_some() && !waiting);
                    if let Some(live) = live.as_mut() {
                        live.doing(state.doing());
                        live.line(line, state.last_action(), state.tool_calls());
                    }
                    if !state.raw_piece() {
                        note_stdout_line(&mut spoken, &mut plain_lines, line);
                    }
                    busy(&state, &idle_held) || waiting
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
        for sha in stashed_since(&wt.repo, &stash_before, &wt.branch) {
            let _ = writeln!(
                w,
                "note: {} left work in git stash: git stash show -p {sha}",
                f.agent.binary
            );
        }
        note_restored_stash(w, &wt.repo, &stash_before, f.agent.binary, true);
        if let Some((id, branch)) = &old_run {
            for sha in stashed_since(&wt.repo, &old_stashes, branch) {
                let _ = writeln!(
                    w,
                    "note: the earlier run {id} left work in git stash: git stash show -p {sha}"
                );
                old_stashes.push((sha, String::new()));
            }
        }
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
        let left_command = left_a_command(f.agent.binary, streams, &state, &mut outcome);
        // Exited 0 with events but no result: it stopped before answering (a headless run cannot
        // ask for approval, and the process then ends). Not a clean finish and not a stall.
        let ended_early = state.saw_events()
            && state.finished().is_none()
            && left_command.is_none()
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
        let result_text = state.error_result_text().map(|t| {
            let lines: Vec<&str> = t.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
            lines.join("; ")
        });
        let said = failure_reason(&outcome.stderr, result_text.as_deref());
        // Leave uncommitted edits in the worktree when interrupted instead of committing mid-work.
        if outcome.cancelled || stop.is_requested() {
            let code = stop.exit_code().unwrap_or(130);
            let how = interrupted_how(code, last_action.as_deref());
            let secs = started.elapsed().as_secs();
            let times = relay_log::format_stage_times(agent_secs, None);
            let repair_note = stage_note(after_review, current_repair);
            let _ = writeln!(
                w,
                "stage {stage}  {:<13}{repair_note} {}, {times}, acceptance: skipped",
                f.agent.binary,
                printable(&how),
            );
            let settings = note_settings(
                w,
                &wt.repo,
                settings_before.as_ref(),
                "this stage",
                &mut settings_changed,
            );
            if let Some(log) = log.as_mut() {
                // Nothing was committed for this stage: count its commits and its edits alike.
                let mut changed = std::collections::BTreeSet::new();
                if wt.path.join(".git").exists() {
                    for args in [
                        &["diff", "--name-only", tip_before.as_str()][..],
                        &["ls-files", "--others", "--exclude-standard"][..],
                    ] {
                        // stdout only: git's CRLF warnings are not files.
                        let out = git_checked(&wt.path, args).unwrap_or_default();
                        changed.extend(out.lines().map(str::to_string));
                    }
                }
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
                    "files": changed.len(),
                    "accepted": false,
                    "accept_timed_out": false,
                    "usage_limit": json!(null),
                    "settled": "Skipped",
                    "ignored_new": Vec::<String>::new(),
                    "settings_changed": settings,
                });
                note_after_review(&mut info, after_review);
                if let (Some((round, max)), Some(obj)) = (current_repair, info.as_object_mut()) {
                    obj.insert("repair".to_string(), json!(round));
                    obj.insert("repair_max".to_string(), json!(max));
                }
                log.stage(stage, &outcome.stdout, &outcome.stderr, "", info);
            }
            return finish_interrupted(w, &wt, &mut log, code, accepted_commit.as_deref());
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
            // `refs/...` is where a detached commit was kept, not a branch.
            if b != DETACHED && !b.starts_with("refs/") && !adopted.contains(b) {
                adopted.push(b.clone());
                if let Some(log) = log.as_mut() {
                    log.set("adopted", json!(adopted));
                }
            }
        }
        let agent = f.agent.binary;
        let settle_note = match &settled {
            Settled::Ours => None,
            Settled::Adopted(b) => Some(format!(
                "note: {agent} left the relay branch (it worked on {b}); its work was moved onto {}",
                wt.branch
            )),
            Settled::LeftAside(b) => {
                let removed = if wt.cleaned_ignored.load(Ordering::SeqCst) {
                    "; files ignored on that branch were removed from the worktree"
                } else {
                    ""
                };
                Some(format!(
                    "note: {agent} committed on {b}, which does not build on the earlier work on {}; it was not taken (look: git log -p {}..{b}){removed}",
                    wt.branch, wt.base
                ))
            }
            Settled::UserBranch(b) => Some(format!(
                "note: {agent} switched its worktree to your branch {b}; nothing was committed there and nothing was taken from it"
            )),
            Settled::Unrelated if worktree_gone => Some(format!(
                "note: {agent} deleted its worktree (or the .git folder in it); nothing could be taken from it"
            )),
            Settled::Unrelated => Some(format!(
                "note: {agent} left its worktree on a commit that does not come from where it started; nothing was taken from it"
            )),
            Settled::CommitFailed(why) => Some(format!(
                "note: what {agent} left could not be committed ({}); its edits are uncommitted in the worktree",
                commit_failure(why)
            )),
        };
        let untracked_before = if taken {
            wt.untracked_paths()
        } else {
            Vec::new()
        };
        let status_before: Vec<String> = if taken {
            wt.status_lines()
                .into_iter()
                .filter(|l| !wt.is_link(status_path(l)))
                .collect()
        } else {
            Vec::new()
        };
        // git status shows nothing of what was written into an absent submodule. Looked at before
        // the check, which may fetch them.
        let written_unseen: Vec<String> = if taken {
            absent_submodules(&wt.path)
                .into_iter()
                .filter(|path| has_entries(&wt.path.join(path)))
                .collect()
        } else {
            Vec::new()
        };
        let paths: Vec<String> = if taken {
            // Unquoted, so that a name like `docs/安装.md` is shown as such.
            let args = [
                "-c",
                "core.quotepath=false",
                "diff",
                "--name-only",
                &tip_before,
                "HEAD",
            ];
            git(&wt.path, &args).lines().map(str::to_string).collect()
        } else {
            Vec::new()
        };
        let files = paths.len();
        let changed_paths = stage_paths(&paths);
        let left_markers: Vec<String> = if taken
            && !opts.unchecked
            && !worktree_gone
            && !stop.is_requested()
            && !open_conflicts.is_empty()
        {
            open_conflicts
                .iter()
                .filter(|c| {
                    c.kind == relay_resume::ConflictKind::Markers
                        && relay_resume::conflict_still_open(&wt.repo, &wt.branch, c)
                })
                .map(|c| printable(&c.path))
                .collect()
        } else {
            Vec::new()
        };
        let marker_failure = (!left_markers.is_empty()).then(|| {
            format!(
                "conflict markers are still in {}; resolve every block between <<<<<<< and >>>>>>>",
                some_of(&left_markers)
            )
        });
        let check_work_dir = if !stop.is_requested() && marker_failure.is_none() {
            work_dir_choice.choose(w)
        } else {
            wt.path.clone()
        };
        let check_remote_subdir = if check_work_dir != wt.path {
            prefix.as_str()
        } else {
            ""
        };
        let mut accept_start_error: Option<String> = None;
        let (accept_interrupted, accept_outcome, accept_unavailable, check_secs) =
            if stop.is_requested() {
                (true, None, None, None)
            } else if opts.unchecked || marker_failure.is_some() {
                (false, None, None, None)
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
                    let mut lock_wait = LockWait::new(&log);
                    let res = {
                        let mut noted_wait = false;
                        let mut notify_wait = |waiting: bool| {
                            if !waiting {
                                lock_wait.end();
                                return;
                            }
                            lock_wait.begin(&host.raw);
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
                            &wt.base,
                            &ref_name,
                            check_remote_subdir,
                            &opts.accept,
                            opts.accept_timeout,
                            clock.remote_retry_pause,
                            Some(stop.as_cancel()),
                            &mut notify_wait,
                        )
                    };
                    lock_wait.end();
                    let checked = check_started.elapsed().saturating_sub(lock_wait.waited);
                    let check_secs = Some(checked.as_secs());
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
                let check_stash_before = stash_entries(&wt.repo);
                let accept = acceptance_command(&check_work_dir, &opts.accept, &wt.base);
                if let Some(log) = &log {
                    log.watch_check_spawn();
                }
                let check_started = Instant::now();
                let verdict = run_limited(accept, opts.accept_timeout, Some(stop.as_cancel()));
                let check_secs = Some(check_started.elapsed().as_secs());
                note_restored_stash(
                    w,
                    &wt.repo,
                    &check_stash_before,
                    "the acceptance command",
                    false,
                );
                if taken {
                    ensure_on_relay_branch(w, &wt);
                }
                let cancelled = matches!(&verdict, Ok(o) if o.cancelled) || stop.is_requested();
                let outcome = match verdict {
                    Ok(o) => Some(o),
                    Err(e) => {
                        accept_start_error = Some(e.to_string());
                        None
                    }
                };
                (cancelled, outcome, None, check_secs)
            };
        let idle_secs = match idle {
            Some(d) => d.as_secs(),
            None => agent_secs,
        };
        let mut how = if outcome.stalled {
            format!("stopped: no activity for {idle_secs}s")
        } else if outcome.timed_out {
            format!(
                "stopped at the {}s limit; see --stage-timeout",
                opts.stage_timeout.as_secs()
            )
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
        // cursor-agent's limit on one model says to switch. The message is cut short, so the whole
        // line it came from is looked at.
        let one_model = f.agent.binary == "cursor-agent"
            && out_of_usage.as_deref().is_some_and(|msg| {
                [
                    Some(msg),
                    Some(outcome.stderr.as_str()),
                    state.error_result_text(),
                    state.last_retry(),
                    Some(plain.as_str()),
                ]
                .into_iter()
                .flatten()
                .flat_map(str::lines)
                .filter(|line| line.trim().starts_with(msg))
                .any(|line| {
                    line.to_ascii_lowercase()
                        .contains("switch to a different model")
                })
            });
        // "Out of usage" is already said as such. Its result text must not displace stderr.
        let said = if out_of_usage.is_some() && !outcome.stderr.trim().is_empty() {
            failure_reason(&outcome.stderr, None)
        } else {
            said
        };
        // Printed when the stage line does not already explain the stop.
        let explained = out_of_usage.is_some() || outcome.timed_out || outcome.stalled;
        let reason = said.clone().filter(|_| !clean_finish && !explained);
        let reason_note = reason.as_ref().map(|reason| {
            let id = log.as_ref().and_then(|l| l.id());
            let hint = reason_hint(reason, f.agent.binary, files, id);
            printable(&format!("note: {} said: {reason}{hint}", f.agent.binary))
        });
        let signed_out = reason
            .as_deref()
            .is_some_and(|r| needs_sign_in(r, f.agent.binary));
        // Tool calls up to a limit, silence or a missing answer: it did work, on something.
        let cut_off_at_work = tool_calls > 0
            && out_of_usage.is_none()
            && (outcome.timed_out || outcome.stalled || ended_early);
        let stage_could_not_work_base = files == 0 && taken && !clean_finish && !cut_off_at_work;
        let third_party = f.agent.binary == "agy"
            && out_of_usage.as_deref().is_some_and(|m| {
                let m = m.to_ascii_lowercase();
                m.contains("third-party usage limit") || m.contains("third-party quota reached")
            });
        let own_model = state.usage_limit_model() == Some(ITS_OWN_MODEL);
        let limit_key = match state
            .usage_limit_model()
            .filter(|_| !own_model)
            .or(third_party.then_some("third-party"))
        {
            Some(family) => format!("{}:{family}", f.agent.binary),
            None if one_model || own_model => {
                format!("{}:{}", f.agent.binary, exact_model_key(model.as_deref()))
            }
            None => f.agent.binary.to_string(),
        };
        if let (Some(host), Some(unreachable)) = (&accept_host, accept_unavailable) {
            let secs = started.elapsed().as_secs();
            let times = relay_log::format_stage_times(agent_secs, check_secs);
            let repair_note = stage_note(after_review, current_repair);
            let _ = writeln!(
                w,
                "stage {stage}  {:<13}{repair_note} {}, {times}, {files} file(s) changed, acceptance: UNAVAILABLE ({})",
                f.agent.binary,
                printable(&how),
                printable(&unreachable),
            );
            if let Some(note) = &reason_note {
                let _ = writeln!(w, "{note}");
            }
            let settings = note_settings(
                w,
                &wt.repo,
                settings_before.as_ref(),
                "this stage",
                &mut settings_changed,
            );
            if let Some(log) = log.as_mut() {
                let mut info = json!({
                    "agent": f.agent.binary,
                    "model": model,
                    "how": how,
                    "reason": reason,
                    "exit": outcome.exit,
                    "timed_out": outcome.timed_out,
                    "stalled": outcome.stalled,
                    "ended_early": ended_early,
                    "result_error": result_error,
                    "tool_calls": tool_calls,
                    "last_action": last_action,
                    "secs": secs,
                    "agent_secs": agent_secs,
                    "check_secs": check_secs,
                    "files": files,
                    "accepted": false,
                    "accept_timed_out": false,
                    "accept_unavailable": unreachable,
                    "changed_paths": changed_paths,
                    "error_text": said,
                    "usage_limit": out_of_usage.as_deref(),
                    "out_of_usage": out_of_usage.is_some(),
                    "resets_at": resets_at,
                    "settled": format!("{settled:?}"),
                    "settle_note": settle_note,
                    "ignored_new": Vec::<String>::new(),
                    "settings_changed": settings,
                });
                note_needs_sign_in(&mut info, signed_out, f.agent.binary);
                note_could_not_work(&mut info, stage_could_not_work_base);
                note_after_review(&mut info, after_review);
                if let (Some((round, max)), Some(obj)) = (current_repair, info.as_object_mut()) {
                    obj.insert("repair".to_string(), json!(round));
                    obj.insert("repair_max".to_string(), json!(max));
                }
                log.stage(stage, &outcome.stdout, &outcome.stderr, "", info);
                if out_of_usage.is_some() {
                    exhausted.insert(
                        limit_key.clone(),
                        ExhaustedAgent {
                            chain_index: Some(index),
                            resets_at,
                            message: out_of_usage.clone(),
                        },
                    );
                    log.set("exhausted", exhausted_json(&exhausted));
                }
            }
            // A round after a review that cannot be checked has failed: the accepted work stays.
            if accepted_commit.is_some() {
                break;
            }
            return finish_remote_unavailable(w, &wt, host, &unreachable, &mut log);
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
            let repair_note = stage_note(after_review, current_repair);
            let _ = writeln!(
                w,
                "stage {stage}  {:<13}{repair_note} {}, {times}, {files} file(s) changed, acceptance: {label}",
                f.agent.binary,
                printable(&how),
            );
            let settings = note_settings(
                w,
                &wt.repo,
                settings_before.as_ref(),
                "this stage",
                &mut settings_changed,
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
                    "changed_paths": changed_paths,
                    "error_text": said,
                    "ended_early": ended_early,
                    "result_error": result_error,
                    "tool_calls": tool_calls,
                    "last_action": last_action,
                    "secs": secs,
                    "agent_secs": agent_secs,
                    "check_secs": check_secs,
                    "files": files,
                    "accepted": false,
                    "accept_timed_out": false,
                    "usage_limit": out_of_usage.as_deref(),
                    "out_of_usage": out_of_usage.is_some(),
                    "resets_at": resets_at,
                    "settled": format!("{settled:?}"),
                    "settle_note": settle_note,
                    "ignored_new": Vec::<String>::new(),
                    "settings_changed": settings,
                });
                note_needs_sign_in(&mut info, signed_out, f.agent.binary);
                note_could_not_work(&mut info, stage_could_not_work_base);
                note_after_review(&mut info, after_review);
                if let (Some((round, max)), Some(obj)) = (current_repair, info.as_object_mut()) {
                    obj.insert("repair".to_string(), json!(round));
                    obj.insert("repair_max".to_string(), json!(max));
                }
                log.stage(stage, &outcome.stdout, &outcome.stderr, &accept_out, info);
                if out_of_usage.is_some() {
                    exhausted.insert(
                        limit_key.clone(),
                        ExhaustedAgent {
                            chain_index: Some(index),
                            resets_at,
                            message: out_of_usage.clone(),
                        },
                    );
                    log.set("exhausted", exhausted_json(&exhausted));
                }
            }
            if taken && !wt.status_lines().is_empty() {
                wt.restore_after_check(&untracked_before);
            }
            return finish_interrupted(w, &wt, &mut log, code, accepted_commit.as_deref());
        }
        let accept_changed: Vec<String> = if taken && !opts.unchecked {
            wt.status_lines()
                .iter()
                .filter(|l| !status_before.contains(l) && !wt.is_link(status_path(l)))
                .map(|l| status_path(l).to_string())
                .collect()
        } else {
            Vec::new()
        };
        let mut nested: Vec<String> = status_before
            .iter()
            .map(|l| status_path(l).to_string())
            .collect();
        nested.extend(written_unseen);
        // Passing on files that are not on the relay branch is not a result the user can keep.
        let stage_accepted =
            !opts.unchecked && matches!(&accept_outcome, Some(o) if o.exit == Some(0)) && taken;
        let prev_accept_timed_out = accept_timed_out;
        let prev_accept_ended = accept_ended.clone();
        let prev_acceptance_output = std::mem::take(&mut acceptance_output);
        accept_timed_out =
            !opts.unchecked && !stage_accepted && matches!(&accept_outcome, Some(o) if o.timed_out);
        let accept_exit = accept_outcome.as_ref().and_then(|o| o.exit);
        accept_ended = if opts.unchecked || marker_failure.is_some() {
            None
        } else {
            match (&accept_outcome, &accept_start_error) {
                (Some(o), _) => Some(check_ended(o, opts.accept_timeout)),
                (None, Some(err)) => Some(format!("could not run ({})", printable(err))),
                (None, None) => None,
            }
        };
        acceptance_output = if opts.unchecked {
            String::new()
        } else if let Some(msg) = &marker_failure {
            msg.clone()
        } else {
            match (accept_outcome, &accept_start_error) {
                (Some(o), _) => o.output(),
                (None, Some(err)) => format!("could not run ({})", printable(err)),
                (None, None) => String::new(),
            }
        };
        // In an unchecked run, a branch left aside holds none of this stage's work on the relay branch.
        last_taken = taken && !(opts.unchecked && matches!(settled, Settled::LeftAside(_)));
        last_settle_note = settle_note.clone();
        stage_sign_ins.push((f.agent.binary, signed_out));
        last_accept_passed = stage_accepted;
        // A remote check ran on the relay branch, not on the work that was not taken.
        let checked_untaken = !taken && accept_host.is_none();
        passed_not_taken = (checked_untaken && accept_exit == Some(0)).then(|| {
            (
                settle_note.clone().unwrap_or_default(),
                matches!(settled, Settled::CommitFailed(_)),
            )
        });
        let secs = started.elapsed().as_secs();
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
                limit_in_words(&spoken, stderr)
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
        // out (it then proves nothing). On a follow-up whose check already passed on the
        // carried-over work, a pass with no file change since the follow-up proves nothing either.
        // A stage cut off by a usage limit never settles.
        let only_brought_in = brought_in.as_ref().is_some_and(|b| b.conflicts.is_empty());
        let no_followup_change = followup_already_passes
            && stage_accepted
            && branch_diff_from_start_empty(&wt, followup_diff_base)
            && !(only_brought_in && clean_finish);
        let pass_shows_nothing = !opts.unchecked
            && stage_accepted
            && out_of_usage.is_none()
            && (((base_passes || carried_passes || followup_already_passes) && !clean_finish)
                || no_followup_change);
        unproven = pass_shows_nothing.then(|| (f.agent.binary, how.clone()));
        unproven_no_followup_change = pass_shows_nothing && no_followup_change;
        let stage_not_checked = opts.unchecked
            && last_taken
            && clean_finish
            && out_of_usage.is_none()
            && !branch_unchanged(&wt, normalized.as_deref(), None);
        not_checked_settled = stage_not_checked;
        accepted = !opts.unchecked
            && stage_accepted
            && out_of_usage.is_none()
            && !out_of_usage_passed
            && !pass_shows_nothing;
        if accepted || stage_not_checked {
            ended_out_of_usage = None;
        }
        let verdict = if opts.unchecked {
            "not checked".to_string()
        } else if pass_shows_nothing {
            format!("PASSED, but it also passed {}", passed_before(base_passes))
        } else if stage_accepted {
            "PASSED".to_string()
        } else if passed_not_taken.is_some() {
            "PASSED, but the work is not on the relay branch".to_string()
        } else if accept_timed_out {
            format!(
                "FAILED (stopped at the {}s limit; see --accept-timeout)",
                opts.accept_timeout.as_secs()
            )
        } else if let Some(err) = &accept_start_error {
            format!("could not run ({})", printable(err))
        } else {
            "FAILED".to_string()
        };
        let limit_note = if let Some(l) = out_of_usage.as_deref() {
            format!("  (out of usage: \"{}\")", printable(l))
        } else if let Some(l) = limit.as_deref() {
            format!("  (looks like a usage limit: \"{}\")", printable(l))
        } else {
            String::new()
        };
        let repair_note = stage_note(after_review, current_repair);
        let times = relay_log::format_stage_times(agent_secs, check_secs);
        let _ = writeln!(
            w,
            "stage {stage}  {:<13}{repair_note} {}, {times}, {files} file(s) changed, acceptance: {verdict}{limit_note}",
            f.agent.binary,
            printable(&how),
        );
        let name = f.agent.binary;
        if let Some(note) = &reason_note {
            let _ = writeln!(w, "{note}");
        }
        if !opts.unchecked {
            if accept_exit.is_some() {
                any_stage_checked = true;
            }
            let is_same = if !stage_accepted
                && !accept_timed_out
                && accept_start_error.is_none()
                && matches!(accept_exit, Some(c) if c != 0 && c != 126 && c != 127)
            {
                match (&untouched_check, same_check_key(&acceptance_output)) {
                    (Some((base_key, base_line)), Some(stage_key)) if stage_key == *base_key => {
                        Some(base_line.clone())
                    }
                    _ => None,
                }
            } else {
                None
            };
            last_check_same = is_same;
            // An agent that changed nothing cannot change what the check prints.
            if last_check_same.is_some() && files > 0 {
                same_check_noted = true;
            }
            check_cannot_run = if taken
                && !stage_accepted
                && !accept_timed_out
                && accept_start_error.is_none()
                && accept_exit == Some(127)
            {
                match &pre_exit_127 {
                    Some((pre_key, pre_line)) if same_check_key(&acceptance_output) == *pre_key => {
                        Some(pre_line.clone())
                    }
                    _ => None,
                }
            } else {
                None
            };
        }
        let stage_could_not_work = stage_could_not_work_base && !stage_accepted;
        if stage_could_not_work {
            let why = match &out_of_usage {
                Some(message) => format!("out of usage: {message}"),
                None => reason.clone().unwrap_or_else(|| how.clone()),
            };
            could_not_work.retain(|(i, _, _)| *i != index);
            could_not_work.push((index, could_not_work_label(&chain, index, name), why));
        } else {
            some_stage_worked = true;
            worked_in_this_run = true;
        }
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
        let ignored_now = ignored_entries(&wt.path);
        // git lists the files of such a directory beside it: they go with it, also when it was
        // there before (the first check made it).
        let caches: Vec<&String> = ignored_now
            .iter()
            .filter(|entry| ignores_itself(&wt.path, entry))
            .collect();
        let ignored_new: Vec<String> = ignored_now
            .difference(&ignored_before)
            .filter(|entry| {
                !caches.iter().any(|cache| entry.starts_with(cache.as_str()))
                    && !is_tool_cache_path(entry)
            })
            .cloned()
            .collect();
        if !ignored_new.is_empty() {
            let shown: Vec<String> = ignored_new.iter().take(4).map(|p| printable(p)).collect();
            let _ = writeln!(
                w,
                "note: {} ignored by .gitignore ({}{}): not on the relay branch, so `git merge` will not bring {}",
                if ignored_new.len() == 1 { "1 new path is" } else { "new paths are" },
                shown.join(", "),
                if ignored_new.len() > 4 { ", ..." } else { "" },
                if ignored_new.len() == 1 { "it" } else { "them" },
            );
        }
        let settings = note_settings(
            w,
            &wt.repo,
            settings_before.as_ref(),
            "this stage",
            &mut settings_changed,
        );
        let mut off_branch = Vec::new();
        if !nested.is_empty() {
            let thanks = if opts.unchecked {
                ""
            } else {
                "; the acceptance command may have passed only thanks to them"
            };
            off_branch.push(format!(
                "edits inside {} (a submodule or nested repository) are not on the relay branch{thanks}",
                some_of(&nested)
            ));
        }
        last_nested = nested;
        if !accept_changed.is_empty() {
            // Or the next checkpoint would commit them as the next agent's work, a run that ends
            // here would carry them into a resume, and an accepted one would never be cleaned.
            wt.restore_after_check(&untracked_before);
            let left: Vec<String> = wt
                .status_lines()
                .into_iter()
                .filter(|l| !wt.is_link(status_path(l)))
                .collect();
            let restored = !left
                .iter()
                .any(|l| accept_changed.iter().any(|c| c == status_path(l)));
            off_branch.push(format!(
                "the acceptance command changed files that are not on the relay branch: {}{}",
                some_of(&accept_changed),
                if restored { "; they were restored" } else { "" }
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
                "reason": reason,
                "exit": outcome.exit,
                "timed_out": outcome.timed_out,
                "stalled": outcome.stalled,
                "ended_early": ended_early,
                "result_error": result_error,
                "tool_calls": tool_calls,
                "last_action": last_action,
                "secs": secs,
                "agent_secs": agent_secs,
                "check_secs": check_secs,
                "files": files,
                "accepted": if opts.unchecked {
                    false
                } else {
                    stage_accepted && !pass_shows_nothing
                },
                "unproven": pass_shows_nothing,
                "accept_timed_out": accept_timed_out,
                "changed_paths": changed_paths,
                "error_text": said,
                "usage_limit": limit,
                "out_of_usage": out_of_usage.is_some(),
                "resets_at": resets_at,
                "settled": format!("{settled:?}"),
                "settle_note": settle_note,
                "passed_not_taken": passed_not_taken.is_some(),
                "ignored_new": ignored_new,
                "settings_changed": settings,
            });
            if opts.unchecked {
                if let Some(obj) = info.as_object_mut() {
                    obj.insert("not_checked".to_string(), json!(true));
                }
            }
            note_needs_sign_in(&mut info, signed_out, f.agent.binary);
            note_could_not_work(&mut info, stage_could_not_work);
            note_after_review(&mut info, after_review);
            if let (Some((round, max)), Some(obj)) = (current_repair, info.as_object_mut()) {
                obj.insert("repair".to_string(), json!(round));
                obj.insert("repair_max".to_string(), json!(max));
            }
            if let (Some(err), Some(obj)) = (&accept_start_error, info.as_object_mut()) {
                obj.insert("accept_error".to_string(), json!(err));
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
            // An entry that names the running model in full is out as well.
            if let Some(running) = state.model().filter(|_| own_model) {
                exhausted.insert(
                    format!("{}:{}", f.agent.binary, exact_model_key(Some(running))),
                    ExhaustedAgent {
                        chain_index: None,
                        resets_at,
                        message: out_of_usage.clone(),
                    },
                );
            }
            exhausted.insert(
                limit_key,
                ExhaustedAgent {
                    chain_index: Some(index),
                    resets_at,
                    message: out_of_usage.clone(),
                },
            );
            if let Some(log) = log.as_mut() {
                log.set("exhausted", exhausted_json(&exhausted));
            }
        }
        last_stage_summary = Some((f.agent.binary, how.clone(), outcome.stdout.clone()));
        last_stage_clean = clean_finish;
        if accepted || stage_not_checked {
            accepted_off_branch = off_branch;
            accepted_early = ended_early;
            accepted_left = left_command;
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
        // One that used tools before its error did look at the task: the next agent hears of it.
        let used_tools = tool_calls > 0 && out_of_usage.is_none() && !signed_out;
        let empty_blocked = stage_could_not_work && !used_tools;
        let keep_previous = empty_blocked && previous.as_ref().is_some_and(|p| p.worked);
        // When an agent finished normally and changed files but the check failed, give the same
        // agent up to `--repair` more rounds before moving on.
        let do_repair = !opts.unchecked
            && opts.repair > 0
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
                how: None,
                changed: Some(changed_paths),
                error_text: None,
                worked: true,
            });
            continue;
        }
        // A stall on the last usable agent is one silent run, not a result. Ending without a final
        // answer is the same kind of miss. Try that agent once more. A time limit, an ordinary
        // failure, or a usage limit is not worth another run, and one retry is the cap.
        let mut is_last = chain[index + 1..].iter().all(|(later, model)| {
            let now = (clock.now_secs)();
            !is_usable_now(later.agent.binary, model.as_deref(), &exhausted, clock, now)
        });
        let retry_kind = (outcome.stalled || ended_early)
            && !accepted
            && !stage_not_checked
            && !pass_shows_nothing
            && taken
            && limit.is_none()
            && !retried;
        if is_last
            && retry_kind
            && picked_chain
            && last_taken
            && !worked_in_this_run
            && !could_not_work.is_empty()
            && next_picked_agent(&found, path_var, opts, &chain, &exhausted, clock).is_some()
        {
            is_last = false;
        }
        let retry = is_last && retry_kind;
        if retry {
            let why = if ended_early {
                "ended without a final answer"
            } else {
                "went silent"
            };
            let _ = writeln!(w, "note: {name} {why}; trying it once more");
            retried = true;
            current_repair = None;
            if keep_previous {
                acceptance_output = prev_acceptance_output;
                accept_ended = prev_accept_ended;
                accept_timed_out = prev_accept_timed_out;
            } else {
                previous = Some(PreviousRun {
                    name: name.to_string(),
                    outcome,
                    no_claim: ended_early,
                    out_of_usage: false,
                    accept_passed: stage_accepted,
                    how: (!clean_finish).then(|| how.clone()),
                    changed: Some(changed_paths),
                    error_text: said,
                    worked: !empty_blocked,
                });
            }
            continue;
        }
        // The top of the loop reviews it.
        if accepted && reviews.is_some() {
            if keep_previous {
                acceptance_output = prev_acceptance_output;
                accept_ended = prev_accept_ended;
                accept_timed_out = prev_accept_timed_out;
            } else {
                previous = Some(PreviousRun {
                    name: name.to_string(),
                    outcome,
                    no_claim: ended_early || result_error,
                    out_of_usage: false,
                    accept_passed: true,
                    how: (!clean_finish).then_some(how),
                    changed: Some(changed_paths),
                    error_text: said,
                    worked: !empty_blocked,
                });
            }
            continue;
        }
        if accepted || stage_not_checked || !taken {
            if keep_previous {
                acceptance_output = prev_acceptance_output;
            }
            // nothing usable to hand to the next agent: it would start from a worktree the relay
            // branch does not describe
            break;
        }
        let was_out_of_usage = out_of_usage.is_some();
        if keep_previous {
            acceptance_output = prev_acceptance_output;
            accept_ended = prev_accept_ended;
            accept_timed_out = prev_accept_timed_out;
        } else {
            previous = Some(PreviousRun {
                name: name.to_string(),
                outcome,
                no_claim: ended_early || result_error || was_out_of_usage,
                out_of_usage: was_out_of_usage,
                accept_passed: stage_accepted,
                how: (!clean_finish).then_some(how),
                changed: Some(changed_paths),
                error_text: said,
                worked: !empty_blocked,
            });
        }
        repairs_done = 0;
        current_repair = None;
        index += 1;
    }
    // The round after a review ended without an accepted stage: back to the accepted work.
    let mut went_back: Option<&str> = None;
    let mut not_put_back: Option<String> = None;
    if let (false, Some(commit), Some(reviews)) = (accepted, &accepted_commit, reviews.as_mut()) {
        // `after_stage` of the last review: the stage whose work this is.
        let stage = reviews.after_stage();
        if let Err(why) = relay_review::go_back(&wt, commit, stage) {
            not_put_back = Some(format!(
                "{why}; take the accepted work with: git merge --no-edit {commit}"
            ));
        }
        reviews.round_failed();
        went_back = Some(commit);
        accepted = true;
        unproven = None;
        ended_out_of_usage = None;
    }
    // Printed once, on the verdict. The stage line stays "acceptance: PASSED".
    let mut cautions: Vec<String> = Vec::new();
    let target_ref = went_back.unwrap_or(&wt.branch);
    let (remaining_open, kept_open) = if open_conflicts.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let open = relay_resume::filter_open_conflicts(&wt.repo, target_ref, &open_conflicts);
        let kept = open_conflicts
            .iter()
            .filter_map(|c| {
                if let Some(o) = open.iter().find(|o| o.path == c.path && o.kind == c.kind) {
                    Some(o.clone())
                } else if relay_resume::new_file_missing(&wt.repo, target_ref, c)
                    && !relay_resume::settled_with_branch(&wt.repo, target_ref, c)
                {
                    let mut c = c.clone();
                    c.missing = true;
                    Some(c)
                } else {
                    None
                }
            })
            .collect();
        (open, kept)
    };
    let marker_resume_id = if opts.unchecked {
        log.as_ref().and_then(RunLog::id)
    } else {
        None
    };
    let conflict_cautions = build_conflict_cautions(
        &wt.repo,
        target_ref,
        &open_conflicts,
        &remaining_open,
        marker_resume_id,
    );
    let origin_gone = if wt.bare {
        None
    } else {
        origin_base_gone_caution(
            &wt.repo,
            started_on.as_deref(),
            &origin_base,
            &wt.branch,
            target_ref,
        )
    };
    let origin_gone_caution = origin_gone.as_ref().map(|(c, _)| c.clone());
    let compare_line = origin_gone.as_ref().map(|(_, l)| l.clone());
    let undone_caution: Option<String> =
        brought_in
            .as_ref()
            .filter(|b| !b.undone.is_empty())
            .map(|b| {
                let shown: Vec<String> = b.undone.iter().map(|p| printable(p)).collect();
                format!(
                    "{} has undone the earlier work in: {}; this round started without it, so it is missing unless you asked for it again",
                    printable(&b.branch),
                    some_of(&shown)
                )
            });
    let only_waiting_left = {
        let now = (clock.now_secs)();
        !chain.is_empty()
            && chain.iter().all(|(f, model)| {
                let out = !is_usable_now(f.agent.binary, model.as_deref(), &exhausted, clock, now);
                let signed_out = stage_sign_ins
                    .iter()
                    .rev()
                    .find(|(agent, _)| *agent == f.agent.binary)
                    .is_some_and(|(_, s)| *s);
                out || signed_out
            })
    };
    if accepted {
        if base_passes {
            cautions.push(
                "the acceptance command already passes before any agent ran, so a pass will not show the task was done"
                    .to_string(),
            );
        }
        let no_change_only_brought_in = brought_in.as_ref().is_some_and(|b| b.conflicts.is_empty())
            && branch_diff_from_start_empty(&wt, normalized.as_deref());
        if let (true, Some(b)) = (no_change_only_brought_in, &brought_in) {
            cautions.push(only_new_commits_caution(&b.branch));
        } else if followup_already_passes {
            cautions.push(
                "the acceptance command already passed on the carried-over work, so a pass does not show that the follow-up was done"
                    .to_string(),
            );
        } else if carried_passes && from_unchecked {
            cautions.push(
                "the acceptance command already passed on the carried-over work and was never run without the change, so a pass may not show that the task was done"
                    .to_string(),
            );
        }
        cautions.extend(conflict_cautions.iter().cloned());
        if let Some(caution) = &undone_caution {
            cautions.push(caution.clone());
        }
        if let Some(caution) = &origin_gone_caution {
            cautions.push(caution.clone());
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
        if let Some(what) = accepted_left {
            cautions.push(format!(
                "the accepted stage left a command running in the background ({what}); it was stopped"
            ));
        }
        cautions.append(&mut accepted_off_branch);
        if !settings_changed.is_empty() {
            cautions.push(settings_sentence("this run", &settings_changed));
        }
        cautions.extend(not_put_back);
        cautions.extend(reviews.as_ref().and_then(|r| r.caution.clone()));
        // Relay's own commit of what checkout left modified is not the agent changing something.
        let unchanged = branch_unchanged(&wt, normalized.as_deref(), went_back);
        if unchanged {
            cautions.push(format!(
                "the acceptance command passed but no file differs from {}: the agent changed nothing, so `--accept` may not test this task",
                wt.base
            ));
            if let Some(log) = log.as_mut() {
                log.set("vacuous", json!(true));
            }
        }
    } else if opts.unchecked {
        if not_checked_settled {
            if is_followup && branch_diff_from_start_empty(&wt, followup_diff_base) {
                cautions.push(match &brought_in {
                    Some(b) if b.conflicts.is_empty() => only_new_commits_caution(&b.branch),
                    _ => "no file changed since you asked for more, so the follow-up is probably not done"
                        .to_string(),
                });
            }
            if let Some(what) = accepted_left {
                cautions.push(format!(
                    "the stage left a command running in the background ({what}); it was stopped"
                ));
            }
            cautions.append(&mut accepted_off_branch);
            if !settings_changed.is_empty() {
                cautions.push(settings_sentence("this run", &settings_changed));
            }
        } else if !last_nested.is_empty() {
            cautions.push(format!(
                "edits inside {} (a submodule or nested repository) are not on the relay branch",
                some_of(&last_nested)
            ));
        }
        let has_diff_unchecked = !branch_unchanged(&wt, normalized.as_deref(), None);
        if not_checked_settled || has_diff_unchecked {
            cautions.extend(conflict_cautions.iter().cloned());
        }
        if not_checked_settled || (last_taken && has_diff_unchecked && ended_out_of_usage.is_some())
        {
            if let Some(caution) = &undone_caution {
                cautions.push(caution.clone());
            }
            if let Some(caution) = &origin_gone_caution {
                cautions.push(caution.clone());
            }
        }
        if let Some(log) = log.as_mut() {
            if !open_conflicts.is_empty() {
                log.set(
                    "open_conflicts",
                    relay_resume::open_conflicts_json(&kept_open),
                );
            }
            if not_checked_settled {
                log.set("not_checked", json!(true));
            } else if let Some((agent, message, resets_at)) = &ended_out_of_usage {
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
            log.finish(false);
        }
        let (base, branch, work) = (&wt.base, &wt.branch, wt.path.display());
        let keep = if wt.bare {
            "Keep it (in the worktree of your branch):"
        } else {
            "Keep it: "
        };
        if not_checked_settled {
            let diff_count = branch_diff_files(&wt, normalized.as_deref()).len();
            if !cautions.is_empty() {
                let _ = writeln!(w, "\nCheck these first:");
                for caution in &cautions {
                    let _ = writeln!(w, "  - {caution}");
                }
                let _ = writeln!(w);
            } else {
                let _ = writeln!(w);
            }
            let (agent, final_answer) = match &last_stage_summary {
                Some((agent, _, text)) => (*agent, text.as_str()),
                None => ("the agent", ""),
            };
            let _ = writeln!(
                w,
                "Finished, NOT CHECKED: {agent} ended normally; {diff_count} file(s) differ. Nothing has shown yet that the work is right."
            );
            let shown = tail(printable(final_answer).trim(), 600);
            if !shown.is_empty() {
                let _ = writeln!(w, "{agent} said (its own claim):");
                for line in shown.lines() {
                    let _ = writeln!(w, "  | {line}");
                }
            }
            let _ = writeln!(w, "Review:  git diff {base}..{branch}");
            if let Some(cmp) = &compare_line {
                let _ = writeln!(w, "{cmp}");
            }
            let test_dir = work_dir.display().to_string();
            let test_dir = test_dir.trim_end_matches('/');
            let _ = writeln!(w, "Test it: run the project's tests in {test_dir}");
            let label = if wt.bare {
                "Keep it (in the worktree of your branch):"
            } else {
                "When it is right:"
            };
            if let Some(id) = log.as_ref().and_then(|l| l.id()) {
                let _ = writeln!(
                    w,
                    "If a test fails:  pipishrimp relay --resume {id} --detach --accept '<that test command>'"
                );
                let _ = writeln!(
                    w,
                    "{label} git merge --no-edit {branch} && pipishrimp relay-clean {id} --yes"
                );
                note_clean_takes_all(w, &log, went_on);
            } else {
                let _ = writeln!(w, "{label} git merge --no-edit {branch}");
            }
            note_change_it(w, &log);
            note_unsigned(w, &wt);
            note_merge_target(
                w,
                &wt,
                started_on.as_deref(),
                normalized.as_deref(),
                None,
                log.as_ref().and_then(|l| l.id()),
                bring_in_failed,
            );
            note_log(w, &log);
            return 3;
        }
        let has_diff = has_diff_unchecked;
        if !last_taken {
            let (agent, how) = match &last_stage_summary {
                Some((agent, how, _)) => (*agent, printable(how)),
                None => ("the agent", "did not finish".to_string()),
            };
            let note = last_settle_note.as_deref().unwrap_or_default();
            let why = printable(note.strip_prefix("note: ").unwrap_or(note));
            let _ = writeln!(
                w,
                "\nNot finished: {agent} {how}, but its work is not on {branch}: {why}"
            );
            if wt.path.is_dir() {
                let _ = writeln!(w, "Look in the worktree: {work}");
            }
            if has_diff {
                let _ = writeln!(
                    w,
                    "Review:  git diff {base}..{branch}   (what the stages before it left)"
                );
            }
            note_log(w, &log);
            note_continue(w, &log);
            return 1;
        }
        if !has_diff {
            let nobody_worked =
                last_nested.is_empty() && !some_stage_worked && !could_not_work.is_empty();
            if nobody_worked {
                let _ = writeln!(w);
                list_could_not_work(w, &could_not_work);
            } else {
                if last_nested.is_empty() {
                    let _ = writeln!(
                        w,
                        "\nNo agent changed a file, so there is nothing to review."
                    );
                } else {
                    let _ = writeln!(
                        w,
                        "\nNothing is on {branch}: the edits are inside {} (a submodule or nested repository) in the worktree {work}",
                        some_of(&last_nested)
                    );
                }
                if let Some((agent, _, final_answer)) = &last_stage_summary {
                    let shown = tail(printable(final_answer).trim(), 600);
                    if !shown.is_empty() {
                        let _ = writeln!(w, "{agent} said (its own claim):");
                        for line in shown.lines() {
                            let _ = writeln!(w, "  | {line}");
                        }
                    }
                }
            }
            note_log(w, &log);
            if nobody_worked {
                note_continue_or_wait(w, &log, opts, &exhausted, only_waiting_left, clock);
            } else if last_nested.is_empty() && last_stage_clean {
                note_ask_again(w, &log);
            } else {
                note_continue(w, &log);
            }
            return 1;
        }
        if let Some((agent, message, _)) = &ended_out_of_usage {
            let _ = writeln!(
                w,
                "\nNot finished: {agent} ran out of usage ({}).\n\
                 Review:  git diff {base}..{branch}",
                printable(message)
            );
            if let Some(cmp) = &compare_line {
                let _ = writeln!(w, "{cmp}");
            }
            let _ = writeln!(
                w,
                "{keep} git merge --no-edit {branch}   (worktree: {work})"
            );
            note_unsigned(w, &wt);
            for caution in &conflict_cautions {
                let _ = writeln!(w, "note: {caution}");
            }
            if let Some(caution) = &undone_caution {
                let _ = writeln!(w, "note: {caution}");
            }
            if let Some(caution) = &origin_gone_caution {
                let _ = writeln!(w, "note: {caution}");
            }
            note_log(w, &log);
            note_continue_or_wait(w, &log, opts, &exhausted, only_waiting_left, clock);
            return 1;
        }
        let (agent, how) = match &last_stage_summary {
            Some((agent, how, _)) => (*agent, printable(how)),
            None => ("the agent", "did not finish".to_string()),
        };
        let _ = writeln!(
            w,
            "\nNot finished: {agent} {how}. Its work is on {branch}, not checked."
        );
        for caution in &conflict_cautions {
            let _ = writeln!(w, "note: {caution}");
        }
        note_log(w, &log);
        note_continue(w, &log);
        return 1;
    }
    if !accepted && !branch_unchanged(&wt, normalized.as_deref(), went_back) {
        cautions.extend(conflict_cautions.iter().cloned());
    }
    if !accepted
        && ((last_accept_passed && ended_out_of_usage.is_some())
            || (passed_not_taken.is_none() && unproven.is_some()))
    {
        if let Some(caution) = &undone_caution {
            cautions.push(caution.clone());
        }
        if let Some(caution) = &origin_gone_caution {
            cautions.push(caution.clone());
        }
    }
    if let Some(log) = log.as_mut() {
        if !open_conflicts.is_empty() {
            log.set(
                "open_conflicts",
                relay_resume::open_conflicts_json(&kept_open),
            );
        }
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
        if let Some((agent, how)) = unproven.as_ref().filter(|_| !accepted) {
            log.set("unproven", json!({"agent": agent, "how": how}));
        }
        if !cautions.is_empty() {
            log.set("cautions", json!(cautions.clone()));
        }
        log.finish(accepted);
    }
    let (base, branch, work) = (&wt.base, &wt.branch, wt.path.display());
    let keep = if wt.bare {
        "Keep it (in the worktree of your branch):"
    } else {
        "Keep it: "
    };
    if accepted {
        if cautions.is_empty() {
            let _ = writeln!(w, "\nAccepted. Review:  git diff {base}..{branch}");
            if let Some(cmp) = &compare_line {
                let _ = writeln!(w, "{cmp}");
            }
            let _ = writeln!(
                w,
                "{keep} git merge --no-edit {branch}   (worktree: {work})"
            );
        } else {
            let _ = writeln!(w, "\nAccepted, but check these first:");
            for caution in &cautions {
                let _ = writeln!(w, "  - {caution}");
            }
            let _ = writeln!(w, "Review:  git diff {base}..{branch}");
            if let Some(cmp) = &compare_line {
                let _ = writeln!(w, "{cmp}");
            }
            let _ = writeln!(
                w,
                "{keep} git merge --no-edit {branch}   (worktree: {work})"
            );
        }
        note_after_merge(w, &log);
        note_clean_takes_all(w, &log, went_on);
        note_change_it(w, &log);
        note_unsigned(w, &wt);
        note_merge_target(
            w,
            &wt,
            started_on.as_deref(),
            normalized.as_deref(),
            went_back,
            log.as_ref().and_then(|l| l.id()),
            bring_in_failed,
        );
        note_log(w, &log);
        0
    } else if let (true, Some((agent, message, _))) = (last_accept_passed, &ended_out_of_usage) {
        let _ = writeln!(
            w,
            "\nNot finished: {agent} ran out of usage ({}). The acceptance command passes, but the task may be incomplete.\n\
             Review:  git diff {base}..{branch}",
            printable(message)
        );
        if let Some(cmp) = &compare_line {
            let _ = writeln!(w, "{cmp}");
        }
        let _ = writeln!(
            w,
            "{keep} git merge --no-edit {branch}   (worktree: {work})"
        );
        note_unsigned(w, &wt);
        if !branch_unchanged(&wt, normalized.as_deref(), went_back) {
            for caution in &conflict_cautions {
                let _ = writeln!(w, "note: {caution}");
            }
        }
        if let Some(caution) = &undone_caution {
            let _ = writeln!(w, "note: {caution}");
        }
        if let Some(caution) = &origin_gone_caution {
            let _ = writeln!(w, "note: {caution}");
        }
        note_log(w, &log);
        note_continue_or_wait(w, &log, opts, &exhausted, only_waiting_left, clock);
        1
    } else if let Some((why, commit_failed)) = &passed_not_taken {
        let _ = writeln!(
            w,
            "\nNot accepted: `{}` passed, but the work is not on {branch}.\n{why}",
            opts.accept
        );
        if *commit_failed {
            let _ = writeln!(w, "The files are in the worktree: {work}");
        } else {
            let _ = writeln!(w, "Branch and worktree were kept: {branch} ({work})");
        }
        note_log(w, &log);
        note_continue(w, &log);
        1
    } else if let Some((agent, how)) = &unproven {
        let no_change_followup = unproven_no_followup_change && how == "finished";
        if no_change_followup {
            let _ = writeln!(
                w,
                "\nNot finished: {agent} changed no file, so what you asked for was not done (the check passes, but it passed before that too).\n\
                 Review:  git diff {base}..{branch}"
            );
        } else {
            let _ = writeln!(
                w,
                "\nNot finished: {agent} {}. The acceptance command passes, but it also passed {when}.\n\
                 Review:  git diff {base}..{branch}",
                printable(how),
                when = passed_before(base_passes)
            );
        }
        if let Some(cmp) = &compare_line {
            let _ = writeln!(w, "{cmp}");
        }
        let _ = writeln!(
            w,
            "{keep} git merge --no-edit {branch}   (worktree: {work})"
        );
        note_unsigned(w, &wt);
        if !branch_unchanged(&wt, normalized.as_deref(), went_back) {
            for caution in &conflict_cautions {
                let _ = writeln!(w, "note: {caution}");
            }
        }
        if let Some(caution) = &undone_caution {
            let _ = writeln!(w, "note: {caution}");
        }
        if let Some(caution) = &origin_gone_caution {
            let _ = writeln!(w, "note: {caution}");
        }
        note_log(w, &log);
        if no_change_followup {
            note_ask_again(w, &log);
        } else {
            note_continue(w, &log);
        }
        1
    } else if let Some(line) = check_cannot_run
        .as_ref()
        .filter(|_| some_stage_worked || could_not_work.is_empty())
    {
        let has_diff = !branch_unchanged(&wt, normalized.as_deref(), went_back);
        let _ = writeln!(
            w,
            "\nThe check cannot run here (exit 127): {line}. The work has not been checked."
        );
        if has_diff {
            let _ = writeln!(w, "Review:  git diff {base}..{branch}");
            for caution in &conflict_cautions {
                let _ = writeln!(w, "note: {caution}");
            }
        }
        note_log(w, &log);
        if let Some(id) = log.as_ref().and_then(RunLog::id) {
            let _ = writeln!(
                w,
                "Continue:  pipishrimp relay --resume {id} --detach --accept '<a command that works>'"
            );
        }
        1
    } else {
        let has_diff = !branch_unchanged(&wt, normalized.as_deref(), went_back);
        let no_agent_worked = !some_stage_worked && !could_not_work.is_empty();
        let cannot_run_line = if any_stage_checked {
            check_cannot_run.as_deref()
        } else {
            pre_exit_127.as_ref().map(|(_, line)| line.as_str())
        };
        if no_agent_worked && !has_diff {
            let _ = writeln!(w, "\nNo stage passed `{}`.", opts.accept);
        } else {
            let _ = writeln!(
                w,
                "\nNo stage passed `{}`. The work so far is on {branch} ({work}) for you to inspect.",
                opts.accept
            );
        }
        if has_diff {
            let _ = writeln!(w, "Review:  git diff {base}..{branch}");
        }
        let last = tail(printable(&acceptance_output).trim(), 600);
        if no_agent_worked {
            // The check's output says nothing new when no agent got to work.
            list_could_not_work(w, &could_not_work);
            if accept_timed_out {
                let _ = writeln!(
                    w,
                    "The check did not finish within {}s, so nothing is known about the work.",
                    opts.accept_timeout.as_secs()
                );
            } else if let Some(line) = cannot_run_line {
                let _ = writeln!(w, "The check cannot run here either (exit 127): {line}");
            } else {
                let _ = writeln!(w, "The acceptance command still fails.");
            }
        } else {
            if accept_timed_out {
                let _ = writeln!(
                    w,
                    "The check did not finish within {}s, so nothing is known about the work.",
                    opts.accept_timeout.as_secs()
                );
            }
            if !last.trim().is_empty() {
                let _ = writeln!(w, "The acceptance command's last output:");
                for line in last.trim().lines() {
                    let _ = writeln!(w, "  | {line}");
                }
            }
        }
        if let Some(line) = last_check_same.as_ref().filter(|_| same_check_noted) {
            let _ = writeln!(
                w,
                "note: the check says the same as before any agent worked. Read the change to see which it is: the work misses something, or the check is wrong: {line}"
            );
        }
        if has_diff {
            for caution in &conflict_cautions {
                let _ = writeln!(w, "note: {caution}");
            }
        }
        if !no_agent_worked || has_diff {
            note_change_it(w, &log);
        }
        note_log(w, &log);
        if no_agent_worked || ended_out_of_usage.is_some() {
            let mut line_buf = Vec::new();
            note_continue_or_wait(
                &mut line_buf,
                &log,
                opts,
                &exhausted,
                only_waiting_left,
                clock,
            );
            let mut continue_line = String::from_utf8_lossy(&line_buf).into_owned();
            if no_agent_worked && cannot_run_line.is_some() {
                if let Some(id) = log.as_ref().and_then(RunLog::id) {
                    let marker = format!("--resume {id}");
                    if let Some(pos) = continue_line.find(&marker) {
                        continue_line
                            .insert_str(pos + marker.len(), " --accept '<a command that works>'");
                    }
                }
            }
            let _ = write!(w, "{continue_line}");
        } else {
            note_continue(w, &log);
        }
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
            limit_in_words(&spoken, "").as_deref(),
            Some("you have reached your usage limit")
        );
    }

    fn script(dir: &Path, name: &str, body: &str) {
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn repo() -> tempfile::TempDir {
        pipishrimp_core::external::keep_worktrees_in_temp();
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
            unchecked: false,
            chain_from: None,
            picked_note: None,
            codex_note: None,
            agy_note: None,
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
            review: None,
            review_rounds: DEFAULT_REVIEW_ROUNDS,
            detached: false,
        }
    }

    #[test]
    fn a_stash_entry_is_ours_under_the_label_of_old_and_new_git() {
        let r = repo();
        std::fs::write(r.path().join("state.txt"), "wip").unwrap();
        let sha = |label: &str| {
            let id = ["-c", "user.name=a", "-c", "user.email=a@b"];
            let made = git(r.path(), &[&id[..], &["stash", "create", label]].concat());
            let sha = made.trim().to_string();
            git(
                r.path(),
                &[&id[..], &["stash", "store", "-m", label, sha.as_str()]].concat(),
            );
            sha
        };
        let short = sha("WIP on 12-3-0: abc start");
        let full = sha("On relay/12-3-0: mine");
        sha("WIP on 12-3-01: abc start");
        sha("WIP on main: relay/12-3-0: no");
        let mut found = stashed_since(r.path(), &[], "relay/12-3-0");
        found.sort();
        let mut want = vec![short, full];
        want.sort();
        assert_eq!(found, want);
    }

    #[test]
    fn work_an_agent_leaves_in_git_stash_is_named_and_kept() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            &format!(
                "echo \"$2\" > {}/prompt.txt; echo wip > state.txt; git -c user.name=a -c user.email=a@b stash -q; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let r = repo();
        let o = opts(r.path(), &["agy"], Duration::from_secs(60));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        let sha = git(r.path(), &["rev-parse", "refs/stash"]);
        let note = format!(
            "note: agy left work in git stash: git stash show -p {}",
            sha.trim()
        );
        assert!(text.contains(&note), "{text}");
        let prompt = std::fs::read_to_string(rec.path().join("prompt.txt")).unwrap();
        assert!(prompt.contains(STASH_NOTE), "{prompt}");
    }

    #[test]
    fn a_resume_names_the_work_the_old_run_left_in_git_stash() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "echo wip > state.txt; git -c user.name=a -c user.email=a@b stash -q",
        );
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let sha = git(r.path(), &["rev-parse", "refs/stash"]);
        let mut req = resume_req(&id, r.path(), logs.path());
        req.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        let code = run_resume(&mut out, bin.path().as_os_str(), &req);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        let note = format!(
            "note: the earlier run {id} left work in git stash: git stash show -p {}",
            sha.trim()
        );
        assert!(text.contains(&note), "{text}");
    }

    #[test]
    fn a_resume_names_what_the_old_agent_stashes_after_the_resume_started() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            &format!("pwd > {}/old; echo x > kept.txt", rec.path().display()),
        );
        // Stands in for the old agent, still working in the old worktree.
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "old=$(cat {}/old); echo wip > \"$old/state.txt\"; git -C \"$old\" -c user.name=a -c user.email=a@b stash -q; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut req = resume_req(&id, r.path(), logs.path());
        req.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        let code = run_resume(&mut out, bin.path().as_os_str(), &req);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        let sha = git(r.path(), &["rev-parse", "refs/stash"]);
        let note = format!("left work in git stash: git stash show -p {}", sha.trim());
        assert_eq!(text.matches(&note).count(), 1, "{text}");
    }

    #[test]
    fn a_submodule_that_is_not_checked_out_is_named_and_files_written_there_are_cautioned() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "echo x > sub/file.txt; echo fixed > state.txt",
        );
        let r = repo();
        let head = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();
        let link = format!("160000,{head},sub");
        git(r.path(), &["update-index", "--add", "--cacheinfo", &link]);
        git(r.path(), &["commit", "-q", "-m", "submodule"]);
        let o = opts(r.path(), &["agy"], Duration::from_secs(60));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("submodules are not checked out in the relay worktree (sub)"),
            "{text}"
        );
        assert!(
            text.contains("edits inside sub (a submodule or nested repository) are not on"),
            "{text}"
        );
    }

    #[test]
    fn what_is_printed_has_no_escapes_or_control_characters_and_keeps_indentation() {
        assert_eq!(
            printable("\u{1b}[31m  red\u{1b}[0m\r\n\told\r\tnew\u{7}\u{8}"),
            "  red\n\tnew  "
        );
    }

    #[test]
    fn a_record_that_cannot_be_created_is_said_so() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        // A file where the directory of the records should be.
        o.log_root = Some(r.path().join("state.txt"));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("note: this run is not recorded ("), "{text}");
    }

    #[test]
    fn a_bare_repository_gets_no_note_about_uncommitted_changes() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let bare = tempfile::tempdir().unwrap();
        git(
            r.path(),
            &["clone", "-q", "--bare", ".", &bare.path().to_string_lossy()],
        );
        let o = opts(bare.path(), &["agy"], Duration::from_secs(60));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(!text.contains("uncommitted changes"), "{text}");
        assert!(
            text.contains("Keep it (in the worktree of your branch): git merge --no-edit relay/"),
            "{text}"
        );
    }

    #[test]
    fn an_empty_acceptance_command_is_refused_before_any_agent_starts() {
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.accept = " \n".into();
        let mut out = Vec::new();
        let code = run(&mut out, std::ffi::OsStr::new(""), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 2, "{text}");
        assert!(text.contains("the acceptance command is empty"), "{text}");
    }

    #[test]
    fn files_modified_right_after_checkout_are_not_an_agents_work() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        std::fs::write(r.path().join("notes.txt"), "a\r\n").unwrap();
        git(r.path(), &["-c", "core.autocrlf=false", "add", "notes.txt"]);
        std::fs::write(r.path().join(".gitattributes"), "*.txt text\n").unwrap();
        git(r.path(), &["add", ".gitattributes"]);
        git(r.path(), &["commit", "-q", "-m", "crlf"]);
        // An old mtime makes git read the file again, whatever the clock says.
        script(
            &r.path().join(".git/hooks"),
            "post-checkout",
            "[ ! -f notes.txt ] || touch -t 200001010000 notes.txt",
        );
        let o = opts(r.path(), &["agy"], Duration::from_secs(60));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("modified right after checkout (notes.txt)"),
            "{text}"
        );
        assert!(text.contains("1 file(s) changed"), "{text}");
        assert!(!text.contains("acceptance command changed files"), "{text}");
    }

    #[test]
    fn an_untracked_file_a_checkout_hook_made_is_not_committed() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        // One tracked file git reports as modified, beside the hook's untracked one.
        std::fs::write(r.path().join("notes.txt"), "a\r\n").unwrap();
        git(r.path(), &["-c", "core.autocrlf=false", "add", "notes.txt"]);
        std::fs::write(r.path().join(".gitattributes"), "*.txt text\n").unwrap();
        git(r.path(), &["add", ".gitattributes"]);
        git(r.path(), &["commit", "-q", "-m", "crlf"]);
        script(
            &r.path().join(".git/hooks"),
            "post-checkout",
            "echo secret > .envrc; [ ! -f notes.txt ] || touch -t 200001010000 notes.txt",
        );
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        let branch = run_rec["branch"].as_str().unwrap();
        let files = git(r.path(), &["log", "--name-only", "--format=", branch]);
        assert!(!files.contains(".envrc"), "{files}");
    }

    #[test]
    fn an_agent_that_branches_from_the_base_past_relays_own_commit_is_adopted() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "git checkout -q -b mine HEAD~1 && echo fixed > state.txt && git -c user.name=a -c user.email=a@b commit -q -m x state.txt",
        );
        let r = repo();
        std::fs::write(r.path().join("notes.txt"), "a\r\n").unwrap();
        git(r.path(), &["-c", "core.autocrlf=false", "add", "notes.txt"]);
        std::fs::write(r.path().join(".gitattributes"), "*.txt text\n").unwrap();
        git(r.path(), &["add", ".gitattributes"]);
        git(r.path(), &["commit", "-q", "-m", "crlf"]);
        script(
            &r.path().join(".git/hooks"),
            "post-checkout",
            "[ ! -f notes.txt ] || touch -t 200001010000 notes.txt",
        );
        let o = opts(r.path(), &["agy"], Duration::from_secs(60));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("modified right after checkout"), "{text}");
        assert_eq!(code, 0, "{text}");
        assert!(!text.contains("are kept, in case"), "{text}");
    }

    #[test]
    fn an_interrupted_stage_counts_files_and_not_gits_warnings() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let pid_file = rec.path().join("agent.pid");
        script(
            bin.path(),
            "agy",
            &format!(
                "printf 'wip\\n' > state.txt; echo $$ > {}; exec sleep 30",
                pid_file.display()
            ),
        );
        let r = repo();
        // git now warns about line endings on stderr when it diffs state.txt.
        git(r.path(), &["config", "core.autocrlf", "true"]);
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let stop = StopFlag::new();
        let mut out = Vec::new();
        std::thread::scope(|s| {
            s.spawn(|| {
                wait_pid(&pid_file, Duration::from_secs(5));
                stop.request(130);
            });
            run_with_stop(&mut out, bin.path().as_os_str(), &o, &stop);
        });
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run_rec["stages"][0]["files"], 1, "{run_rec}");
    }

    #[test]
    fn a_lock_wait_begun_again_keeps_its_start() {
        let dir = tempfile::tempdir().unwrap();
        let mut wait = LockWait {
            dir: Some(dir.path().to_path_buf()),
            since: None,
            waited: Duration::ZERO,
        };
        wait.begin("host");
        let note = dir.path().join("lockwait.json");
        std::fs::write(&note, "first").unwrap();
        wait.begin("host");
        assert_eq!(std::fs::read_to_string(&note).unwrap(), "first");
    }

    #[test]
    fn the_skill_says_how_to_remove_a_worktree_with_submodules() {
        let skill = crate::skill_cmd::RELAY_SKILL;
        assert!(skill.contains("`pipishrimp relay-clean <id> --yes`"));
        assert!(skill.contains("would be lost with `git worktree remove --force`"));
        assert!(!skill.contains("add `--force`"));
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
        assert!(text.contains("s limit; see --stage-timeout"));
        let prompt = std::fs::read_to_string(rec.path().join("p.txt")).unwrap();
        assert!(!prompt.contains("This is stage"), "{prompt}");
        assert!(!prompt.contains("previous agent"), "{prompt}");
        assert!(!prompt.contains("did not finish normally"), "{prompt}");
        assert!(
            prompt.contains("Acceptance command: grep -q fixed state.txt"),
            "{prompt}"
        );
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
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains(needle), "{text}");
            if chain == ["claude"] {
                assert!(text.contains("`pipishrimp agents`"), "{text}");
                assert!(!text.contains("opencode"), "{text}");
            }
        }
    }

    #[test]
    fn a_stage_at_its_limit_names_it_and_continue_doubles_it() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "sleep 30");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_millis(1200));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("stopped at the 1s limit; see --stage-timeout"),
            "{text}"
        );
        let id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let line = format!("Continue:  pipishrimp relay --resume {id} --stage-timeout 2\n");
        assert!(text.contains(&line), "{text}");
    }

    #[test]
    fn a_failed_check_on_the_untouched_checkout_names_what_to_link() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        std::fs::write(r.path().join(".gitignore"), "node_modules\n.venv\n").unwrap();
        std::fs::create_dir(r.path().join("sub")).unwrap();
        std::fs::write(r.path().join("sub/a.txt"), "a\n").unwrap();
        git(r.path(), &["add", "-A"]);
        git(r.path(), &["commit", "-q", "-m", "more"]);
        std::fs::create_dir(r.path().join("node_modules")).unwrap();
        std::fs::create_dir(r.path().join("sub/.venv")).unwrap();
        let text = |accept: &str, link: &[&str]| {
            let mut o = opts(&r.path().join("sub"), &["agy"], Duration::from_secs(20));
            o.accept = accept.to_string();
            o.link = link.iter().map(|s| s.to_string()).collect();
            let mut out = Vec::new();
            run(&mut out, bin.path().as_os_str(), &o);
            String::from_utf8(out).unwrap()
        };
        let failed = text("false", &[]);
        for name in ["node_modules", "sub/.venv"] {
            let note =
                format!("note: {name} is not in the relay worktree; --link {name} links yours in");
            assert!(failed.contains(&note), "{failed}");
        }
        let linked = text("false", &["node_modules"]);
        assert!(!linked.contains("--link node_modules"), "{linked}");
        let passed = text("true", &[]);
        assert!(!passed.contains("links yours in"), "{passed}");
    }

    #[test]
    fn the_link_hint_quotes_a_name_and_leaves_out_one_with_a_comma() {
        assert_eq!(
            not_linked_note("my app's/node_modules"),
            r"note: my app's/node_modules is not in the relay worktree; --link 'my app'\''s/node_modules' links yours in"
        );
        assert_eq!(
            not_linked_note("a,b/.venv"),
            "note: a,b/.venv is not in the relay worktree"
        );
    }

    #[test]
    fn a_claude_sign_in_failure_names_the_variables_relay_does_not_pass() {
        let said = "Invalid API key · Please run /login";
        let hint = reason_hint_with(said, "claude", 0, Some("1-2-0"), |name| {
            name == "ANTHROPIC_API_KEY"
        });
        assert_eq!(
            hint,
            " (sign in to claude on this machine; relay does not pass ANTHROPIC_API_KEY on; claude needs its own saved login), then: pipishrimp relay --resume 1-2-0"
        );
        assert_eq!(
            reason_hint_with("Not logged in", "claude", 0, None, |_| false),
            " (sign in to claude on this machine)"
        );
        assert_eq!(
            reason_hint_with("Not logged in", "grok", 0, None, |_| true),
            " (sign in to grok on this machine)"
        );
    }

    #[test]
    fn signed_commits_get_a_line_about_squashing_after_the_merge_command() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        for sign in ["true", "false"] {
            let r = repo();
            git(r.path(), &["config", "commit.gpgsign", sign]);
            let mut out = Vec::new();
            let o = opts(r.path(), &["agy"], Duration::from_secs(20));
            assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
            let text = String::from_utf8(out).unwrap();
            assert_eq!(
                text.contains("relay's commits are unsigned; for one commit of your own (stops when something is staged): git diff --cached --quiet && git merge --squash relay/"),
                sign == "true",
                "{text}"
            );
        }
    }

    #[test]
    fn a_branch_without_a_commit_gets_no_squash_line() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo nothing to change");
        let r = repo();
        git(r.path(), &["config", "commit.gpgsign", "true"]);
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept = "true".to_string();
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("git merge --no-edit relay/"), "{text}");
        assert!(!text.contains("--squash"), "{text}");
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
        assert!(text.contains("acceptance: PASSED, but the work is not on the relay branch"));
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
    fn a_new_cache_that_ignores_itself_is_not_in_the_note() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "echo fixed > state.txt; mkdir -p .cache .old out; echo '*' > .cache/.gitignore; echo x > .cache/x; echo y > .old/y; echo doc > out/notes.md",
        );
        let r = repo();
        std::fs::write(r.path().join(".gitignore"), "out/\n").unwrap();
        git(r.path(), &["add", "-A"]);
        git(r.path(), &["commit", "-q", "-m", "ignore out"]);
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        // The run of the check before any agent makes `.old`.
        o.accept = format!(
            "mkdir -p .old; echo '*' > .old/.gitignore; echo x > .old/x; {}",
            o.accept
        );
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("1 new path is ignored"), "{text}");
        assert!(!text.contains(".cache") && !text.contains(".old"), "{text}");
    }

    #[test]
    fn changed_shared_git_settings_are_named_without_values() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "echo fixed > state.txt; git config user.email secret@example.com; echo x > \"$(git rev-parse --git-common-dir)/hooks/pre-push\"",
        );
        let r = repo();
        let o = opts(r.path(), &["agy"], Duration::from_secs(20));
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let text = String::from_utf8(out).unwrap();
        for when in ["this stage", "this run"] {
            let said = format!("changed during {when} (user.email, hooks/pre-push);");
            assert!(text.contains(&said), "{text}");
        }
        assert!(!text.contains("secret@example.com"), "{text}");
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
        let long = format!("{}END", "x".repeat(9000));
        let p = handoff_packet("T", "agy", 2, " a.py | 2 +-", &long, Some("claim"));
        assert!(p.starts_with("T\n"));
        assert!(p.contains("a.py | 2 +-") && p.contains("END") && p.len() < 4500);

        let empty = handoff_packet("T", "agy", 2, "", "nope", Some(""));
        assert!(empty.contains("finished and left no report"), "{empty}");
        assert!(!empty.contains("did not finish normally"), "{empty}");
        let blank = handoff_packet("T", "agy", 2, "", "nope", Some(" \n"));
        assert!(blank.contains("finished and left no report"), "{blank}");

        let missing = handoff_packet("T", "agy", 2, " a.py | 2 +-", &long, None);
        let stderr = format!("ignore-this-earlier-line\npermission {}\n", "y".repeat(400));
        let with_err = attach_last_error(missing, &stderr, None);
        assert!(with_err.contains("did not finish normally"), "{with_err}");
        assert!(
            with_err.contains("The agent's last error output:"),
            "{with_err}"
        );
        assert!(
            with_err.contains("Nobody can approve commands in this run: avoid the refused command and work with simple commands and your edit tools."),
            "{with_err}"
        );
        assert!(!with_err.contains("ignore-this-earlier-line"), "{with_err}");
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
            None,
        );
        assert!(plain_err.contains("compiler failed"), "{plain_err}");
        assert!(!plain_err.contains("Nobody can approve"), "{plain_err}");
    }

    /// The packet of a second stage after a failed check, with `facts`.
    fn packet(output: &str, claim: Option<&str>, facts: &PacketFacts<'_>) -> String {
        handoff_packet_with_facts(
            "T",
            "agy",
            2,
            " a.rs | 2 +-",
            output,
            claim,
            false,
            false,
            None,
            facts,
        )
    }

    #[test]
    fn a_packet_with_nothing_changed_does_not_point_at_committed_work() {
        let facts = PacketFacts {
            base: Some("abc123"),
            previous_changed: Some("(none)"),
            ..PacketFacts::default()
        };
        let p =
            handoff_packet_with_facts("T", "agy", 2, "", "nope", None, false, false, None, &facts);
        assert!(p.contains("(no file was changed)"), "{p}");
        assert!(!p.contains("already committed"), "{p}");
        assert!(!p.contains("Changed by the previous agent"), "{p}");
    }

    #[test]
    fn the_packet_names_the_check_and_how_it_ended() {
        let command = format!("cargo test {}", "x".repeat(1200));
        let facts = PacketFacts {
            accept: Some(&command),
            accept_remote: true,
            accept_ended: Some("exit code 101"),
            ..PacketFacts::default()
        };
        let p = packet("", Some("done"), &facts);
        assert!(p.contains("Acceptance command: cargo test xxx"), "{p}");
        assert!(p.contains("x (cut)\n") && !p.contains(&command), "{p}");
        assert!(p.contains("another machine and may not work here"), "{p}");
        assert!(p.contains("It ended: exit code 101"), "{p}");
        assert!(p.contains("(it printed nothing)"), "{p}");

        let outcome = |exit, timed_out| Outcome {
            exit,
            stdout: String::new(),
            stderr: String::new(),
            timed_out,
            cancelled: false,
            stalled: false,
        };
        let limit = Duration::from_secs(600);
        assert_eq!(check_ended(&outcome(Some(2), false), limit), "exit code 2");
        assert_eq!(
            check_ended(&outcome(None, false), limit),
            "killed by a signal"
        );
        assert_eq!(
            check_ended(&outcome(None, true), limit),
            "stopped at the 600 s limit"
        );
    }

    #[test]
    fn a_failure_far_above_the_end_of_the_output_is_kept() {
        let cargo_failure = "test relay::tests::keeps_order ... FAILED\n\
                             thread 'relay::tests::keeps_order' panicked at src/relay.rs:12:5:\n\
                             assertion `left == right` failed\n  left: 1\n right: 2\n";
        let passing: String = (0..300)
            .map(|i| format!("test core::tests::case_{i} ... ok\n"))
            .collect();
        let cargo = format!(
            "running 301 tests\n{passing}{cargo_failure}{passing}test result: ok. 300 passed; 0 failed"
        );
        let out = failed_output(&cargo);
        for part in [
            "keeps_order ... FAILED",
            "panicked at src/relay.rs:12:5",
            " right: 2",
        ] {
            assert!(out.contains(part), "{part}: {out}");
        }
        assert!(out.ends_with("300 passed; 0 failed"), "{out}");
        assert!(out.starts_with("[... "), "{out}");
        assert_eq!(out.matches("panicked at").count(), 1, "{out}");
        assert!(out.matches(" lines omitted ...]").count() >= 2, "{out}");
        assert!(out.len() < 6600, "{}", out.len());

        let follow_ups: String = (0..200)
            .map(|i| format!("src/b.ts({i},3): note: the expected type comes from this property\n"))
            .collect();
        let tsc = format!(
            "src/a.ts(4,7): error TS2322: Type 'string' is not assignable to type 'number'.\n{follow_ups}Found 1 error."
        );
        let out = failed_output(&tsc);
        assert!(out.starts_with("src/a.ts(4,7): error TS2322"), "{out}");
        assert!(out.ends_with("Found 1 error."), "{out}");

        let short = "y\n".repeat(2900);
        assert_eq!(failed_output(&short), short);
    }

    #[test]
    fn a_long_report_keeps_its_start_and_end_at_lines_and_says_so() {
        let report: String = (0..200).map(|i| format!("report line {i:03}\n")).collect();
        let p = packet("no", Some(&report), &PacketFacts::default());
        assert!(p.contains("report line 000\n"), "{p}");
        assert!(p.contains(" characters omitted ...]\nreport line "), "{p}");
        assert!(
            p.contains("report line 199") && !p.contains("report line 100"),
            "{p}"
        );
        assert!(p.contains("\nreport line 042\n[... "), "{p}");
        let p = packet("no", Some("short"), &PacketFacts::default());
        assert!(!p.contains("characters omitted"), "{p}");
    }

    fn passing_tests(n: usize) -> String {
        (0..n)
            .map(|i| format!("test core::tests::case_{i} ... ok\n"))
            .collect()
    }

    #[test]
    fn the_reasons_of_many_cargo_failures_come_before_their_names() {
        let mut out = String::from("running 300 tests\n");
        for i in 0..300 {
            let result = if i % 12 == 0 { "FAILED" } else { "ok" };
            out.push_str(&format!("test tests::case_{i} ... {result}\n"));
        }
        out.push_str("\nfailures:\n\n");
        for i in (0..300).step_by(12) {
            out.push_str(&format!(
                "---- tests::case_{i} stdout ----\n\nthread 'tests::case_{i}' panicked at src/lib.rs:{i}:5:\n\
                 assertion `left == right` failed\n  left: {i}\n right: {}\n\n",
                i + 1
            ));
        }
        out.push_str("test result: FAILED. 275 passed; 25 failed\n\n");
        out.push_str("error: test failed, to rerun pass `-p app --lib`\n\nrunning 200 tests\n");
        out.push_str(&passing_tests(200));
        out.push_str("\ntest result: ok. 200 passed; 0 failed\n\nerror: 1 target failed:\n    `-p app --lib`");
        let shown = failed_output(&out);
        for i in [0, 12, 24, 36, 48] {
            let block = format!(
                "panicked at src/lib.rs:{i}:5:\nassertion `left == right` failed\n  left: {i}\n right: {}\n",
                i + 1
            );
            assert!(shown.contains(&block), "{i}: {shown}");
        }
        assert!(shown.ends_with("    `-p app --lib`"), "{shown}");
        assert!(shown.chars().count() < 7500, "{}", shown.len());
    }

    #[test]
    fn a_jest_failure_above_a_long_coverage_table_is_kept_across_blank_lines() {
        let table: String = (0..100)
            .map(|i| {
                format!("  file{i:03}.js         |      100 |      100 |      100 |      100 |\n")
            })
            .collect();
        let out = format!(
            "FAIL src/sum.test.js\n  ● sum › adds\n\n    expect(received).toBe(expected) // Object.is equality\n\n    \
             Expected: 4\n\n    Received: 5\n\n      at Object.toBe (src/sum.test.js:4:17)\n\n\
             File                |  % Stmts | % Branch |  % Funcs |  % Lines |\n{table}\nTests:       1 failed, 1 total"
        );
        let shown = failed_output(&out);
        for part in [
            "● sum › adds",
            "Expected: 4",
            "Received: 5",
            "1 failed, 1 total",
        ] {
            assert!(shown.contains(part), "{part}: {shown}");
        }
    }

    #[test]
    fn unittest_failures_printed_first_keep_each_heading_with_its_exception() {
        let mut out = String::new();
        for i in 0..60 {
            let kind = ["ERROR", "FAIL"][i % 2];
            out.push_str(&format!(
                "======================================================================\n\
                 {kind}: test_{i:02} (tests.T)\n\
                 ----------------------------------------------------------------------\n\
                 Traceback (most recent call last):\n{}pkg.errors.BadException: number {i:02}\n\n",
                "  File \"t.py\", line 1, in test\n    call()\n".repeat(3)
            ));
        }
        out.push_str(&".\n".repeat(4000));
        let shown = failed_output(&out);
        assert!(shown.contains("ERROR: test_00 (tests.T)"), "{shown}");
        assert!(!shown.contains("test_59"), "{shown}");
        for i in 0..60 {
            let heading = shown.contains(&format!(": test_{i:02} "));
            let reason = shown.contains(&format!("BadException: number {i:02}\n"));
            assert_eq!(heading, reason, "{i}: {shown}");
        }
        assert!(shown.chars().count() < 7500, "{}", shown.len());
        assert!(is_exception_line("E   ValueError: bad"));
        assert!(!is_exception_line("the Error: none"));
    }

    #[test]
    fn noisy_error_lines_of_passing_tests_do_not_crowd_out_the_failure() {
        let mut out = String::new();
        for i in 0..40 {
            out.push_str(&format!(
                "ValueError: expected bad input {i}\nAssertionError: expected {i}\n{}ERROR: expected log line {i}\n{}",
                passing_tests(3),
                passing_tests(3)
            ));
        }
        out.push_str("E   AssertionError: 1 != 2\n");
        out.push_str(&passing_tests(300));
        let shown = failed_output(&out);
        assert!(shown.contains("E   AssertionError: 1 != 2\n"), "{shown}");
    }

    #[test]
    fn the_reason_go_prints_before_a_failure_is_kept() {
        let passing: String = (0..200)
            .map(|i| format!("=== RUN   TestOk{i}\n--- PASS: TestOk{i} (0.00s)\n"))
            .collect();
        let out = format!(
            "=== RUN   TestSum\n    sum_test.go:9: got 5, want 4\n    sum_test.go:10: and more\n--- FAIL: TestSum (0.00s)\n\
             {passing}FAIL\nFAIL\texample.com/sum\t0.012s"
        );
        let shown = failed_output(&out);
        assert!(
            shown.starts_with("[... 1 lines omitted ...]\n    sum_test.go:9: got 5, want 4\n"),
            "{shown}"
        );
        assert!(shown.contains("--- FAIL: TestSum"), "{shown}");
    }

    #[test]
    fn a_redrawn_progress_line_counts_as_its_last_text() {
        let progress: String = (0..900).map(|i| format!("Fetching {i}/900\r")).collect();
        let out = format!("{progress}Fetched all\r\nerror: no such crate\r\n");
        assert_eq!(failed_output(&out), "Fetched all\nerror: no such crate\n");
    }

    #[test]
    fn colour_codes_are_removed_before_the_marks_are_looked_for() {
        let out = format!(
            "\u{1b}[1m\u{1b}[31merror\u{1b}[0m\u{1b}[1m: broken\u{1b}(B\u{1b}[m\n\
             \u{1b}]8;;file:///x\u{7}src/a.rs\u{1b}]8;;\u{1b}\\\n{}",
            passing_tests(300)
        );
        let shown = failed_output(&out);
        assert!(shown.starts_with("error: broken\nsrc/a.rs\n"), "{shown}");
        assert!(!shown.contains('\u{1b}'), "{shown}");
    }

    #[test]
    fn a_long_line_is_cut_around_its_mark_and_says_so() {
        let long = format!("{} error: boom {}", "a".repeat(5000), "b".repeat(5000));
        let shown = failed_output(&format!("{long}\nnext line\n{}", passing_tests(300)));
        let first = shown.lines().next().unwrap();
        assert!(
            first.contains("error: boom") && first.ends_with(" (cut)"),
            "{first}"
        );
        assert_eq!(first.chars().count(), 506, "{first}");
        assert!(shown.contains("\nnext line\n"), "{shown}");

        let shown = failed_output(&"z".repeat(9000));
        assert!(
            shown.starts_with("[... 1 lines omitted ...]\nzzz"),
            "{}",
            &shown[..80]
        );
    }

    #[test]
    fn a_late_line_break_does_not_cut_a_report_to_its_last_line() {
        let report = format!("{}\n\nLet me know if you want more.", "w ".repeat(800));
        let shown = end_from_line_start(&report, 1200);
        assert_eq!(shown.chars().count(), 1200);
        assert!(shown.ends_with("\n\nLet me know if you want more."));
    }

    #[test]
    fn names_outside_ascii_are_not_quoted() {
        let prompt = second_prompt("mkdir docs; echo x > docs/安装.md");
        assert!(
            prompt.contains("Changed by the previous agent (claude): docs/安装.md\n"),
            "{prompt}"
        );
        assert!(prompt.contains("docs/安装.md |"), "{prompt}");
    }

    /// Each look at it is 10 s later, so a wait ends without the test depending on real time.
    fn ticking_clock() -> i64 {
        static NOW: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1_800_000_000);
        NOW.fetch_add(10, Ordering::SeqCst)
    }

    #[test]
    fn a_models_earlier_reset_is_not_waited_for_while_the_plan_is_out() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let opus = echo_json(
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","rateLimitType":"seven_day_opus","resetsAt":1800001000}}"#,
        );
        let plan = echo_json(
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1800002000}}"#,
        );
        script(
            bin.path(),
            "claude",
            &format!(
                "case \"$*\" in\n*'--model opus'*)\necho opus >> {rec}/starts.txt\n\
                 if [ -f {rec}/saw ]; then echo fixed > state.txt; exit 0; fi\ntouch {rec}/saw\n{opus}\nexit 1;;\n\
                 *)\necho sonnet >> {rec}/starts.txt\n{plan}\nexit 1;;\nesac",
                rec = rec.path().display(),
            ),
        );
        let r = repo();
        let mut o = opts(
            r.path(),
            &["claude:opus", "claude:sonnet"],
            Duration::from_secs(20),
        );
        o.wait_for_limit = Some(Duration::from_secs(3600));
        let clock = WaitClock {
            now_secs: &ticking_clock,
            margin: Duration::ZERO,
            poll_step: Duration::from_millis(1),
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
        assert!(text.contains("waiting for claude usage limit"), "{text}");
        let starts = std::fs::read_to_string(rec.path().join("starts.txt")).unwrap();
        assert_eq!(starts, "opus\nsonnet\nopus\n", "{text}");
    }

    /// Run `first` as `claude`, then a `cursor-agent` that fixes the check; the second prompt.
    fn second_prompt(first: &str) -> String {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(bin.path(), "claude", first);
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
        std::fs::read_to_string(rec.path().join("prompt2.txt")).unwrap()
    }

    #[test]
    fn the_previous_agents_own_files_are_listed_apart_from_all_changes() {
        let prompt = second_prompt("echo half > own.txt");
        assert!(
            prompt.contains("All changes so far in this relay, by every stage"),
            "{prompt}"
        );
        assert!(
            prompt.contains("Changed by the previous agent (claude): own.txt\n"),
            "{prompt}"
        );
        let many: Vec<String> = (0..20).map(|i| format!("f{i}")).collect();
        assert!(stage_paths(&many).ends_with("f14, ... and 5 more"));
        assert_eq!(stage_paths(&[]), "(none)");
    }

    #[test]
    fn a_stage_that_failed_is_described_with_its_stage_line_words() {
        let prompt = second_prompt("echo half > own.txt; echo 'boom details' >&2; exit 3");
        assert!(
            prompt.contains("How the previous stage ended: exit 3\n"),
            "{prompt}"
        );
        assert!(prompt.contains("boom details"), "{prompt}");
    }

    #[test]
    fn long_paths_are_not_cut_and_the_work_is_said_to_be_committed() {
        let path = format!(
            "{}/{}.txt",
            "deeply_nested_dir".repeat(4),
            "name".repeat(12)
        );
        let dir = path.split('/').next().unwrap();
        let prompt = second_prompt(&format!("mkdir {dir}; echo x > {path}"));
        // The list is trimmed, so its first path has no space before it.
        assert!(prompt.contains(&format!("{path} |")), "{prompt}");
        assert!(
            prompt.contains("already committed; to see it: git diff "),
            "{prompt}"
        );
    }

    #[test]
    fn the_errors_list_of_an_error_result_is_handed_on() {
        let prompt = second_prompt(
            "echo half > own.txt\ncat <<'EOF'\n{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":true,\"errors\":[\"first reason\",\"second reason\"]}\nEOF",
        );
        assert!(
            prompt.contains("How the previous stage ended: ended with an error result"),
            "{prompt}"
        );
        assert!(prompt.contains("first reason; second reason"), "{prompt}");
    }

    #[test]
    fn a_limit_for_one_model_skips_only_entries_of_that_model() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "claude",
            "case \"$*\" in *'--model opus'*)\ncat <<'EOF'\n{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"rejected\",\"rateLimitType\":\"seven_day_opus\",\"resetsAt\":4102444800}}\n{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\"result\":\"stopped\"}\nEOF\nexit 1;;\nesac\necho fixed > state.txt",
        );
        let r = repo();
        let mut o = opts(
            r.path(),
            &["claude:opus", "claude:claude-opus-5-5", "claude:sonnet"],
            Duration::from_secs(20),
        );
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("note: skipping claude:claude-opus-5-5 (claude:opus already ran out"),
            "{text}"
        );
        assert!(!text.contains("skipping claude:sonnet"), "{text}");
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run_rec["exhausted"]["claude:opus"], 4_102_444_800_i64);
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
        assert!(!plain_line(tool));
        assert!(plain_line("not json, usage limit"));
    }

    #[test]
    fn a_broken_object_line_is_not_the_agents_own_words() {
        let line = r#"{"type":"user","content":"usage limit reached"#;
        assert!(spoken_on_line(line).is_empty());
        let (mut spoken, mut plain) = (TailText::default(), TailText::default());
        note_stdout_line(&mut spoken, &mut plain, line);
        assert!(spoken.into_string().is_empty());
        assert!(plain.into_string().is_empty());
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
        assert!(!prompt.contains("This is stage"), "{prompt}");
        assert!(!prompt.contains("previous agent"), "{prompt}");
        assert!(!prompt.contains("did not finish normally"), "{prompt}");
        assert!(
            prompt.contains("Acceptance command: grep -q fixed state.txt"),
            "{prompt}"
        );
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
            !second.contains("This is stage")
                && !second.contains("previous agent")
                && !second.contains("did not finish normally")
                && second.contains("Acceptance command: grep -q fixed state.txt"),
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
        assert!(!text.contains("--stage-timeout"), "{text}");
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
        assert!(text.contains("s limit; see --stage-timeout"), "{text}");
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
    fn a_stage_that_changed_nothing_adds_no_commit() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo wip > state.txt");
        script(bin.path(), "cursor-agent", "true");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let rec = &crate::relay_log::runs(logs.path())[0];
        let range = format!(
            "{}..{}",
            rec["base"].as_str().unwrap(),
            rec["branch"].as_str().unwrap()
        );
        assert_eq!(git(r.path(), &["rev-list", "--count", &range]).trim(), "1");
    }

    #[test]
    fn the_acceptance_command_sees_the_base_commit() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        let base = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();
        o.accept =
            format!("test \"$RELAY_BASE\" = {base} && ! git diff --quiet $RELAY_BASE -- state.txt");
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
    }

    #[test]
    fn a_pass_from_before_any_agent_does_not_accept_an_agent_that_failed() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "exit 1");
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.accept = "true".into();
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("stage 2"), "{text}");

        o.chain = vec!["agy".to_string()];
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("Not finished: agy exit 1."), "{text}");
    }

    #[test]
    fn agys_third_party_limit_leaves_its_gemini_models() {
        let key = "agy:third-party";
        assert!(limit_blocks(key, "agy", None));
        assert!(limit_blocks(key, "agy", Some("claude-sonnet-5-5")));
        assert!(!limit_blocks(key, "agy", Some("Gemini-helium-high")));
        assert!(!limit_blocks(key, "claude", None));
        assert!(limit_blocks("agy", "agy", Some("gemini-helium-high")));
    }

    #[test]
    fn agys_third_party_quota_is_the_same_limit() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "case \"$*\" in *gemini*)\necho fixed > state.txt;;\n*)\necho 'Error: third-party quota reached' >&2\nexit 1;;\nesac",
        );
        let r = repo();
        let mut o = opts(
            r.path(),
            &["agy:claude-sonnet-5-5", "agy:gemini-helium-high"],
            Duration::from_secs(20),
        );
        let logs = tempfile::tempdir().unwrap();
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert!(
            run_rec["exhausted"].get("agy:third-party").is_some(),
            "{run_rec}"
        );
    }

    #[test]
    fn cursor_agents_limit_on_one_model_leaves_its_other_models() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "cursor-agent",
            "case \"$*\" in *'--model big'*)\necho \"You've hit your usage limit. Switch to a different model or set a Spend Limit\" >&2\nexit 1;;\nesac\necho fixed > state.txt",
        );
        let r = repo();
        let mut o = opts(
            r.path(),
            &[
                "cursor-agent:big",
                "cursor-agent:big",
                "cursor-agent:fast-big",
            ],
            Duration::from_secs(20),
        );
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("note: skipping cursor-agent:big (cursor-agent:model=big already"),
            "{text}"
        );
        assert!(!text.contains("skipping cursor-agent:fast-big"), "{text}");
        let one = "cursor-agent:model=big";
        assert!(!limit_blocks(one, "cursor-agent", Some("big-fast")));
        let key = "cursor-agent:default-model";
        assert!(limit_blocks(key, "cursor-agent", None));
        assert!(!limit_blocks(key, "cursor-agent", Some("big")));
        assert!(limit_blocks("cursor-agent", "cursor-agent", Some("big")));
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
        assert!(text.contains("s limit; see --stage-timeout"), "{text}");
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
    fn naming_a_limit_is_not_a_refusal() {
        for said in [
            "I'll read the rate limit middleware first",
            "The usage limit parser is in limits.rs",
        ] {
            assert_eq!(limit_in_words(said, ""), None, "{said}");
            assert!(limit_in_words("", said).is_some(), "stderr: {said}");
        }
        for said in [
            "You've hit your usage limit",
            "you have reached your weekly limit",
            "Rate limit reached",
            "Individual quota reached",
            "You're out of usage",
            "You have reached your quota",
            "You've hit your spending cap",
            "Quota exceeded",
            "Rate limit exceeded",
        ] {
            assert_eq!(limit_in_words(said, "").as_deref(), Some(said));
        }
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
                "{}\n{}\necho 'ignore-this-earlier-line' >&2\necho 'permission required: {trail}' >&2\nexit 0",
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
        assert!(!prompt.contains("ignore-this-earlier-line"), "{prompt}");
        assert!(
            prompt.contains("Nobody can approve commands in this run: avoid the refused command and work with simple commands and your edit tools."),
            "{prompt}"
        );
        let full = format!("permission required: {trail}");
        let shown: String = full.chars().take(197).collect();
        assert!(prompt.contains(&shown), "{prompt}");
        assert!(
            !prompt.contains(&full),
            "the error line is cut to 200 chars"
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
        assert_eq!(run_rec["stages"][0]["files"], 1);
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
            !prompt.contains("This is stage")
                && !prompt.contains("previous agent")
                && !prompt.contains("did not finish normally")
                && !prompt.contains("ran out of its plan's usage")
                && !prompt.contains("The agent's last error output:")
                && !prompt.contains("boom details"),
            "{prompt}"
        );
        assert!(
            prompt.contains("Acceptance command: grep -q fixed state.txt")
                && prompt.contains("Result of running the acceptance command"),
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
        // No log here, so there is no run id to name in the closing note.
        assert!(!text.contains("stays in .git/info/exclude"), "{text}");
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
    fn a_time_limit_while_only_a_command_is_left_keeps_the_answer() {
        let bin = tempfile::tempdir().unwrap();
        let lines = [
            r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b1","task_type":"local_bash","description":"dev server"}]}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Fixed."}"#,
        ];
        script(
            bin.path(),
            "claude",
            &format!(
                "echo fixed > state.txt\ncat <<'EOF'\n{}\nEOF\nsleep 60",
                lines.join("\n")
            ),
        );
        let r = repo();
        let o = opts(r.path(), &["claude"], Duration::from_secs(3));
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("left a command running in the background (dev server); it was stopped"),
            "{text}"
        );
        assert!(!text.contains("still working"), "{text}");
    }

    #[test]
    fn groks_wait_running_out_after_its_answer_is_a_normal_end() {
        let text =
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Fixed."}]}}"#;
        let mut state = StreamState::default();
        state.push_line(text);
        let stderr = "the wait for background work ran out after 120s and exit stopped 1 background task (npm run dev)\n";
        let outcome = |exit| Outcome {
            exit: Some(exit),
            stdout: String::new(),
            stderr: stderr.to_string(),
            timed_out: false,
            cancelled: false,
            stalled: false,
        };
        let mut ended = outcome(1);
        assert_eq!(
            left_a_command("grok", true, &state, &mut ended).as_deref(),
            Some("npm run dev")
        );
        assert_eq!(ended.exit, Some(0));
        assert_eq!(
            left_a_command("claude", true, &state, &mut outcome(1)),
            None
        );
        state.push_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"Bash","input":{}}]}}"#);
        assert_eq!(left_a_command("grok", true, &state, &mut outcome(1)), None);
    }

    #[test]
    fn a_reason_from_a_json_message_has_no_escape_codes() {
        let stderr = "API error: {\n  \"message\": \"\\u001b[31mno access\\u001b[0m\"\n}\n";
        assert_eq!(
            failure_reason(stderr, None).as_deref(),
            Some("API error: { no access")
        );
    }

    #[test]
    fn a_conditional_sentence_is_not_a_refusal() {
        for said in [
            "If you hit your usage limit, relay retries it.",
            "Done. When the rate limit reached, it waits.",
            "- Once you've reached your quota, stop.",
            "Should the limit exceeded case happen, it logs.",
            "If relay.rs sees \"limit reached\", it retries.",
            "If you set retry.max, the run stops when quota exceeded.",
        ] {
            assert_eq!(refusal_line(said), None, "{said}");
        }
        assert!(refusal_line("You've hit your usage limit. If you wait, it resets.").is_some());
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
        assert!(!text.contains("--stage-timeout"), "{text}");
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
    fn a_pass_on_work_that_could_not_be_committed_says_so() {
        let bin = tempfile::tempdir().unwrap();
        // A repository without a commit makes `git add` fail.
        script(
            bin.path(),
            "agy",
            "git init -q empty_nested; echo fixed > state.txt",
        );
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(
            text.contains("acceptance: PASSED, but the work is not on the relay branch"),
            "{text}"
        );
        assert!(text.contains("The files are in the worktree"), "{text}");
        assert!(!text.contains("The work so far is on"), "{text}");
        let run = &crate::relay_log::runs(logs.path())[0];
        let id = run["id"].as_str().unwrap();
        assert!(text.contains(&format!("relay-log {id}")), "{text}");
        assert!(
            run["stages"][0]["settle_note"]
                .as_str()
                .is_some_and(|n| n.contains("could not be committed")),
            "{run}"
        );
    }

    #[test]
    fn a_link_with_a_trailing_slash_works() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        std::fs::create_dir(r.path().join("node_modules")).unwrap();
        std::fs::write(r.path().join("node_modules/m"), "m").unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.link = vec!["node_modules/".into()];
        o.accept = "test -f node_modules/m && grep -q fixed state.txt".into();
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
    }

    #[test]
    fn repositories_a_check_makes_are_removed_and_an_accepted_worktree_is_left_clean() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "test ! -e made && echo fixed > state.txt",
        );
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        o.accept = "git init -q made; echo g > gen.txt; grep -q fixed state.txt".into();
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("they were restored"), "{text}");
        let run = &crate::relay_log::runs(logs.path())[0];
        let wt = PathBuf::from(run["worktree"].as_str().unwrap());
        assert!(!wt.join("made").exists() && !wt.join("gen.txt").exists());
    }

    #[test]
    fn a_background_process_of_a_remote_check_is_stopped() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root.path().join("repo");
        init_remote_repo(&remote);
        fake_ssh(bin.path());
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let pids = rec.path().join("pids");
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept = format!(
            "sleep 30 >/dev/null 2>&1 & echo $! >> '{}'; grep -q fixed state.txt",
            pids.display()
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
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
        for pid in std::fs::read_to_string(&pids).unwrap().lines() {
            let pid = pid.trim().parse().unwrap();
            assert!(wait_gone(pid, Duration::from_secs(2)), "{pid} alive");
        }
    }

    #[test]
    fn the_acceptance_command_gets_no_stdin_and_keeps_the_order_of_its_output() {
        let dir = tempfile::tempdir().unwrap();
        let command = acceptance_command(
            dir.path(),
            "[ /dev/stdin -ef /dev/null ] || exit 3\necho one >&2; echo two; echo three >&2",
            "0",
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
        assert!(text.contains("Keep it:  git merge --no-edit"), "{text}");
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
    fn a_remote_pass_does_not_vouch_for_work_that_was_not_taken() {
        let bin = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root.path().join("repo");
        init_remote_repo(&remote);
        fake_ssh(bin.path());
        script(bin.path(), "agy", "git checkout -q side");
        let r = repo();
        git(r.path(), &["branch", "side"]);
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept = "true".into();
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
        assert_eq!(code, 1, "{text}");
        assert!(
            text.contains("switched its worktree to your branch side"),
            "{text}"
        );
        assert!(!text.contains("but the work is not on"), "{text}");
        let run = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run["stages"][0]["passed_not_taken"], false, "{run}");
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

    fn resume_req(run: &str, cwd: &Path, logs: &Path) -> ResumeOptions {
        ResumeOptions {
            run: run.to_string(),
            cwd: cwd.to_path_buf(),
            log_root: Some(logs.to_path_buf()),
            ..ResumeOptions::default()
        }
    }

    fn read_run_json(logs: &Path, id: &str) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(logs.join(id).join("run.json")).unwrap())
            .unwrap()
    }

    fn write_run_json(logs: &Path, id: &str, value: &serde_json::Value) {
        let dir = logs.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("run.json"),
            serde_json::to_string_pretty(value).unwrap(),
        )
        .unwrap();
    }

    fn worktree_index_bytes(wt: &Path) -> Vec<u8> {
        let idx = git(
            wt,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        );
        std::fs::read(idx.trim()).unwrap()
    }

    const NOT_SIGNED_IN: &str = "Error: Not signed in. To authenticate without a browser, run:\n  grok login --device-code\n\nAlternatively, set the XAI_API_KEY environment variable or run `grok login` on a machine with a browser.";
    const REFUSED_OPTION: &str = "error: invalid value 'stream-json' for '--output-format <OUTPUT_FORMAT>'\n  [possible values: plain, json, streaming-json, streaming-messages-json]\n\n  tip: a similar value exists: 'streaming-json'\n\nFor more information, try '--help'.";
    const NO_BALANCE: &str = "Hooks loaded with 9 errors. See /hooks or grok inspect.\nError: Internal error: {\n  \"message\": \"API error (status 402 Payment Required): Grok Build usage balance exhausted\",\n  \"http_status\": 402\n}";

    /// A stand-in's shell lines that print `text` to stderr and fail.
    fn fails_with(text: &str) -> String {
        format!("cat >&2 <<'EOF'\n{text}\nEOF\nexit 1")
    }

    #[test]
    fn a_stage_says_why_the_agent_could_not_work() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let text = "Hooks loaded with 9 errors. See /hooks or grok inspect.\nError: Internal error: {\n  \"message\": \"the \u{1b}[31mserver\u{1b}[0m broke\",\n  \"http_status\": 500\n}";
        script(bin.path(), "grok", &fails_with(text));
        let r = repo();
        let mut o = opts(r.path(), &["grok"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let out = String::from_utf8(out).unwrap();
        let said = "note: grok said: Error: Internal error: { the server broke";
        let lines: Vec<&str> = out.lines().collect();
        let stage = lines.iter().position(|l| l.starts_with("stage 1")).unwrap();
        assert_eq!(lines[stage + 1], said, "{out}");
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(
            run_rec["stages"][0]["reason"],
            "Error: Internal error: { the server broke"
        );
        let mut shown = Vec::new();
        crate::relay_log::show(
            &mut shown,
            logs.path(),
            Path::new(""),
            run_rec["id"].as_str(),
            false,
            false,
        );
        let shown = String::from_utf8(shown).unwrap();
        assert!(shown.contains(&format!("  {said}")), "{shown}");

        let long = format!("error: {}", "x".repeat(400));
        assert_eq!(failure_reason(&long, None).unwrap().chars().count(), 200);
        assert_eq!(
            failure_reason("first\nlast\n\n", Some("boom")).as_deref(),
            Some("boom")
        );
        assert_eq!(failure_reason("", Some("boom")).as_deref(), Some("boom"));
        assert_eq!(failure_reason(" \n", None), None);
    }

    #[test]
    fn not_signed_in_and_a_refused_option_say_what_to_do() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        script(bin.path(), "grok", &fails_with(NOT_SIGNED_IN));
        script(bin.path(), "cursor-agent", &fails_with(REFUSED_OPTION));
        let r = repo();
        let mut o = opts(r.path(), &["grok", "cursor-agent"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let out = String::from_utf8(out).unwrap();
        let id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            out.contains(&format!(
                "note: grok said: Error: Not signed in. To authenticate without a browser, run: (sign in to grok on this machine), then: pipishrimp relay --resume {id}"
            )),
            "{out}"
        );
        assert!(
            out.contains("'--output-format <OUTPUT_FORMAT>' (this version of cursor-agent does not know an option relay needs; update it)"),
            "{out}"
        );
        assert_eq!(
            reason_hint("unknown option '--x'", "agy", 1, None),
            "",
            "an agent that changed files does know its options"
        );
    }

    #[test]
    fn an_unreachable_check_host_does_not_replace_what_the_agent_said() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root.path().join("repo");
        init_remote_repo(&remote);
        let fail_flag = rec.path().join("fail-ssh");
        fake_ssh(bin.path());
        std::fs::rename(bin.path().join("ssh"), bin.path().join("ssh-up")).unwrap();
        script(
            bin.path(),
            "ssh",
            &format!(
                "if [ -f {} ]; then echo 'lost connection' >&2; exit 255; fi\nexec {} \"$@\"",
                fail_flag.display(),
                bin.path().join("ssh-up").display()
            ),
        );
        script(
            bin.path(),
            "grok",
            &format!(
                "touch {}\necho 'Error: Not signed in.' >&2; exit 1",
                fail_flag.display()
            ),
        );
        let r = repo();
        let mut o = opts(r.path(), &["grok"], Duration::from_secs(20));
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
        let out = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{out}");
        let stage = &crate::relay_log::runs(logs.path())[0]["stages"][0];
        assert_eq!(stage["reason"], "Error: Not signed in.", "{out}");
        assert!(
            stage["accept_unavailable"]
                .as_str()
                .unwrap()
                .contains("lost connection"),
            "{stage}"
        );
    }

    #[test]
    fn an_old_error_line_does_not_win_over_the_end_of_stderr() {
        let stderr = format!(
            "Error loading a plugin\n{}the end\n",
            "working\n".repeat(14)
        );
        assert_eq!(failure_reason(&stderr, None).as_deref(), Some("the end"));
        let stderr = format!("Error loading a plugin\n{}", "working\n".repeat(14));
        assert_eq!(
            failure_reason(&stderr, None).as_deref(),
            Some("Error loading a plugin")
        );
    }

    #[test]
    fn the_result_error_beats_a_harmless_stderr_line_everywhere() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let body = "echo '[claude-code:unrecognized_model] {}' >&2\ncat <<'EOF'\n{\"type\":\"result\",\"is_error\":true,\"result\":\"the model is not available\"}\nEOF\nexit 1";
        script(bin.path(), "grok", body);
        script(bin.path(), "cursor-agent", "exit 1");
        let r = repo();
        let mut o = opts(r.path(), &["grok", "cursor-agent"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("note: grok said: the model is not available")
                && out.contains("\n  grok: the model is not available"),
            "{out}"
        );
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run_rec["stages"][0]["reason"], "the model is not available");
        // An agent that did nothing hands nothing on; one that changed a file does.
        let prompt = second_prompt(&format!("echo half > own.txt\n{body}"));
        assert!(
            prompt.contains("The agent's last error output:\nthe model is not available\n"),
            "{prompt}"
        );
    }

    #[test]
    fn a_resume_with_carried_work_shows_the_check_output() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo wrong > state.txt");
        script(bin.path(), "grok", &fails_with(NOT_SIGNED_IN));
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept = "echo 'MISSING: the-thing'; exit 1".into();
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut req = resume_req(&id, r.path(), logs.path());
        req.chain = Some(vec!["grok".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req), 1);
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains("No agent could work"), "{out}");
        assert!(out.contains("  | MISSING: the-thing"), "{out}");
    }

    #[test]
    fn a_refused_model_is_not_a_reason_to_update() {
        let hint = reason_hint(
            "error: invalid value 'x' for '--model <MODEL>'",
            "grok",
            0,
            None,
        );
        assert!(hint.contains("names a model grok does not know"), "{hint}");
        assert!(!hint.contains("update"), "{hint}");
        assert_eq!(
            reason_hint("error: invalid value in the config", "grok", 0, None),
            ""
        );
    }

    #[test]
    fn credentials_are_hidden_before_the_reason_is_cut() {
        let stderr = format!(
            "error: {} https://host/v1?token=9f8e7d6c5b4a3210ffee Bearer abcdef1234567890",
            "x".repeat(140)
        );
        let reason = failure_reason(&stderr, None).unwrap();
        assert!(!reason.contains("9f8e7d"), "{reason}");
        assert!(!reason.contains("abcdef12"), "{reason}");
        assert!(reason.contains("[redacted]"), "{reason}");
    }

    #[test]
    fn the_hand_off_gets_the_line_that_says_why() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "grok",
            &format!("echo half > own.txt\n{}", fails_with(REFUSED_OPTION)),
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
        let o = opts(r.path(), &["grok", "cursor-agent"], Duration::from_secs(20));
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let prompt = std::fs::read_to_string(rec.path().join("prompt2.txt")).unwrap();
        assert!(
            prompt.contains("The agent's last error output:\nerror: invalid value 'stream-json'"),
            "{prompt}"
        );
        assert!(!prompt.contains("For more information"), "{prompt}");
    }

    #[test]
    fn empty_blocked_stage_does_not_replace_previous_agent_in_handoff() {
        // Live chain: agy changes a file and fails the check, claude hits usage limit without
        // changes -> cursor-agent is handed agy (name, report, changed paths, check output).
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let reset_at = default_now_secs() + 1800;
        let rl = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{reset_at},"rateLimitType":"five_hour"}}}}"#
        );
        script(
            bin.path(),
            "agy",
            "echo partial > a.txt; echo agy-report-marker",
        );
        script(bin.path(), "claude", &format!("{}\nexit 1", echo_json(&rl)));
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "printf '%s' \"$2\" > {}/prompt3.txt; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let r = repo();
        let mut o = opts(
            r.path(),
            &["agy", "claude", "cursor-agent"],
            Duration::from_secs(20),
        );
        o.accept = "if [ -f state.txt ] && grep -q fixed state.txt; then exit 0; fi; if [ -f a.txt ]; then echo AGY_CHECK_FAIL; else echo BASE_FAIL; fi; exit 1".into();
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
        let prompt = std::fs::read_to_string(rec.path().join("prompt3.txt")).unwrap();
        assert!(
            prompt.contains("The previous agent (agy) worked on it first"),
            "{prompt}"
        );
        assert!(
            prompt.contains("Changed by the previous agent (agy): a.txt"),
            "{prompt}"
        );
        assert!(prompt.contains("agy-report-marker"), "{prompt}");
        assert!(prompt.contains("AGY_CHECK_FAIL"), "{prompt}");
        assert!(!prompt.contains("(claude)"), "{prompt}");

        // Resume across runs: run A has agy (worked), run B has claude (0 files, out of usage),
        // run C resumes B with cursor-agent and still gets agy.
        let bin2 = tempfile::tempdir().unwrap();
        let rec2 = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r2 = repo();
        script(
            bin2.path(),
            "agy",
            "echo partial > a.txt; echo agy-resume-report",
        );
        let mut o2 = opts(r2.path(), &["agy"], Duration::from_secs(20));
        o2.accept = "grep -q fixed state.txt".into();
        o2.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(
            run_inner(
                &mut out,
                bin2.path().as_os_str(),
                &o2,
                &StopFlag::new(),
                &fast_clock(),
            ),
            1
        );
        let a_id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();

        script(bin2.path(), "claude", &fails_with(NOT_SIGNED_IN));
        let mut req_b = resume_req(&a_id, r2.path(), logs.path());
        req_b.chain = Some(vec!["claude".into()]);
        let mut out = Vec::new();
        assert_eq!(
            run_resume_inner(
                &mut out,
                bin2.path().as_os_str(),
                &req_b,
                &StopFlag::new(),
                &fast_clock(),
            ),
            1
        );
        let b_id = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == a_id.as_str())
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        script(
            bin2.path(),
            "cursor-agent",
            &format!(
                "printf '%s' \"$2\" > {}/prompt_c.txt; echo fixed > state.txt",
                rec2.path().display()
            ),
        );
        let mut req_c = resume_req(&b_id, r2.path(), logs.path());
        req_c.chain = Some(vec!["cursor-agent".into()]);
        let mut out = Vec::new();
        assert_eq!(
            run_resume_inner(
                &mut out,
                bin2.path().as_os_str(),
                &req_c,
                &StopFlag::new(),
                &fast_clock(),
            ),
            0
        );
        let prompt_c = std::fs::read_to_string(rec2.path().join("prompt_c.txt")).unwrap();
        assert!(
            prompt_c.contains("The previous agent (agy) worked on it first"),
            "{prompt_c}"
        );
        assert!(
            prompt_c.contains("Changed by the previous agent (agy): a.txt"),
            "{prompt_c}"
        );
        assert!(prompt_c.contains("agy-resume-report"), "{prompt_c}");
        assert!(!prompt_c.contains("(claude)"), "{prompt_c}");

        // A stage that changed files and then ran out of usage stays the previous one.
        let bin3 = tempfile::tempdir().unwrap();
        let rec3 = tempfile::tempdir().unwrap();
        let r3 = repo();
        script(
            bin3.path(),
            "claude",
            &format!("echo partial > p.txt\n{}\nexit 1", echo_json(&rl)),
        );
        script(
            bin3.path(),
            "cursor-agent",
            &format!(
                "printf '%s' \"$2\" > {}/prompt_partial.txt; echo fixed > state.txt",
                rec3.path().display()
            ),
        );
        let o3 = opts(
            r3.path(),
            &["claude", "cursor-agent"],
            Duration::from_secs(20),
        );
        let mut out = Vec::new();
        assert_eq!(
            run_inner(
                &mut out,
                bin3.path().as_os_str(),
                &o3,
                &StopFlag::new(),
                &fast_clock(),
            ),
            0
        );
        let prompt_p = std::fs::read_to_string(rec3.path().join("prompt_partial.txt")).unwrap();
        assert!(
            prompt_p.contains(
                "The previous agent (claude) ran out of its plan's usage part way through and stopped."
            ),
            "{prompt_p}"
        );
        assert!(
            prompt_p.contains("Changed by the previous agent (claude): p.txt"),
            "{prompt_p}"
        );
    }

    #[test]
    fn when_no_agent_could_work_the_reasons_replace_the_check_output() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "grok", &fails_with(NOT_SIGNED_IN));
        script(bin.path(), "cursor-agent", &fails_with(REFUSED_OPTION));
        let r = repo();
        let mut o = opts(r.path(), &["grok", "cursor-agent"], Duration::from_secs(20));
        o.accept = "echo 'MISSING: the-thing'; exit 1".into();
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("No agent could work:\n  grok: Error: Not signed in.")
                && out.contains("\n  cursor-agent: error: invalid value")
                && out.contains("The acceptance command still fails."),
            "{out}"
        );
        // The header quotes the command itself; only the block of its output must be gone.
        assert!(!out.contains("  | MISSING: the-thing"), "{out}");
        assert!(!out.contains("last output:"), "{out}");
        assert!(!out.contains("The work so far is on"), "{out}");
        assert!(!out.contains("Change it:"), "{out}");
    }

    #[test]
    fn two_models_of_one_agent_keep_separate_could_not_work_entries() {
        let bin = tempfile::tempdir().unwrap();
        let reset_at = default_now_secs() + 1800;
        let rl = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{reset_at},"rateLimitType":"five_hour"}}}}"#
        );
        script(
            bin.path(),
            "claude",
            &format!(
                "case \"$*\" in\n*'--model haiku'*) echo 'Error: model haiku not found' >&2; exit 1;;\n*'--model opus'*) {}\nexit 1;;\nesac",
                echo_json(&rl),
            ),
        );
        let r = repo();
        let o = opts(
            r.path(),
            &["claude:haiku", "claude:opus"],
            Duration::from_secs(20),
        );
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
        assert!(
            text.contains("No agent could work:")
                && text.contains("\n  claude:haiku: Error: model haiku not found")
                && text.contains("\n  claude:opus: out of usage:"),
            "{text}"
        );

        // With only one model of a program in the chain, the label stays the program alone.
        script(bin.path(), "cursor-agent", &fails_with(NOT_SIGNED_IN));
        let o_single = opts(
            r.path(),
            &["claude:haiku", "cursor-agent"],
            Duration::from_secs(20),
        );
        let mut out = Vec::new();
        let code_single = run_inner(
            &mut out,
            bin.path().as_os_str(),
            &o_single,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text_single = String::from_utf8(out).unwrap();
        assert_eq!(code_single, 1, "{text_single}");
        assert!(
            text_single.contains("\n  claude: Error: model haiku not found")
                && !text_single.contains("claude:haiku:"),
            "{text_single}"
        );
    }

    #[test]
    fn an_agent_cut_off_at_work_without_a_change_is_not_one_that_could_not_work() {
        let bin = tempfile::tempdir().unwrap();
        let init = r#"{"type":"system","subtype":"init","model":"grok-4.7"}"#;
        let tool = r#"{"type":"tool_call","subtype":"started","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"cargo test"}}}}"#;
        let body = format!("{}\n{}", echo_json(init), echo_json(tool));
        script(bin.path(), "grok", &body);
        let r = repo();
        let mut o = opts(r.path(), &["grok"], Duration::from_secs(20));
        o.accept = "echo 'MISSING: the-thing'; exit 1".into();
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("ended without a final answer"), "{out}");
        assert!(!out.contains("No agent could work"), "{out}");
        assert!(out.contains("  | MISSING: the-thing"), "{out}");
    }

    #[test]
    fn a_used_up_balance_is_out_of_usage_and_a_resume_knows_it() {
        for line in [
            "API error (status 402 Payment Required): no credit left",
            "Error: Payment Required: check your balance",
            "status 402: usage is not paid",
        ] {
            assert!(relay_log::usage_limit_line(line).is_some(), "{line}");
        }
        for line in [
            "status 402",
            "must return 402 Payment Required when the credit is used up",
        ] {
            assert_eq!(relay_log::usage_limit_line(line), None, "{line}");
        }

        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "grok",
            &format!(
                "echo \"$@\" >> {}/prompts.txt\n{}",
                rec.path().display(),
                fails_with(NO_BALANCE)
            ),
        );
        let r = repo();
        let mut o = opts(
            r.path(),
            &["grok", "grok:grok-4.7"],
            Duration::from_secs(20),
        );
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("(out of usage: "), "{out}");
        assert!(out.contains("skipping grok:grok-4.7"), "{out}");
        assert!(!out.contains("note: grok said:"), "{out}");
        let first = crate::relay_log::runs(logs.path())[0].clone();
        assert_eq!(first["stages"][0]["out_of_usage"], true, "{first}");
        let id = first["id"].as_str().unwrap();
        let mut out = Vec::new();
        run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req(id, r.path(), logs.path()),
        );
        let prompts = std::fs::read_to_string(rec.path().join("prompts.txt")).unwrap();
        assert!(
            !prompts.contains("This is stage")
                && !prompts.contains("previous agent")
                && !prompts.contains("ran out of its plan's usage"),
            "{prompts}"
        );
        assert!(
            prompts.contains("Acceptance command: grep -q fixed state.txt"),
            "{prompts}"
        );
    }

    #[test]
    fn resume_refuses_invalid_states_without_creating_anything() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let base = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();
        let logs = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();

        // Unknown run id.
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("no-such-run", r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 2, "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");

        // `last` outside a git repository.
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("last", other.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 2, "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");

        // `last` in a git repo with no recorded runs.
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("last", r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 2, "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");

        // Ambiguous prefix.
        let mk = |id: &str, finished: bool, accepted: bool, pid: Option<u32>, branch: &str| {
            let mut v = json!({
                "id": id,
                "started": 1_000,
                "finished": finished,
                "accepted": if finished { json!(accepted) } else { serde_json::Value::Null },
                "task": "t",
                "chain": ["agy"],
                "accept": "true",
                "repo": r.path().display().to_string(),
                "base": base,
                "branch": branch,
                "worktree": "/no/such/wt",
                "stages": [],
            });
            if let Some(p) = pid {
                v["pid"] = json!(p);
            }
            v
        };
        write_run_json(
            logs.path(),
            "relay-ambig-1",
            &mk("relay-ambig-1", true, false, None, "relay/a1"),
        );
        write_run_json(
            logs.path(),
            "relay-ambig-2",
            &mk("relay-ambig-2", true, false, None, "relay/a2"),
        );
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("relay-ambig", r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 2, "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("more than one"), "{text}");

        // Still running (current pid is alive).
        let mut running = mk(
            "relay-live",
            false,
            false,
            Some(std::process::id()),
            "relay/live",
        );
        running["started"] = json!(default_now_secs());
        write_run_json(logs.path(), "relay-live", &running);
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("relay-live", r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 2, "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("still running"), "{text}");

        // Unknown liveness (neither finished nor interrupted, no pid).
        write_run_json(
            logs.path(),
            "relay-unk",
            &mk("relay-unk", false, false, None, "relay/unk"),
        );
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("relay-unk", r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 2, "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("cannot be shown to have stopped"), "{text}");

        // Already accepted: names `git merge <branch>`.
        write_run_json(
            logs.path(),
            "relay-ok",
            &mk("relay-ok", true, true, None, "relay/ok"),
        );
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("relay-ok", r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 2, "{text}");
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.contains("git merge --no-edit relay/ok"), "{text}");
        assert!(
            text.contains(
                "To change it further: pipishrimp relay --resume relay-ok \"<what to change>\""
            ),
            "{text}"
        );

        // Branch no longer exists.
        write_run_json(
            logs.path(),
            "relay-nobr",
            &mk("relay-nobr", true, false, None, "relay/gone"),
        );
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("relay-nobr", r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 2, "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("no longer exists"), "{text}");

        // Repository cannot be found.
        let mut norepo = mk("relay-norepo", true, false, None, "relay/nr");
        norepo["repo"] = json!("/definitely/missing/repo");
        norepo["worktree"] = json!("/definitely/missing/wt");
        norepo["git_dir"] = json!("/definitely/missing/gitdir");
        write_run_json(logs.path(), "relay-norepo", &norepo);
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("relay-norepo", other.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 2, "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("cannot be found"), "{text}");

        assert!(git(r.path(), &["branch", "--list", "relay/*"])
            .trim()
            .is_empty());
        assert_eq!(crate::relay_log::runs(logs.path()).len(), 7);
    }

    #[test]
    fn resume_inherits_options_allows_overrides_and_logs_resumed_from() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "true");
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(123));
        o.accept_timeout = Duration::from_secs(45);
        o.idle_timeout = Some(Duration::from_secs(77));
        o.repair = 2;
        o.wait_for_limit = Some(Duration::from_secs(300));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let first_text = String::from_utf8(out).unwrap();
        let first = crate::relay_log::runs(logs.path())[0].clone();
        let first_id = first["id"].as_str().unwrap().to_string();
        assert_eq!(first["accept_timeout"], 45);
        assert_eq!(first["stage_timeout"], 123);
        assert_eq!(first["idle_timeout"], 77);
        assert_eq!(first["repair"], 2);
        assert_eq!(first["wait_for_limit"], 300);
        assert_eq!(first["subdir"], "");
        assert!(
            first_text.contains(&format!("Continue:  pipishrimp relay --resume {first_id}")),
            "{first_text}"
        );

        // Strip option fields to verify older records fall back to defaults.
        let mut legacy = first.clone();
        legacy["id"] = json!("relay-legacy");
        legacy["started"] = json!(1);
        if let Some(obj) = legacy.as_object_mut() {
            for k in [
                "accept_timeout",
                "stage_timeout",
                "idle_timeout",
                "repair",
                "link",
                "wait_for_limit",
                "subdir",
            ] {
                obj.remove(k);
            }
        }
        write_run_json(logs.path(), "relay-legacy", &legacy);
        let mut req_legacy = resume_req("relay-legacy", r.path(), logs.path());
        req_legacy.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req_legacy), 0);
        let legacy_resumed_id = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == "relay-legacy")
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let legacy_resumed = read_run_json(logs.path(), &legacy_resumed_id);
        assert_eq!(
            legacy_resumed["accept_timeout"],
            DEFAULT_ACCEPT_TIMEOUT_SECS
        );
        assert_eq!(legacy_resumed["stage_timeout"], DEFAULT_STAGE_TIMEOUT_SECS);
        assert_eq!(legacy_resumed["idle_timeout"], DEFAULT_IDLE_TIMEOUT_SECS);
        assert_eq!(legacy_resumed["repair"], DEFAULT_REPAIR_ROUNDS);
        assert!(legacy_resumed["wait_for_limit"].is_null());

        // Resume the first run with overrides for chain and idle_timeout=0; others inherited.
        let mut req = resume_req(&first_id, r.path(), logs.path());
        req.chain = Some(vec!["cursor-agent".to_string()]);
        req.idle_timeout = Some(None);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req), 0);
        let resumed_text = String::from_utf8(out).unwrap();
        assert!(
            resumed_text.contains(&format!("resuming {first_id}")),
            "{resumed_text}"
        );
        assert!(!resumed_text.contains("Continue:"), "{resumed_text}");
        let resumed = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == first_id.as_str())
            .unwrap();
        let resumed_id = resumed["id"].as_str().unwrap();
        assert_ne!(resumed_id, first_id);
        assert_ne!(resumed["branch"], first["branch"]);
        assert_eq!(resumed["accept_timeout"], 45);
        assert_eq!(resumed["stage_timeout"], 123);
        assert_eq!(resumed["idle_timeout"], 0);
        assert_eq!(resumed["repair"], 2);
        assert_eq!(resumed["wait_for_limit"], 300);
        assert_eq!(resumed["base"], first["base"]);

        let mut log_out = Vec::new();
        assert_eq!(
            crate::relay_log::show(
                &mut log_out,
                logs.path(),
                r.path(),
                Some(resumed_id),
                false,
                false
            ),
            0
        );
        let log_text = String::from_utf8(log_out).unwrap();
        assert!(
            log_text.contains(&format!("resumed from {first_id}")),
            "{log_text}"
        );
    }

    #[test]
    fn resume_works_from_another_dir_and_falls_back_when_subdir_is_gone() {
        let bin = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "true");
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        std::fs::create_dir_all(r.path().join("pkg/app")).unwrap();
        std::fs::write(r.path().join("pkg/app/state.txt"), "broken\n").unwrap();
        std::fs::create_dir_all(r.path().join("other")).unwrap();
        std::fs::write(r.path().join("other/state.txt"), "broken\n").unwrap();
        git(r.path(), &["add", "-A"]);
        git(r.path(), &["commit", "-q", "-m", "subdirs"]);
        let logs = tempfile::tempdir().unwrap();

        let mut o = opts(&r.path().join("pkg/app"), &["agy"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let first = crate::relay_log::runs(logs.path())[0].clone();
        let first_id = first["id"].as_str().unwrap().to_string();
        assert_eq!(first["subdir"], "pkg/app");

        // Called from an unrelated directory: still runs in pkg/app/.
        let mut req = resume_req(&first_id, outside.path(), logs.path());
        req.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("working in pkg/app/"), "{text}");
        let resumed = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == first_id.as_str())
            .unwrap();
        let branch = resumed["branch"].as_str().unwrap();
        assert_eq!(
            git(r.path(), &["show", &format!("{branch}:pkg/app/state.txt")]).trim(),
            "fixed"
        );
        assert_eq!(
            git(r.path(), &["show", &format!("{branch}:state.txt")]).trim(),
            "broken"
        );

        // Without the accepted continuation's record, the first run can be resumed again.
        let done = resumed["id"].as_str().unwrap();
        std::fs::remove_dir_all(logs.path().join(done)).unwrap();

        // Remove pkg/app from the checkout and resume from <repo>/other (same repository).
        // Because the record has `subdir: "pkg/app"`, it still runs in pkg/app/.
        std::fs::remove_dir_all(r.path().join("pkg/app")).unwrap();
        let mut req2 = resume_req(&first_id, &r.path().join("other"), logs.path());
        req2.chain = Some(vec!["agy".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req2), 1);
        let text2 = String::from_utf8(out).unwrap();
        assert!(text2.contains("working in pkg/app/"), "{text2}");
        let r2 = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == first_id.as_str() && v["accepted"] == false)
            .unwrap();
        let r2_id = r2["id"].as_str().unwrap().to_string();
        assert_eq!(r2["subdir"], "pkg/app");

        // Second resume from outside also keeps `pkg/app/`.
        let mut req3 = resume_req(&r2_id, outside.path(), logs.path());
        req3.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req3), 0);
        let text3 = String::from_utf8(out).unwrap();
        assert!(text3.contains("working in pkg/app/"), "{text3}");

        // Legacy record with no `subdir` field falls back to the directory.
        let mut legacy = first.clone();
        legacy["id"] = json!("relay-no-subdir");
        legacy.as_object_mut().unwrap().remove("subdir");
        write_run_json(logs.path(), "relay-no-subdir", &legacy);
        let mut req4 = resume_req("relay-no-subdir", &r.path().join("other"), logs.path());
        req4.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req4), 0);
        let text4 = String::from_utf8(out).unwrap();
        assert!(text4.contains("working in other/"), "{text4}");
    }

    #[test]
    fn resume_carries_over_dirty_worktree_without_touching_index_branch_or_hooks() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "true");
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "echo \"$2\" > {}/prompt.txt; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let r = repo();
        std::fs::write(r.path().join(".gitignore"), "ignored.log\n").unwrap();
        std::fs::write(r.path().join("delete_me.txt"), "bye\n").unwrap();
        git(r.path(), &["add", "-A"]);
        git(r.path(), &["commit", "-q", "-m", "add fixture"]);
        let original_base = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();
        let logs = tempfile::tempdir().unwrap();

        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let first = crate::relay_log::runs(logs.path())[0].clone();
        let first_id = first["id"].as_str().unwrap().to_string();
        let old_branch = first["branch"].as_str().unwrap().to_string();
        let old_wt = PathBuf::from(first["worktree"].as_str().unwrap());
        let old_tip_before = git(r.path(), &["rev-parse", &old_branch])
            .trim()
            .to_string();

        // Make old worktree dirty with staged, modified, deleted, untracked, and ignored files.
        std::fs::write(old_wt.join("staged.txt"), "staged\n").unwrap();
        git(&old_wt, &["add", "staged.txt"]);
        std::fs::write(old_wt.join("state.txt"), "fixed\n").unwrap();
        std::fs::remove_file(old_wt.join("delete_me.txt")).unwrap();
        std::fs::write(old_wt.join("untracked.txt"), "untracked\n").unwrap();
        std::fs::write(old_wt.join("ignored.log"), "secret-ignored\n").unwrap();
        let old_index_before = worktree_index_bytes(&old_wt);

        // Install a failing pre-commit hook.
        let hook = r.path().join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut req = resume_req(&first_id, r.path(), logs.path());
        req.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(&format!("resuming {first_id}")), "{text}");
        assert!(text.contains("carried over"), "{text}");
        // Even though `state.txt` already says `fixed`, dirty carry-over must run an agent.
        assert!(text.contains("stage 1"), "{text}");
        assert!(!text.contains("without another agent"), "{text}");

        // Old branch, index, and files are unchanged.
        assert_eq!(
            git(r.path(), &["rev-parse", &old_branch]).trim(),
            old_tip_before
        );
        assert_eq!(worktree_index_bytes(&old_wt), old_index_before);
        assert!(old_wt.join("untracked.txt").is_file());
        assert_eq!(
            std::fs::read_to_string(old_wt.join("state.txt")).unwrap(),
            "fixed\n"
        );

        let resumed = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == first_id.as_str())
            .unwrap();
        assert_eq!(resumed["base"], original_base);
        let new_branch = resumed["branch"].as_str().unwrap();
        let new_wt = PathBuf::from(resumed["worktree"].as_str().unwrap());
        assert_eq!(
            std::fs::read_to_string(new_wt.join("staged.txt")).unwrap(),
            "staged\n"
        );
        assert_eq!(
            std::fs::read_to_string(new_wt.join("untracked.txt")).unwrap(),
            "untracked\n"
        );
        assert!(!new_wt.join("delete_me.txt").exists());
        assert!(!new_wt.join("ignored.log").exists());
        let log_msgs = git(
            r.path(),
            &[
                "log",
                "--format=%s",
                &format!("{old_tip_before}..{new_branch}"),
            ],
        );
        assert!(log_msgs.contains(&first_id), "{log_msgs}");
        let prompt = std::fs::read_to_string(rec.path().join("prompt.txt")).unwrap();
        assert!(prompt.contains("already passes"), "{prompt}");
    }

    #[test]
    fn resume_skips_carry_over_when_old_worktree_switched_branch_or_is_missing() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "true");
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let first = crate::relay_log::runs(logs.path())[0].clone();
        let first_id = first["id"].as_str().unwrap().to_string();
        let old_wt = PathBuf::from(first["worktree"].as_str().unwrap());

        git(&old_wt, &["checkout", "-q", "-b", "elsewhere"]);
        std::fs::write(old_wt.join("dirty.txt"), "nope\n").unwrap();
        let mut req = resume_req(&first_id, r.path(), logs.path());
        req.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("were not carried over"), "{text}");
        let resumed = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == first_id.as_str())
            .unwrap();
        let new_wt = PathBuf::from(resumed["worktree"].as_str().unwrap());
        assert!(!new_wt.join("dirty.txt").exists());

        // Missing old worktree is fine.
        std::fs::remove_dir_all(&old_wt).unwrap();
        // Without the accepted continuation's record, the first run can be resumed again.
        let done = resumed["id"].as_str().unwrap();
        std::fs::remove_dir_all(logs.path().join(done)).unwrap();
        let mut req2 = resume_req(&first_id, r.path(), logs.path());
        req2.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req2), 0);
    }

    #[test]
    fn resume_accepts_without_another_agent_only_when_check_was_unanswered_and_clean() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let base = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();
        git(r.path(), &["branch", "relay/unans", &base]);
        // Put the agent's committed fix on the old branch tip.
        let wt_tmp = tempfile::tempdir().unwrap();
        let wt_dir = wt_tmp.path().join("old-wt");
        git(
            r.path(),
            &[
                "worktree",
                "add",
                "-q",
                &wt_dir.to_string_lossy(),
                "relay/unans",
            ],
        );
        std::fs::write(wt_dir.join("state.txt"), "fixed\n").unwrap();
        git(&wt_dir, &["add", "-A"]);
        git(&wt_dir, &["commit", "-q", "-m", "fix"]);

        // Case A: host unavailable with clean last stage and no preflight.
        let make_rec = |id: &str, stage: serde_json::Value, preflight: Option<&str>| {
            let mut v = json!({
                "id": id,
                "started": 1_000,
                "finished": true,
                "accepted": false,
                "task": "make state.txt say fixed",
                "chain": ["agy"],
                "accept": "grep -q fixed state.txt",
                "repo": r.path().display().to_string(),
                "base": base,
                "branch": "relay/unans",
                "worktree": wt_dir.display().to_string(),
                "stages": [stage],
            });
            if let Some(p) = preflight {
                v["preflight"] = json!(p);
            }
            v
        };
        write_run_json(
            logs.path(),
            "relay-unans-host",
            &make_rec(
                "relay-unans-host",
                json!({
                    "n": 1, "agent": "agy", "how": "finished", "exit": 0,
                    "timed_out": false, "stalled": false, "ended_early": false,
                    "result_error": false, "out_of_usage": false, "usage_limit": null,
                    "accepted": false, "accept_timed_out": false,
                    "accept_unavailable": "ssh exited 255", "settled": "Ours",
                    "check_secs": 1, "files": 1,
                }),
                None,
            ),
        );
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("relay-unans-host", r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("without another agent"), "{text}");
        assert!(text.contains("Accepted. Review:"), "{text}");
        assert!(!text.contains("check these first"), "{text}");
        assert!(!text.contains("stage 1"), "{text}");

        // Case B: interrupted during acceptance check with clean last stage.
        write_run_json(
            logs.path(),
            "relay-unans-int",
            &make_rec(
                "relay-unans-int",
                json!({
                    "n": 1, "agent": "agy", "how": "interrupted (SIGINT) (acceptance interrupted)",
                    "exit": 0, "timed_out": false, "stalled": false, "ended_early": false,
                    "result_error": false, "interrupted": true, "out_of_usage": false,
                    "usage_limit": null, "accepted": false, "accept_timed_out": false,
                    "settled": "Ours", "check_secs": 2, "files": 1,
                }),
                None,
            ),
        );
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("relay-unans-int", r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("without another agent"), "{text}");
        assert!(!text.contains("stage 1"), "{text}");

        // Case C: preflight was recorded ("passes") -> must run an agent.
        write_run_json(
            logs.path(),
            "relay-preflight",
            &make_rec(
                "relay-preflight",
                json!({
                    "n": 1, "agent": "agy", "how": "finished", "exit": 0,
                    "timed_out": false, "stalled": false, "ended_early": false,
                    "result_error": false, "out_of_usage": false, "usage_limit": null,
                    "accepted": false, "accept_timed_out": false,
                    "accept_unavailable": "ssh exited 255", "settled": "Ours",
                    "check_secs": 1, "files": 1,
                }),
                Some("passes"),
            ),
        );
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("relay-preflight", r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("stage 1"), "{text}");
        assert!(!text.contains("without another agent"), "{text}");

        // Case D: last stage had result_error -> must run an agent.
        write_run_json(
            logs.path(),
            "relay-reserr",
            &make_rec(
                "relay-reserr",
                json!({
                    "n": 1, "agent": "agy", "how": "interrupted (SIGINT) (acceptance interrupted)",
                    "exit": 0, "timed_out": false, "stalled": false, "ended_early": false,
                    "result_error": true, "interrupted": true, "out_of_usage": false,
                    "usage_limit": null, "accepted": false, "accept_timed_out": false,
                    "settled": "Ours", "check_secs": 2, "files": 1,
                }),
                None,
            ),
        );
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("relay-reserr", r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("stage 1"), "{text}");
        assert!(!text.contains("without another agent"), "{text}");
    }

    #[test]
    fn resume_sends_handoff_or_bare_task_and_handles_exhausted_agents() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo 'out of usage' >&2; exit 1");
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "echo \"$2\" > {}/prompt.txt; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let r = repo();
        let base = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();
        let logs = tempfile::tempdir().unwrap();

        // Empty run (no stage, no changes) -> bare task.
        git(r.path(), &["branch", "relay/empty", &base]);
        write_run_json(
            logs.path(),
            "relay-empty",
            &json!({
                "id": "relay-empty", "started": 1_000, "finished": true, "accepted": false,
                "task": "make state.txt say fixed", "chain": ["cursor-agent"],
                "accept": "grep -q fixed state.txt", "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/empty", "worktree": "/no/such/wt", "stages": [],
            }),
        );
        let mut out = Vec::new();
        assert_eq!(
            run_resume(
                &mut out,
                bin.path().as_os_str(),
                &resume_req("relay-empty", r.path(), logs.path())
            ),
            0
        );
        assert_eq!(
            std::fs::read_to_string(rec.path().join("prompt.txt"))
                .unwrap()
                .trim(),
            format!("make state.txt say fixed\n\n{STASH_NOTE}\n{ALONE_NOTE}")
        );

        // Exhausted agent with future reset time is skipped; next agent gets hand-off packet.
        let future = default_now_secs() + 3600;
        write_run_json(
            logs.path(),
            "relay-ex",
            &json!({
                "id": "relay-ex", "started": 1_000, "finished": true, "accepted": false,
                "task": "make state.txt say fixed", "chain": ["agy", "cursor-agent"],
                "accept": "grep -q fixed state.txt", "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/empty", "worktree": "/no/such/wt",
                "stages": [{
                    "n": 1, "agent": "agy", "how": "exit 1", "exit": 1,
                    "out_of_usage": true, "usage_limit": "usage limit reached",
                    "resets_at": future, "accepted": false, "files": 0,
                }],
            }),
        );
        let mut out = Vec::new();
        assert_eq!(
            run_resume(
                &mut out,
                bin.path().as_os_str(),
                &resume_req("relay-ex", r.path(), logs.path())
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("skipping agy"), "{text}");
        let prompt = std::fs::read_to_string(rec.path().join("prompt.txt")).unwrap();
        assert!(
            !prompt.contains("This is stage")
                && !prompt.contains("previous agent")
                && !prompt.contains("ran out of its plan's usage")
                && prompt.contains("Acceptance command: grep -q fixed state.txt")
                && prompt.contains("Result of running the acceptance command"),
            "{prompt}"
        );

        // With --wait-for-limit, a short future reset is waited for and retried.
        use std::sync::atomic::AtomicUsize;
        let base_now = 1_700_000_000_i64;
        let soon = base_now + 10;
        let calls = AtomicUsize::new(0);
        let get_now = || {
            if calls.fetch_add(1, Ordering::SeqCst) < 3 {
                base_now
            } else {
                soon
            }
        };
        let wait_clock = WaitClock {
            now_secs: &get_now,
            margin: Duration::ZERO,
            poll_step: Duration::from_millis(20),
            remote_retry_pause: Duration::from_millis(50),
        };
        script(bin.path(), "agy", "echo fixed > state.txt");
        write_run_json(
            logs.path(),
            "relay-wait",
            &json!({
                "id": "relay-wait", "started": 1_000, "finished": true, "accepted": false,
                "task": "make state.txt say fixed", "chain": ["agy"],
                "accept": "grep -q fixed state.txt", "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/empty", "worktree": "/no/such/wt",
                "stages": [{
                    "n": 1, "agent": "agy", "how": "exit 1", "exit": 1,
                    "out_of_usage": true, "usage_limit": "usage limit reached",
                    "resets_at": soon, "accepted": false, "files": 0,
                }],
            }),
        );
        let mut req = resume_req("relay-wait", r.path(), logs.path());
        req.wait_for_limit = Some(Duration::from_secs(30));
        let mut out = Vec::new();
        let code = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req,
            &StopFlag::new(),
            &wait_clock,
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("waiting for agy usage limit to reset"),
            "{text}"
        );

        // A reset time already in the past does not skip the agent.
        let past = default_now_secs() - 60;
        write_run_json(
            logs.path(),
            "relay-past",
            &json!({
                "id": "relay-past", "started": 1_000, "finished": true, "accepted": false,
                "task": "make state.txt say fixed", "chain": ["agy"],
                "accept": "grep -q fixed state.txt", "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/empty", "worktree": "/no/such/wt",
                "stages": [{
                    "n": 1, "agent": "agy", "how": "exit 1", "exit": 1,
                    "out_of_usage": true, "usage_limit": "usage limit reached",
                    "resets_at": past, "accepted": false, "files": 0,
                }],
            }),
        );
        let mut out = Vec::new();
        assert_eq!(
            run_resume(
                &mut out,
                bin.path().as_os_str(),
                &resume_req("relay-past", r.path(), logs.path())
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("skipping agy"), "{text}");
    }

    #[test]
    fn resume_of_a_resume_keeps_original_base_and_remote_preflight_checks_carried_work() {
        let bin = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root.path().join("repo");
        init_remote_repo(&remote);
        fake_ssh(bin.path());
        script(bin.path(), "agy", "echo one > a.txt");
        script(bin.path(), "cursor-agent", "echo two > b.txt");
        script(bin.path(), "claude", "echo fixed > state.txt");
        let r = repo();
        let original_base = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();
        let logs = tempfile::tempdir().unwrap();

        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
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
        assert_eq!(code, 1, "{}", String::from_utf8_lossy(&out));
        let r1 = crate::relay_log::runs(logs.path())[0].clone();
        let r1_id = r1["id"].as_str().unwrap().to_string();

        // Resume 1: adds b.txt, still fails.
        let mut req1 = resume_req(&r1_id, r.path(), logs.path());
        req1.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        let code = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req1,
            &StopFlag::new(),
            &fast_clock(),
        );
        assert_eq!(code, 1, "{}", String::from_utf8_lossy(&out));
        let r2 = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == r1_id.as_str())
            .unwrap();
        let r2_id = r2["id"].as_str().unwrap().to_string();
        assert_eq!(r2["base"], original_base);

        // Resume 2: remote preflight must see a.txt and b.txt (the carried-over work, not base).
        let mut req2 = resume_req(&r2_id, r.path(), logs.path());
        req2.chain = Some(vec!["claude".to_string()]);
        req2.accept = Some("test -f a.txt && test -f b.txt && grep -q fixed state.txt".to_string());
        let mut out = Vec::new();
        let code = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req2,
            &StopFlag::new(),
            &fast_clock(),
        );
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
        let r3 = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == r2_id.as_str())
            .unwrap();
        assert_eq!(r3["base"], original_base);
        let b3 = r3["branch"].as_str().unwrap();
        let changed = git(
            r.path(),
            &["diff", "--name-only", &format!("{original_base}..{b3}")],
        );
        assert!(
            changed.contains("a.txt") && changed.contains("b.txt") && changed.contains("state.txt"),
            "{changed}"
        );
        // Also verify remote preflight sees carried-over work directly via check command passing
        // only when a.txt exists (fails on original_base).
        // Without the accepted continuation's record, the second run can be resumed again.
        let done = r3["id"].as_str().unwrap();
        std::fs::remove_dir_all(logs.path().join(done)).unwrap();
        let mut req3 = resume_req(&r2_id, r.path(), logs.path());
        req3.accept = Some("test -f a.txt && test -f b.txt".to_string());
        let mut out = Vec::new();
        let code = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req3,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text3 = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text3}");
        assert!(
            text3.contains("already passes on the carried-over work"),
            "remote preflight should check carried-over work, not original base: {text3}"
        );
    }

    #[test]
    fn continue_hint_is_printed_only_when_not_accepted_and_logged() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "true");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();

        // No log_root -> no Continue hint.
        let o = opts(r.path(), &["agy"], Duration::from_secs(10));
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        assert!(!String::from_utf8(out).unwrap().contains("Continue:"));

        // Interrupted with log_root -> Continue hint.
        let stop = StopFlag::new();
        stop.request(130);
        let mut o_int = opts(r.path(), &["agy"], Duration::from_secs(10));
        o_int.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(
            run_with_stop(&mut out, bin.path().as_os_str(), &o_int, &stop),
            130
        );
        let text = String::from_utf8(out).unwrap();
        // Stopped before worktree/record created, so no Continue hint here.
        assert!(!text.contains("Continue:"), "{text}");

        // Interrupted during a stage with log_root -> Continue hint.
        let rec = tempfile::tempdir().unwrap();
        let started = rec.path().join("started");
        script(
            bin.path(),
            "agy",
            &format!("touch '{}'; sleep 30", started.display()),
        );
        let stop = StopFlag::new();
        let mut o_mid = opts(r.path(), &["agy"], Duration::from_secs(20));
        o_mid.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = std::thread::scope(|s| {
            s.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !started.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if started.exists() {
                    stop.request(130);
                }
            });
            run_with_stop(&mut out, bin.path().as_os_str(), &o_mid, &stop)
        });
        assert_eq!(code, 130);
        let text = String::from_utf8(out).unwrap();
        let id_mid = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            text.contains("Interrupted.")
                && text.contains(&format!("Continue:  pipishrimp relay --resume {id_mid}")),
            "{text}"
        );

        // Out of usage with passing check -> Not finished + Continue hint.
        let logs2 = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "claude",
            "echo fixed > state.txt; echo 'Error: usage limit reached' >&2; exit 1",
        );
        let mut o_ou = opts(r.path(), &["claude"], Duration::from_secs(10));
        o_ou.log_root = Some(logs2.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o_ou), 1);
        let text = String::from_utf8(out).unwrap();
        let id = crate::relay_log::runs(logs2.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            text.contains("Not finished:")
                && text.contains(&format!("Continue:  pipishrimp relay --resume {id}")),
            "{text}"
        );
    }

    #[test]
    fn resume_carries_untracked_files_when_show_untracked_is_no() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "true");
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let first = crate::relay_log::runs(logs.path())[0].clone();
        let first_id = first["id"].as_str().unwrap().to_string();
        let old_wt = PathBuf::from(first["worktree"].as_str().unwrap());

        git(&old_wt, &["config", "status.showUntrackedFiles", "no"]);
        std::fs::write(old_wt.join("new_file.txt"), "hello\n").unwrap();

        let mut req = resume_req(&first_id, r.path(), logs.path());
        req.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req), 0);
        let resumed = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == first_id.as_str())
            .unwrap();
        let new_wt = PathBuf::from(resumed["worktree"].as_str().unwrap());
        assert_eq!(
            std::fs::read_to_string(new_wt.join("new_file.txt")).unwrap(),
            "hello\n"
        );
    }

    /// Without the accepted continuation's record, an older run can be resumed again.
    fn forget_continuations(logs: &Path) {
        for v in crate::relay_log::runs(logs) {
            if v["resumed_from"].is_string() && v["accepted"] == true {
                std::fs::remove_dir_all(logs.join(v["id"].as_str().unwrap())).unwrap();
            }
        }
    }

    #[test]
    fn resume_notes_commits_and_dirt_on_other_branch_or_detached_head() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "true");
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let first = crate::relay_log::runs(logs.path())[0].clone();
        let first_id = first["id"].as_str().unwrap().to_string();
        let old_wt = PathBuf::from(first["worktree"].as_str().unwrap());
        let old_tip = git(&old_wt, &["rev-parse", "HEAD"]).trim().to_string();

        // Other branch, 0 commits ahead, clean -> NO note.
        git(&old_wt, &["checkout", "-q", "-b", "same-clean"]);
        let mut req = resume_req(&first_id, r.path(), logs.path());
        req.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("old worktree"), "{text}");

        // Other branch, 2 commits ahead, clean -> names branch, count, git merge; no uncommitted.
        std::fs::write(old_wt.join("c1.txt"), "1\n").unwrap();
        git(&old_wt, &["add", "c1.txt"]);
        git(&old_wt, &["commit", "-q", "-m", "c1"]);
        std::fs::write(old_wt.join("c2.txt"), "2\n").unwrap();
        git(&old_wt, &["add", "c2.txt"]);
        git(&old_wt, &["commit", "-q", "-m", "c2"]);
        forget_continuations(logs.path());
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("same-clean")
                && text.contains("2 commits")
                && text.contains("git merge --no-edit same-clean"),
            "{text}"
        );
        assert!(!text.contains("uncommitted"), "{text}");

        // Detached HEAD, 1 commit ahead, plus dirty file -> names sha, count, git merge, uncommitted.
        git(&old_wt, &["checkout", "-q", "--detach", &old_tip]);
        std::fs::write(old_wt.join("d1.txt"), "d1\n").unwrap();
        git(&old_wt, &["add", "d1.txt"]);
        git(&old_wt, &["commit", "-q", "-m", "d1"]);
        let detached_sha = git(&old_wt, &["rev-parse", "HEAD"]).trim().to_string();
        std::fs::write(old_wt.join("dirty.txt"), "dirty\n").unwrap();
        forget_continuations(logs.path());
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(&detached_sha)
                && text.contains("1 commit")
                && text.contains(&format!("git merge --no-edit {detached_sha}"))
                && text.contains("uncommitted"),
            "{text}"
        );

        // Other branch, 0 commits ahead, dirty only -> mentions uncommitted, not commits.
        git(
            &old_wt,
            &["checkout", "-q", "-f", "-b", "same-dirty", &old_tip],
        );
        std::fs::write(old_wt.join("dirty2.txt"), "dirty\n").unwrap();
        forget_continuations(logs.path());
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("were not carried over"), "{text}");
        assert!(
            !text.contains("commit not on") && !text.contains("commits not on"),
            "{text}"
        );
    }

    #[test]
    fn resume_notes_new_nested_repo_and_dirty_submodule() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "true");
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let sub_src = tempfile::tempdir().unwrap();
        std::fs::write(sub_src.path().join("s.txt"), "sub\n").unwrap();
        git(sub_src.path(), &["init", "-q"]);
        git(sub_src.path(), &["add", "-A"]);
        git(sub_src.path(), &["commit", "-q", "-m", "sub base"]);
        git(
            r.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &sub_src.path().to_string_lossy(),
                "submod",
            ],
        );
        git(r.path(), &["commit", "-q", "-m", "add submod"]);

        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let first = crate::relay_log::runs(logs.path())[0].clone();
        let first_id = first["id"].as_str().unwrap().to_string();
        let old_wt = PathBuf::from(first["worktree"].as_str().unwrap());

        // Populate submodule in old_wt and dirty it (only dirty thing in old_wt).
        git(
            &old_wt,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "--init",
                "-q",
            ],
        );
        std::fs::write(old_wt.join("submod/s.txt"), "changed\n").unwrap();
        // The note must not depend on this setting.
        git(&old_wt, &["config", "diff.ignoreSubmodules", "all"]);
        let mut req = resume_req(&first_id, r.path(), logs.path());
        req.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("submod") && text.contains(&old_wt.display().to_string()),
            "{text}"
        );

        // Also add a new nested repo with a commit.
        let nested = old_wt.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("n.txt"), "n\n").unwrap();
        git(&nested, &["init", "-q"]);
        git(&nested, &["add", "-A"]);
        git(&nested, &["commit", "-q", "-m", "nested"]);
        forget_continuations(logs.path());
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req), 0);
        let text2 = String::from_utf8(out).unwrap();
        assert!(
            text2.contains("nested")
                && text2.contains("submod")
                && text2.contains(&old_wt.display().to_string()),
            "{text2}"
        );
    }

    #[test]
    fn resume_notes_a_nested_repo_an_earlier_stage_committed() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "git init -q lib && cd lib && echo a > f && git add f && git -c user.name=a -c user.email=a@a commit -qm s",
        );
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let first = crate::relay_log::runs(logs.path())[0].clone();
        let first_id = first["id"].as_str().unwrap().to_string();
        let old_wt = PathBuf::from(first["worktree"].as_str().unwrap());
        assert_eq!(git(&old_wt, &["status", "--porcelain"]).trim(), "");

        let mut req = resume_req(&first_id, r.path(), logs.path());
        req.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("note: lib is a submodule or nested repository"),
            "{text}"
        );
    }

    #[test]
    fn resume_continues_when_git_add_fails_on_empty_nested_repo() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "true");
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let first = crate::relay_log::runs(logs.path())[0].clone();
        let first_id = first["id"].as_str().unwrap().to_string();
        let old_wt = PathBuf::from(first["worktree"].as_str().unwrap());

        git(&old_wt, &["init", "-q", "empty_nested"]);
        std::fs::write(old_wt.join("keep.txt"), "kept\n").unwrap();

        let mut req = resume_req(&first_id, r.path(), logs.path());
        req.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("could not be staged")
                && text.contains("empty_nested")
                && text.contains(&old_wt.display().to_string()),
            "{text}"
        );
        let resumed = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == first_id.as_str())
            .unwrap();
        let new_wt = PathBuf::from(resumed["worktree"].as_str().unwrap());
        assert_eq!(
            std::fs::read_to_string(new_wt.join("keep.txt")).unwrap(),
            "kept\n"
        );
    }

    #[test]
    fn resume_carries_over_unfinished_merge_and_names_conflict_files() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "true");
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let first = crate::relay_log::runs(logs.path())[0].clone();
        let first_id = first["id"].as_str().unwrap().to_string();
        let old_branch = first["branch"].as_str().unwrap().to_string();
        let old_wt = PathBuf::from(first["worktree"].as_str().unwrap());

        git(&old_wt, &["checkout", "-q", "-b", "side"]);
        std::fs::write(old_wt.join("state.txt"), "from-side\n").unwrap();
        git(&old_wt, &["add", "state.txt"]);
        git(&old_wt, &["commit", "-q", "-m", "side"]);
        git(&old_wt, &["checkout", "-q", &old_branch]);
        std::fs::write(old_wt.join("state.txt"), "from-ours\n").unwrap();
        git(&old_wt, &["add", "state.txt"]);
        git(&old_wt, &["commit", "-q", "-m", "ours"]);
        let _ = git(&old_wt, &["merge", "side"]);

        let mut req = resume_req(&first_id, r.path(), logs.path());
        req.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("conflict markers") && text.contains("state.txt"),
            "{text}"
        );
        let resumed = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == first_id.as_str())
            .unwrap();
        let new_branch = resumed["branch"].as_str().unwrap();
        let carried_tip = git(r.path(), &["rev-parse", &format!("{new_branch}~1")])
            .trim()
            .to_string();
        let content = git(r.path(), &["show", &format!("{carried_tip}:state.txt")]);
        assert!(content.contains("<<<<<<<"), "{content}");
    }

    #[test]
    fn accept_check_dirt_is_restored_except_when_stage_not_taken() {
        let bin = tempfile::tempdir().unwrap();
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        // Files the check created must be seen with this setting too.
        git(r.path(), &["config", "status.showUntrackedFiles", "no"]);

        // (a) Run ends without acceptance after a taken stage whose check wrote a file -> restored.
        script(bin.path(), "agy", "echo attempt > attempt.txt");
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept = "echo dirt > check_dirty.txt; echo changed > state.txt; exit 1".into();
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let r1 = crate::relay_log::runs(logs.path())[0].clone();
        let wt1 = PathBuf::from(r1["worktree"].as_str().unwrap());
        assert!(!wt1.join("check_dirty.txt").exists());
        assert_eq!(
            std::fs::read_to_string(wt1.join("state.txt")).unwrap(),
            "broken\n"
        );

        // (a2) The same when the check only created a file.
        let mut o_new = opts(r.path(), &["agy"], Duration::from_secs(20));
        o_new.accept = "echo dirt > check_dirty.txt; exit 1".into();
        let logs_new = tempfile::tempdir().unwrap();
        o_new.log_root = Some(logs_new.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o_new), 1);
        let r_new = crate::relay_log::runs(logs_new.path())[0].clone();
        let wt_new = PathBuf::from(r_new["worktree"].as_str().unwrap());
        assert!(!wt_new.join("check_dirty.txt").exists());

        // (b) Stage check interrupted after writing a file -> restored.
        let rec = tempfile::tempdir().unwrap();
        let stage_started = rec.path().join("stage_check_started");
        let mut o_int = opts(r.path(), &["agy"], Duration::from_secs(20));
        o_int.accept = format!(
            "if [ -f attempt.txt ]; then echo dirt > check_dirty.txt; touch '{}'; sleep 30; fi; exit 1",
            stage_started.display()
        );
        let logs_int = tempfile::tempdir().unwrap();
        o_int.log_root = Some(logs_int.path().to_path_buf());
        let stop = StopFlag::new();
        let mut out = Vec::new();
        let code = std::thread::scope(|s| {
            s.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !stage_started.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if stage_started.exists() {
                    stop.request(130);
                }
            });
            run_with_stop(&mut out, bin.path().as_os_str(), &o_int, &stop)
        });
        assert_eq!(code, 130);
        let r2 = crate::relay_log::runs(logs_int.path())[0].clone();
        assert_eq!(r2["stages"].as_array().unwrap().len(), 1, "{r2}");
        let wt2 = PathBuf::from(r2["worktree"].as_str().unwrap());
        assert!(!wt2.join("check_dirty.txt").exists());

        // (c) Preflight check interrupted after writing a file -> restored.
        let pre_started = rec.path().join("pre_check_started");
        let mut o_pre = opts(r.path(), &["agy"], Duration::from_secs(20));
        o_pre.accept = format!(
            "echo dirt > pre_dirty.txt; touch '{}'; sleep 30",
            pre_started.display()
        );
        let logs_pre = tempfile::tempdir().unwrap();
        o_pre.log_root = Some(logs_pre.path().to_path_buf());
        let stop2 = StopFlag::new();
        let mut out = Vec::new();
        let code = std::thread::scope(|s| {
            s.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !pre_started.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if pre_started.exists() {
                    stop2.request(130);
                }
            });
            run_with_stop(&mut out, bin.path().as_os_str(), &o_pre, &stop2)
        });
        assert_eq!(code, 130);
        let r3 = crate::relay_log::runs(logs_pre.path())[0].clone();
        let wt3 = PathBuf::from(r3["worktree"].as_str().unwrap());
        assert!(!wt3.join("pre_dirty.txt").exists());

        // (d) Stage not taken (CommitFailed) -> agent's dirty file must NOT be restored.
        git(
            r.path(),
            &["config", "--unset", "status.showUntrackedFiles"],
        );
        script(
            bin.path(),
            "agy",
            "git init -q empty_nested; echo agent > agent.txt",
        );
        let logs_cf = tempfile::tempdir().unwrap();
        let mut o_cf = opts(r.path(), &["agy"], Duration::from_secs(20));
        o_cf.log_root = Some(logs_cf.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o_cf), 1);
        let r_cf = crate::relay_log::runs(logs_cf.path())[0].clone();
        let wt_cf = PathBuf::from(r_cf["worktree"].as_str().unwrap());
        assert_eq!(
            std::fs::read_to_string(wt_cf.join("agent.txt")).unwrap(),
            "agent\n"
        );
    }

    #[test]
    fn resume_of_resumed_run_with_no_stages_keeps_origin_unless_carried_over() {
        let bin = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root.path().join("repo");
        init_remote_repo(&remote);
        let ssh_count = rem_root.path().join("ssh_count");
        script(
            bin.path(),
            "ssh",
            &format!(
                "n=$(cat '{0}' 2>/dev/null || echo 0)\n\
n=$((n + 1))\n\
echo \"$n\" > '{0}'\n\
if [ \"$n\" -ge 2 ]; then exit 255; fi\n\
while [ $# -gt 0 ]; do\n  case \"$1\" in\n    -o) shift 2 ;;\n    --) shift; break ;;\n    *) break ;;\n  esac\ndone\nhost=\"$1\"\nshift\nexec sh -c \"$*\"",
                ssh_count.display()
            ),
        );
        script(bin.path(), "agy", "echo fixed > state.txt");
        script(bin.path(), "cursor-agent", "echo fixed > state.txt");
        let r = repo();
        let base = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();
        let logs = tempfile::tempdir().unwrap();

        // Prepare origin run A with clean last stage, check unanswered, no preflight.
        git(r.path(), &["branch", "relay/origin", &base]);
        let wt_tmp = tempfile::tempdir().unwrap();
        let wt_a = wt_tmp.path().join("wt-a");
        git(
            r.path(),
            &[
                "worktree",
                "add",
                "-q",
                &wt_a.to_string_lossy(),
                "relay/origin",
            ],
        );
        std::fs::write(wt_a.join("state.txt"), "fixed\n").unwrap();
        git(&wt_a, &["add", "state.txt"]);
        git(&wt_a, &["commit", "-q", "-m", "fix"]);
        write_run_json(
            logs.path(),
            "relay-origin",
            &json!({
                "id": "relay-origin", "started": 1_000, "finished": true, "accepted": false,
                "task": "make state.txt say fixed", "chain": ["agy"],
                "accept": "grep -q fixed state.txt", "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/origin", "worktree": wt_a.display().to_string(),
                "stages": [{
                    "n": 1, "agent": "agy", "how": "finished", "exit": 0,
                    "timed_out": false, "stalled": false, "ended_early": false,
                    "result_error": false, "out_of_usage": false, "usage_limit": null,
                    "accepted": false, "accept_timed_out": false,
                    "accept_unavailable": "ssh exited 255", "settled": "Ours",
                    "check_secs": 1, "files": 1,
                }],
            }),
        );

        // B = resume A with remote host unavailable during preflight (stages: [], no carry-over).
        std::fs::write(&ssh_count, "0").unwrap();
        let mut req_b = resume_req("relay-origin", r.path(), logs.path());
        req_b.accept_host = Some(format!("fakehost:{}", remote.display()));
        let mut out = Vec::new();
        let code = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req_b,
            &StopFlag::new(),
            &fast_clock(),
        );
        assert_eq!(code, 1, "{}", String::from_utf8_lossy(&out));
        let b = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == "relay-origin")
            .unwrap();
        let b_id = b["id"].as_str().unwrap().to_string();
        assert!(b["stages"].as_array().unwrap().is_empty());

        // C = resume B (run locally since fakehost ssh fails).
        let mut b_local = b.clone();
        b_local.as_object_mut().unwrap().remove("accept_host");
        write_run_json(logs.path(), &b_id, &b_local);
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req(&b_id, r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("without another agent"), "{text}");
        assert!(!text.contains("stage 1"), "{text}");

        // Same case, but with an untracked file in A's old worktree -> an agent MUST run.
        forget_continuations(logs.path());
        std::fs::write(&ssh_count, "0").unwrap();
        std::fs::write(wt_a.join("untracked.txt"), "extra\n").unwrap();
        let mut out = Vec::new();
        let code = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req_b,
            &StopFlag::new(),
            &fast_clock(),
        );
        assert_eq!(code, 1, "{}", String::from_utf8_lossy(&out));
        let b2 = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == "relay-origin" && v["carried_over"] == true)
            .unwrap();
        let b2_id = b2["id"].as_str().unwrap().to_string();
        let mut b2_local = b2.clone();
        b2_local.as_object_mut().unwrap().remove("accept_host");
        write_run_json(logs.path(), &b2_id, &b2_local);
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req(&b2_id, r.path(), logs.path()),
        );
        let text2 = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text2}");
        assert!(text2.contains("stage 1"), "{text2}");
        assert!(!text2.contains("without another agent"), "{text2}");

        // Also: exhausted agent from origin survives a resumed run that ended before stage 1.
        let future = default_now_secs() + 3600;
        write_run_json(
            logs.path(),
            "relay-ex-origin",
            &json!({
                "id": "relay-ex-origin", "started": 2_000, "finished": true, "accepted": false,
                "task": "make state.txt say fixed", "chain": ["agy", "cursor-agent"],
                "accept": "grep -q fixed state.txt", "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/origin", "worktree": "/no/such/wt",
                "exhausted": { "agy": future },
                "stages": [{
                    "n": 1, "agent": "agy", "how": "exit 1", "exit": 1,
                    "out_of_usage": true, "usage_limit": "usage limit reached",
                    "resets_at": future, "accepted": false, "files": 0,
                }],
            }),
        );
        write_run_json(
            logs.path(),
            "relay-ex-empty",
            &json!({
                "id": "relay-ex-empty", "started": 2_500, "finished": false, "interrupted": true,
                "accepted": null, "resumed_from": "relay-ex-origin",
                "task": "make state.txt say fixed", "chain": ["agy", "cursor-agent"],
                "accept": "grep -q fixed state.txt", "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/origin", "worktree": "/no/such/wt",
                "stages": [],
            }),
        );
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("relay-ex-empty", r.path(), logs.path()),
        );
        let text3 = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text3}");
        assert!(text3.contains("skipping agy"), "{text3}");
    }

    #[test]
    fn resume_keeps_exhausted_agents_across_skipped_runs() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "echo 'Error: usage limit reached, resets in 2h' >&2; exit 1",
        );
        script(bin.path(), "cursor-agent", "exit 1");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let r1 = crate::relay_log::runs(logs.path())[0].clone();
        let r1_id = r1["id"].as_str().unwrap().to_string();
        assert!(r1["exhausted"]["agy"].is_i64(), "{r1}");

        // Resume 1 skips `agy` (leaves no stage for it) and fails on `cursor-agent`.
        let mut out = Vec::new();
        assert_eq!(
            run_resume(
                &mut out,
                bin.path().as_os_str(),
                &resume_req(&r1_id, r.path(), logs.path())
            ),
            1
        );
        let t1 = String::from_utf8(out).unwrap();
        assert!(t1.contains("skipping agy"), "{t1}");
        let r2 = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == r1_id.as_str())
            .unwrap();
        let r2_id = r2["id"].as_str().unwrap().to_string();
        assert!(r2["exhausted"]["agy"].is_i64(), "{r2}");

        // Resume 2 must still skip `agy` using `r2["exhausted"]`.
        let mut out = Vec::new();
        assert_eq!(
            run_resume(
                &mut out,
                bin.path().as_os_str(),
                &resume_req(&r2_id, r.path(), logs.path())
            ),
            1
        );
        let t2 = String::from_utf8(out).unwrap();
        assert!(t2.contains("skipping agy"), "{t2}");
    }

    #[test]
    fn resume_replays_out_of_usage_guard_across_stages() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt; exit 1");
        let r = repo();
        let base = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();
        git(r.path(), &["branch", "relay/guard", &base]);
        let logs = tempfile::tempdir().unwrap();

        // Stage 1 out of usage while check passed, stage 2 unclean -> guard MUST remain set.
        write_run_json(
            logs.path(),
            "relay-guard-on",
            &json!({
                "id": "relay-guard-on", "started": 1_000, "finished": true, "accepted": false,
                "task": "make state.txt say fixed", "chain": ["agy"],
                "accept": "grep -q fixed state.txt", "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/guard", "worktree": "/no/such/wt",
                "stages": [
                    {
                        "n": 1, "agent": "claude", "how": "exit 1", "exit": 1,
                        "out_of_usage": true, "usage_limit": "usage limit reached",
                        "accepted": true, "files": 1,
                    },
                    {
                        "n": 2, "agent": "agy", "how": "exit 1", "exit": 1,
                        "out_of_usage": false, "accepted": true, "files": 0,
                    },
                ],
            }),
        );
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("relay-guard-on", r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("Not finished: claude"), "{text}");

        // Stage 1 out of usage while check passed, stage 2 clean finish -> guard cleared.
        write_run_json(
            logs.path(),
            "relay-guard-off",
            &json!({
                "id": "relay-guard-off", "started": 2_000, "finished": true, "accepted": false,
                "task": "make state.txt say fixed", "chain": ["agy"],
                "accept": "grep -q fixed state.txt", "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/guard", "worktree": "/no/such/wt",
                "stages": [
                    {
                        "n": 1, "agent": "claude", "how": "exit 1", "exit": 1,
                        "out_of_usage": true, "usage_limit": "usage limit reached",
                        "accepted": true, "files": 1,
                    },
                    {
                        "n": 2, "agent": "agy", "how": "finished", "exit": 0,
                        "timed_out": false, "stalled": false, "ended_early": false,
                        "result_error": false, "out_of_usage": false, "usage_limit": null,
                        "accepted": false, "files": 1,
                    },
                ],
            }),
        );
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("relay-guard-off", r.path(), logs.path()),
        );
        let text2 = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text2}");
        assert!(text2.contains("Accepted"), "{text2}");
    }

    /// A run record on `relay/guard` whose only stage ran out of usage with the check passed.
    fn write_out_of_usage_run(logs: &Path, repo: &Path, id: &str) {
        let base = git(repo, &["rev-parse", "HEAD"]).trim().to_string();
        git(repo, &["branch", "relay/guard", &base]);
        write_run_json(
            logs,
            id,
            &json!({
                "id": id, "started": 1_000, "finished": true, "accepted": false,
                "task": "make state.txt say fixed", "chain": ["agy"],
                "accept": "grep -q fixed state.txt", "repo": repo.display().to_string(),
                "base": base, "branch": "relay/guard", "worktree": "/no/such/wt",
                "stages": [{
                    "n": 1, "agent": "claude", "how": "exit 1", "exit": 1,
                    "out_of_usage": true, "usage_limit": "usage limit reached",
                    "accepted": true, "files": 1,
                }],
            }),
        );
    }

    #[test]
    fn resume_of_a_resume_keeps_the_out_of_usage_guard() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "echo fixed > state.txt; echo more >> more.txt; exit 1",
        );
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        write_out_of_usage_run(logs.path(), r.path(), "guard-a");

        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("guard-a", r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        let second = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == "guard-a")
            .unwrap();
        assert_eq!(second["usage_guard"]["agent"], "claude", "{second}");
        assert_eq!(second["usage_guard"]["passed"], true, "{second}");

        let second_id = second["id"].as_str().unwrap();
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req(second_id, r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("Not finished: claude"), "{text}");
    }

    /// A record of a run that was not accepted, on a branch whose state.txt says `state`.
    fn write_unaccepted_run(logs: &Path, repo: &Path, id: &str, accept: &str, state: &str) {
        let base = git(repo, &["rev-parse", "HEAD"]).trim().to_string();
        let branch = format!("relay/{id}");
        git(repo, &["checkout", "-q", "-b", &branch]);
        std::fs::write(repo.join("state.txt"), format!("{state}\n")).unwrap();
        git(repo, &["commit", "-q", "--allow-empty", "-am", "stage"]);
        git(repo, &["checkout", "-q", "-"]);
        write_run_json(
            logs,
            id,
            &json!({
                "id": id, "started": 1_000, "finished": true, "accepted": false,
                "task": "make state.txt say fixed", "chain": ["agy"], "accept": accept,
                "repo": repo.display().to_string(), "base": base, "branch": branch,
                "stages": [],
            }),
        );
    }

    fn resumed_from(logs: &Path, id: &str) -> serde_json::Value {
        crate::relay_log::runs(logs)
            .into_iter()
            .find(|v| v["resumed_from"] == id)
            .unwrap()
    }

    #[test]
    fn a_continued_run_says_so_and_is_not_resumed_over_an_accepted_one() {
        let (logs, r) = (tempfile::tempdir().unwrap(), repo());
        write_unaccepted_run(logs.path(), r.path(), "older", "true", "carried");
        write_unaccepted_run(logs.path(), r.path(), "newer", "true", "carried");
        let mut v = read_run_json(logs.path(), "newer");
        v["resumed_from"] = json!("older");
        v["accepted"] = json!(true);
        v["finished"] = json!(true);
        write_run_json(logs.path(), "newer", &v);

        let mut out = Vec::new();
        crate::relay_log::show(&mut out, logs.path(), r.path(), Some("older"), false, false);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("(continued as newer)"), "{text}");
        let req = resume_req("older", r.path(), logs.path());
        let why = relay_resume::prepare(&req, &fast_clock()).err().unwrap();
        assert!(
            why.starts_with("older was already continued as newer (accepted)"),
            "{why}"
        );
        assert!(
            why.contains(
                "To change it further: pipishrimp relay --resume newer \"<what to change>\""
            ),
            "{why}"
        );

        v["accepted"] = json!(false);
        write_run_json(logs.path(), "newer", &v);
        let (_, plan) = relay_resume::prepare(&req, &fast_clock()).unwrap();
        assert_eq!(plan.continued_as.as_deref(), Some("newer"));
    }

    #[test]
    fn base_passes_is_recorded_by_a_fresh_run_and_kept_by_resumes() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo more >> notes.txt; exit 1");
        for (accept, expected) in [
            ("true", json!(true)),
            ("false", json!(false)),
            ("no-such-command-xyz", json!(null)),
        ] {
            let r = repo();
            let logs = tempfile::tempdir().unwrap();
            let mut o = opts(r.path(), &["agy"], Duration::from_secs(10));
            o.accept = accept.into();
            o.log_root = Some(logs.path().to_path_buf());
            run(&mut Vec::new(), bin.path().as_os_str(), &o);
            let first = crate::relay_log::runs(logs.path())[0].clone();
            assert_eq!(first["base_passes"], expected, "{accept}");
            let id = first["id"].as_str().unwrap();
            let req = resume_req(id, r.path(), logs.path());
            run_resume(&mut Vec::new(), bin.path().as_os_str(), &req);
            let second = resumed_from(logs.path(), id);
            assert_eq!(second["base_passes"], expected, "{accept}");
            let id = second["id"].as_str().unwrap();
            let mut req = resume_req(id, r.path(), logs.path());
            req.accept = Some("test -f no-such-file".to_string());
            run_resume(&mut Vec::new(), bin.path().as_os_str(), &req);
            assert!(resumed_from(logs.path(), id)["base_passes"].is_null());
        }

        // Records without the field: only one that is not a resume knows the answer.
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        for (id, parent, expected) in [
            ("old-fresh", None, json!(true)),
            ("old-resume", Some("gone"), json!(null)),
        ] {
            // Work is carried over, so this run's own check says nothing about the base.
            write_unaccepted_run(logs.path(), r.path(), id, "true", "carried");
            let mut v = read_run_json(logs.path(), id);
            v["preflight"] = json!("passes");
            if let Some(parent) = parent {
                v["resumed_from"] = json!(parent);
            }
            write_run_json(logs.path(), id, &v);
            let req = resume_req(id, r.path(), logs.path());
            run_resume(&mut Vec::new(), bin.path().as_os_str(), &req);
            assert_eq!(resumed_from(logs.path(), id)["base_passes"], expected);
        }
    }

    #[test]
    fn a_resume_judges_an_unfinished_pass_by_the_untouched_checkout() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "echo fixed > state.txt; echo done > done.txt; exit 1",
        );
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        // Passed before any agent, broken by one since: the repair by a killed agent shows nothing.
        // Failed before any agent, passing since: a pass is worth what it was.
        for (id, base_passes, state, code) in [
            ("broken-since", true, "wrong", 1),
            ("repaired-since", false, "fixed", 0),
        ] {
            let accept = "grep -q fixed state.txt";
            write_unaccepted_run(logs.path(), r.path(), id, accept, state);
            let mut v = read_run_json(logs.path(), id);
            v["base_passes"] = json!(base_passes);
            write_run_json(logs.path(), id, &v);
            let req = resume_req(id, r.path(), logs.path());
            let mut out = Vec::new();
            let got = run_resume(&mut out, bin.path().as_os_str(), &req);
            let text = String::from_utf8(out).unwrap();
            assert_eq!(got, code, "{text}");
            assert_eq!(text.contains("before any agent ran"), base_passes, "{text}");
        }
    }

    #[test]
    fn a_run_stopped_before_its_first_check_answered_is_asked_again() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo more >> notes.txt; exit 1");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        // Nothing carried over: the resume's own check is the answer. Carried: a killed agent's
        // pass shows nothing, and no answer is recorded.
        for (id, state, recorded) in [
            ("unanswered-base", "broken", json!(true)),
            ("unanswered-work", "carried", json!(null)),
        ] {
            write_unaccepted_run(logs.path(), r.path(), id, "true", state);
            let req = resume_req(id, r.path(), logs.path());
            let mut out = Vec::new();
            let code = run_resume(&mut out, bin.path().as_os_str(), &req);
            let text = String::from_utf8(out).unwrap();
            assert_eq!(code, 1, "{text}");
            assert!(text.contains("PASSED, but it also passed"), "{text}");
            assert_eq!(resumed_from(logs.path(), id)["base_passes"], recorded);
        }
    }

    #[test]
    fn a_resume_with_another_link_or_host_asks_the_check_again() {
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        write_unaccepted_run(logs.path(), r.path(), "checked", "true", "carried");
        let mut v = read_run_json(logs.path(), "checked");
        v["base_passes"] = json!(false);
        v["link"] = json!(["deps"]);
        v["accept_host"] = json!("h:/srv");
        write_run_json(logs.path(), "checked", &v);
        for (link, host, expected) in [
            (None, None, Some(false)),
            (Some("deps/"), None, Some(false)),
            (Some("other"), None, None),
            (None, Some("h:/elsewhere"), None),
        ] {
            let mut req = resume_req("checked", r.path(), logs.path());
            req.link = link.map(|l| vec![l.to_string()]);
            req.accept_host = host.map(str::to_string);
            let (_, plan) = relay_resume::prepare(&req, &fast_clock()).unwrap();
            assert_eq!(plan.base_passes, expected, "{link:?} {host:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_hooks_file_is_restored_when_the_first_remote_check_cannot_run() {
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
        script(bin.path(), "agy", "true");
        let r = repo();
        // The hook runs after the host was probed and before the first check.
        script(
            &r.path().join(".git/hooks"),
            "post-checkout",
            &format!("echo secret > .envrc; touch {}", fail_flag.display()),
        );
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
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
        assert_eq!(code, 1, "{text}");
        let run = &crate::relay_log::runs(logs.path())[0];
        let wt = Path::new(run["worktree"].as_str().unwrap());
        assert!(wt.is_dir() && !wt.join(".envrc").exists(), "{text}");
    }

    #[test]
    fn a_resume_says_the_check_passes_on_the_carried_work() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "true");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let accept = "grep -q fixed state.txt";
        write_unaccepted_run(logs.path(), r.path(), "carried", accept, "fixed");
        let req = resume_req("carried", r.path(), logs.path());
        let mut out = Vec::new();
        run_resume(&mut out, bin.path().as_os_str(), &req);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("note: the acceptance command already passes on the carried-over work\n"),
            "{text}"
        );
        assert!(!text.contains("before any agent ran"), "{text}");
    }

    #[test]
    fn resume_with_another_accept_drops_the_recorded_out_of_usage_pass() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo done > done.txt; exit 1");
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        write_out_of_usage_run(logs.path(), r.path(), "guard-other");

        let mut req = resume_req("guard-other", r.path(), logs.path());
        req.accept = Some("test -f done.txt".to_string());
        let mut out = Vec::new();
        let code = run_resume(&mut out, bin.path().as_os_str(), &req);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("Accepted"), "{text}");
    }

    #[test]
    fn stage_check_early_returns_record_out_of_usage_and_resets_at() {
        let bin = tempfile::tempdir().unwrap();
        let rem_root = tempfile::tempdir().unwrap();
        let remote = rem_root.path().join("repo");
        init_remote_repo(&remote);
        let fail_flag = rem_root.path().join("fail_ssh");
        script(
            bin.path(),
            "ssh",
            &format!(
                "if [ -f '{}' ]; then exit 255; fi\n\
while [ $# -gt 0 ]; do\n  case \"$1\" in\n    -o) shift 2 ;;\n    --) shift; break ;;\n    *) break ;;\n  esac\ndone\nhost=\"$1\"\nshift\nexec sh -c \"$*\"",
                fail_flag.display()
            ),
        );
        script(
            bin.path(),
            "agy",
            &format!(
                "touch '{}'; echo 'Error: usage limit reached, resets in 2h' >&2; exit 1",
                fail_flag.display()
            ),
        );
        let r = repo();
        let logs = tempfile::tempdir().unwrap();

        // (a) accept_unavailable early return.
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept_host = Some(format!("fakehost:{}", remote.display()));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(
            run_inner(
                &mut out,
                bin.path().as_os_str(),
                &o,
                &StopFlag::new(),
                &fast_clock()
            ),
            1
        );
        let r_unavail = crate::relay_log::runs(logs.path())[0].clone();
        let s1 = &r_unavail["stages"][0];
        assert_eq!(s1["out_of_usage"], true, "{s1}");
        assert!(s1["resets_at"].is_i64(), "{s1}");
        assert_eq!(r_unavail["exhausted"]["agy"], s1["resets_at"]);

        // (b) accept_interrupted early return.
        let started = rem_root.path().join("int_accept_started");
        let agent_ran = rem_root.path().join("agent_ran");
        script(
            bin.path(),
            "agy",
            &format!(
                "touch '{}'; echo 'Error: usage limit reached, resets in 2h' >&2; exit 1",
                agent_ran.display()
            ),
        );
        let logs2 = tempfile::tempdir().unwrap();
        let mut o2 = opts(r.path(), &["agy"], Duration::from_secs(20));
        o2.accept = format!(
            "if [ -f '{}' ]; then touch '{}'; sleep 30; fi; exit 1",
            agent_ran.display(),
            started.display()
        );
        o2.log_root = Some(logs2.path().to_path_buf());
        let stop = StopFlag::new();
        let mut out = Vec::new();
        let code = std::thread::scope(|s| {
            s.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !started.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if started.exists() {
                    stop.request(130);
                }
            });
            run_with_stop(&mut out, bin.path().as_os_str(), &o2, &stop)
        });
        assert_eq!(code, 130);
        let r_int = crate::relay_log::runs(logs2.path())[0].clone();
        let s_int = &r_int["stages"][0];
        assert_eq!(s_int["out_of_usage"], true, "{s_int}");
        assert!(s_int["resets_at"].is_i64(), "{s_int}");
        assert_eq!(r_int["exhausted"]["agy"], s_int["resets_at"]);
    }

    #[test]
    fn resume_keeps_agent_adopted_branches_that_are_ancestors() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "git checkout -q -b feat && echo p1 > p1.txt && git add p1.txt && git commit -q -m p1",
        );
        script(
            bin.path(),
            "cursor-agent",
            "git checkout -q feat && echo fixed > state.txt && git add state.txt && git commit -q -m fix",
        );
        script(bin.path(), "claude", "echo nope > nope.txt");
        let r = repo();
        let base = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();
        let logs = tempfile::tempdir().unwrap();

        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let r1 = crate::relay_log::runs(logs.path())[0].clone();
        let r1_id = r1["id"].as_str().unwrap().to_string();
        assert_eq!(r1["adopted"], json!(["feat"]));

        // Resume of resume passes `adopted` along when no new branch is made.
        let mut req2 = resume_req(&r1_id, r.path(), logs.path());
        req2.chain = Some(vec!["claude".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req2), 1);
        let r2 = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == r1_id.as_str() && v["accepted"] == false)
            .unwrap();
        assert_eq!(r2["adopted"], json!(["feat"]));

        // Diverged and deleted branches are dropped when resuming.
        git(r.path(), &["branch", "diverged", &base]);
        let div_wt = tempfile::tempdir().unwrap();
        git(
            r.path(),
            &[
                "worktree",
                "add",
                "-q",
                &div_wt.path().join("dw").to_string_lossy(),
                "diverged",
            ],
        );
        std::fs::write(div_wt.path().join("dw/div.txt"), "d\n").unwrap();
        git(&div_wt.path().join("dw"), &["add", "div.txt"]);
        git(&div_wt.path().join("dw"), &["commit", "-q", "-m", "div"]);
        let mut modified = r1.clone();
        modified["id"] = json!("relay-adopted-filter");
        modified["adopted"] = json!(["feat", "diverged", "gone"]);
        write_run_json(logs.path(), "relay-adopted-filter", &modified);
        let mut req3 = resume_req("relay-adopted-filter", r.path(), logs.path());
        req3.chain = Some(vec!["claude".to_string()]);
        let mut out = Vec::new();
        assert_eq!(run_resume(&mut out, bin.path().as_os_str(), &req3), 1);
        let r3 = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == "relay-adopted-filter")
            .unwrap();
        assert_eq!(r3["adopted"], json!(["feat"]));

        // Resume of the resume, with the agent returning to `feat`: it is still the agent's
        // branch, not the user's.
        let r2_id = r2["id"].as_str().unwrap().to_string();
        let mut req4 = resume_req(&r2_id, r.path(), logs.path());
        req4.chain = Some(vec!["cursor-agent".to_string()]);
        let mut out = Vec::new();
        let code = run_resume(&mut out, bin.path().as_os_str(), &req4);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(!text.contains("your branch feat"), "{text}");
    }

    #[test]
    fn resume_with_different_accept_runs_agent() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let base = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();
        git(r.path(), &["branch", "relay/diffacc", &base]);
        let wt_tmp = tempfile::tempdir().unwrap();
        let wt_dir = wt_tmp.path().join("old");
        git(
            r.path(),
            &[
                "worktree",
                "add",
                "-q",
                &wt_dir.to_string_lossy(),
                "relay/diffacc",
            ],
        );
        std::fs::write(wt_dir.join("state.txt"), "fixed\n").unwrap();
        git(&wt_dir, &["add", "state.txt"]);
        git(&wt_dir, &["commit", "-q", "-m", "fix"]);
        let logs = tempfile::tempdir().unwrap();
        write_run_json(
            logs.path(),
            "relay-diffacc",
            &json!({
                "id": "relay-diffacc", "started": 1_000, "finished": true, "accepted": false,
                "task": "make state.txt say fixed", "chain": ["agy"],
                "accept": "grep -q fixed state.txt", "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/diffacc", "worktree": wt_dir.display().to_string(),
                "stages": [{
                    "n": 1, "agent": "agy", "how": "finished", "exit": 0,
                    "timed_out": false, "stalled": false, "ended_early": false,
                    "result_error": false, "out_of_usage": false, "usage_limit": null,
                    "accepted": false, "accept_timed_out": false,
                    "accept_unavailable": "ssh exited 255", "settled": "Ours",
                    "check_secs": 1, "files": 1,
                }],
            }),
        );
        let mut req = resume_req("relay-diffacc", r.path(), logs.path());
        req.accept = Some("true".to_string());
        let mut out = Vec::new();
        let code = run_resume(&mut out, bin.path().as_os_str(), &req);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("stage 1"), "{text}");
        assert!(!text.contains("without another agent"), "{text}");
    }

    #[test]
    fn resume_checks_how_when_result_error_is_absent() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let base = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();
        git(r.path(), &["branch", "relay/legacy-re", &base]);
        let wt_tmp = tempfile::tempdir().unwrap();
        let wt_dir = wt_tmp.path().join("old");
        git(
            r.path(),
            &[
                "worktree",
                "add",
                "-q",
                &wt_dir.to_string_lossy(),
                "relay/legacy-re",
            ],
        );
        std::fs::write(wt_dir.join("state.txt"), "fixed\n").unwrap();
        git(&wt_dir, &["add", "state.txt"]);
        git(&wt_dir, &["commit", "-q", "-m", "fix"]);
        let logs = tempfile::tempdir().unwrap();

        // Absent result_error + how == "finished" -> clean, accepts without agent.
        write_run_json(
            logs.path(),
            "relay-no-re-ok",
            &json!({
                "id": "relay-no-re-ok", "started": 1_000, "finished": true, "accepted": false,
                "task": "make state.txt say fixed", "chain": ["agy"],
                "accept": "grep -q fixed state.txt", "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/legacy-re", "worktree": wt_dir.display().to_string(),
                "stages": [{
                    "n": 1, "agent": "agy", "how": "finished", "exit": 0,
                    "timed_out": false, "stalled": false, "ended_early": false,
                    "out_of_usage": false, "usage_limit": null,
                    "accepted": false, "accept_timed_out": false,
                    "accept_unavailable": "ssh exited 255", "settled": "Ours",
                    "check_secs": 1, "files": 1,
                }],
            }),
        );
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("relay-no-re-ok", r.path(), logs.path()),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("without another agent"), "{text}");

        // Absent result_error + how != "finished" -> NOT clean, runs an agent.
        write_run_json(
            logs.path(),
            "relay-no-re-unk",
            &json!({
                "id": "relay-no-re-unk", "started": 2_000, "finished": true, "accepted": false,
                "task": "make state.txt say fixed", "chain": ["agy"],
                "accept": "grep -q fixed state.txt", "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/legacy-re", "worktree": wt_dir.display().to_string(),
                "stages": [{
                    "n": 1, "agent": "agy", "how": "interrupted (SIGINT) (acceptance interrupted)",
                    "exit": 0, "timed_out": false, "stalled": false, "ended_early": false,
                    "interrupted": true, "out_of_usage": false, "usage_limit": null,
                    "accepted": false, "accept_timed_out": false, "settled": "Ours",
                    "check_secs": 1, "files": 1,
                }],
            }),
        );
        let mut out = Vec::new();
        let code = run_resume(
            &mut out,
            bin.path().as_os_str(),
            &resume_req("relay-no-re-unk", r.path(), logs.path()),
        );
        let text2 = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text2}");
        assert!(text2.contains("stage 1"), "{text2}");
        assert!(!text2.contains("without another agent"), "{text2}");
    }

    #[test]
    fn finish_remote_unavailable_points_to_continue_when_logged() {
        let r = repo();
        let wt = Worktree::create(r.path()).unwrap();
        let host = AcceptHost::parse("fakehost:/tmp/repo").unwrap();
        let logs = tempfile::tempdir().unwrap();
        let mut log = RunLog::create(logs.path(), &wt.branch, json!({ "task": "t" }));
        let mut out = Vec::new();
        let reason = "\u{1b}[31mssh down\u{1b}[0m";
        assert_eq!(
            finish_remote_unavailable(&mut out, &wt, &host, reason, &mut log),
            1
        );
        let with_log = String::from_utf8(out).unwrap();
        assert!(with_log.contains(": ssh down\n"), "{with_log}");
        assert!(!with_log.contains('\u{1b}'), "{with_log}");
        assert!(with_log.contains("Continue:"), "{with_log}");
        assert!(
            !with_log.contains("re-run `pipishrimp relay`"),
            "{with_log}"
        );

        let mut no_log = None;
        let mut out2 = Vec::new();
        assert_eq!(
            finish_remote_unavailable(&mut out2, &wt, &host, "ssh down", &mut no_log),
            1
        );
        let without_log = String::from_utf8(out2).unwrap();
        assert!(
            without_log.contains("re-run `pipishrimp relay`"),
            "{without_log}"
        );
        assert!(!without_log.contains("Continue:"), "{without_log}");
    }

    #[test]
    fn missing_stash_entries_are_restored_in_order_and_noted() {
        let bin = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            "git stash pop -q; echo fixed > state.txt",
        );
        let r = repo();
        std::fs::write(r.path().join("other.txt"), "base\n").unwrap();
        git(r.path(), &["add", "other.txt"]);
        git(r.path(), &["commit", "-q", "-m", "other"]);
        std::fs::write(r.path().join("other.txt"), "first\n").unwrap();
        git(
            r.path(),
            &[
                "-c",
                "user.name=a",
                "-c",
                "user.email=a@b",
                "stash",
                "push",
                "-q",
                "-m",
                "user one",
            ],
        );
        std::fs::write(r.path().join("other.txt"), "second\n").unwrap();
        git(
            r.path(),
            &[
                "-c",
                "user.name=a",
                "-c",
                "user.email=a@b",
                "stash",
                "push",
                "-q",
                "-m",
                "user two",
            ],
        );
        let expected = stash_entries(r.path());
        assert_eq!(expected.len(), 2);

        // Preflight check, agent, and stage check each pop the top stash entry; relay puts it back.
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.accept = "git stash pop -q; grep -q fixed state.txt".into();
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert_eq!(
            text.matches(
                "note: an entry of your git stash disappeared while the acceptance command ran; it was put back: "
            )
            .count(),
            2,
            "{text}"
        );
        assert!(
            text.contains("your git stash disappeared while agy ran; it was put back: ")
                && text.contains("(what it held may be in the work; "),
            "{text}"
        );
        assert_eq!(stash_entries(r.path()), expected);

        // What an agent stashed in a relay's worktree is its own (or for the next agent).
        for own in [
            "WIP on relay/1798162646-2-0: ab x",
            "On relay/1798162646-2-0: y",
            "WIP on 1798162646-2-0: ab x",
        ] {
            assert!(stashed_in_a_relay(own), "{own}");
        }
        for users in [
            "WIP on main: ab x",
            "On feature/relay/1: y",
            "On 1-2: y",
            "WIP on 2026-12-24: ab x",
            "On relay/my-idea: y",
            "relay/x",
        ] {
            assert!(!stashed_in_a_relay(users), "{users}");
        }

        // Helper restores two missing entries oldest first, preserving order.
        git(r.path(), &["stash", "clear"]);
        let mut note_out = Vec::new();
        note_restored_stash(
            &mut note_out,
            r.path(),
            &expected,
            "the acceptance command",
            false,
        );
        assert_eq!(stash_entries(r.path()), expected);
    }

    #[test]
    fn check_that_leaves_another_commit_returns_to_relay_branch() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.accept = "git checkout -q $RELAY_BASE && exit 1".into();
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        let note = "note: the acceptance command left the worktree on another commit; relay went back to its branch";
        assert!(text.matches(note).count() >= 2, "{text}");
    }

    #[test]
    fn relay_base_is_passed_to_agent_and_noted_in_packet() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            &format!("echo \"$RELAY_BASE\" > {}/base.txt", rec.path().display()),
        );
        let r = repo();
        let base = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.accept = "test -n \"$RELAY_BASE\" && grep -q fixed state.txt".into();
        let mut out = Vec::new();
        run(&mut out, bin.path().as_os_str(), &o);
        let seen = std::fs::read_to_string(rec.path().join("base.txt")).unwrap();
        assert_eq!(seen.trim(), base);

        let facts = PacketFacts {
            base: Some(&base),
            accept: Some("git diff --name-only $RELAY_BASE"),
            ..PacketFacts::default()
        };
        let p = packet("fail", None, &facts);
        let want = format!(
            "Acceptance command: git diff --name-only $RELAY_BASE\n\
             In it, RELAY_BASE is {base}; set it when you run the command yourself.\n"
        );
        assert!(p.contains(&want), "{p}");

        let plain = PacketFacts {
            base: Some(&base),
            accept: Some("cargo test"),
            ..PacketFacts::default()
        };
        assert!(!packet("fail", None, &plain).contains("In it, RELAY_BASE is"));
    }

    #[test]
    fn work_dir_choice_falls_back_to_root_once_per_change() {
        let d = tempfile::tempdir().unwrap();
        let sub = d.path().join("pkg");
        std::fs::create_dir_all(&sub).unwrap();
        let mut choice = WorkDirChoice::new(d.path(), "pkg/", false);
        let mut out = Vec::new();

        assert_eq!(choice.choose(&mut out), sub);
        assert!(out.is_empty());

        std::fs::remove_dir(&sub).unwrap();
        assert_eq!(choice.choose(&mut out), d.path());
        assert_eq!(choice.choose(&mut out), d.path());
        let text = String::from_utf8(out).unwrap();
        let note =
            "note: pkg/ does not exist in the worktree; running at the top of the worktree instead";
        assert_eq!(text.matches(note).count(), 1, "{text}");

        // Restoring the directory switches back; removing it again prints the note once more.
        std::fs::create_dir_all(&sub).unwrap();
        let mut out2 = Vec::new();
        assert_eq!(choice.choose(&mut out2), sub);
        std::fs::remove_dir(&sub).unwrap();
        assert_eq!(choice.choose(&mut out2), d.path());
        assert_eq!(choice.choose(&mut out2), d.path());
        let text2 = String::from_utf8(out2).unwrap();
        assert_eq!(text2.matches(note).count(), 1, "{text2}");
    }

    #[test]
    fn check_that_cannot_be_started_reports_could_not_run() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        // Agent deletes its own worktree so the stage check fails to spawn in a missing cwd.
        script(bin.path(), "agy", "rm -rf \"$PWD\"");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("acceptance: could not run ("), "{text}");

        let runs = crate::relay_log::runs(logs.path());
        let run_dir = logs.path().join(runs[0]["id"].as_str().unwrap());
        let accept_log = std::fs::read_to_string(run_dir.join("stage1.accept.log")).unwrap();
        assert!(accept_log.contains("could not run ("), "{accept_log}");
    }

    #[cfg(unix)]
    #[test]
    fn link_exclude_written_in_one_call_and_never_blamed_or_removed_by_check() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        std::fs::create_dir_all(r.path().join("deps")).unwrap();
        std::fs::write(r.path().join("deps/x"), "ok").unwrap();
        // Acceptance command wipes .git/info/exclude so deps is no longer ignored.
        let exclude = r.path().join(".git/info/exclude");
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.link = vec!["deps".into()];
        o.accept = format!(
            "grep -q fixed state.txt && : > '{}' && touch extra.tmp",
            exclude.display()
        );
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains(
                "changed files that are not on the relay branch: extra.tmp; they were restored"
            ),
            "{text}"
        );
        assert!(
            !text.contains("changed files on the untouched checkout"),
            "{text}"
        );
        // The symlink survived restore_after_check even with .git/info/exclude emptied.
        let wt_line = text
            .lines()
            .find(|l| l.starts_with("relay on branch "))
            .unwrap();
        let wt_path = wt_line.split(" in ").nth(1).unwrap();
        assert!(Path::new(wt_path).join("deps").symlink_metadata().is_ok());
        assert!(!Path::new(wt_path).join("extra.tmp").exists());

        // Single-call append preserves lines with or without trailing newline.
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("exclude");
        std::fs::write(&f, "/a").unwrap();
        append_exclude_line(&f, "/b").unwrap();
        append_exclude_line(&f, "/c").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "/a\n/b\n/c\n");
    }

    #[test]
    fn unchecked_handoff_packet_omits_acceptance_section() {
        let packet = handoff_packet_with_facts(
            "fix calc",
            "agy",
            2,
            "calc.py | 1 +",
            "should not appear",
            Some("partial"),
            false,
            false,
            None,
            &PacketFacts {
                base: Some("deadbeef"),
                previous_changed: Some("calc.py"),
                accept: None,
                unchecked: true,
                ..PacketFacts::default()
            },
        );
        assert!(!packet.contains("Acceptance command"), "{packet}");
        assert!(!packet.contains("should not appear"), "{packet}");
        assert!(
            !packet.contains("Result of running the acceptance command"),
            "{packet}"
        );
        assert!(
            packet.ends_with(
                "Continue from the current state of the files. Do not redo work that is already right. Finish without changes if nothing is missing."
            ),
            "{packet}"
        );
    }

    #[test]
    fn unchecked_run_settles_with_exit_3_and_records_not_checked() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "agy",
            &format!(
                "echo fixed > state.txt; printf '%s' \"$PIPISHRIMP_IN_RELAY\" > {}/in_relay; printf '%s' \"$2\" > {}/prompt; echo 'finished change'",
                rec.path().display(),
                rec.path().display()
            ),
        );
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.unchecked = true;
        o.accept.clear();
        o.chain_from = Some("picked".into());
        o.picked_note = Some("agents: agy (installed)   change: --chain a,b".into());
        o.codex_note = Some(crate::relay_defaults::CODEX_NOT_SIGNED_IN_NOTE.into());
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 3, "{text}");
        assert!(text.contains("run:    relay-"), "{text}");
        assert!(
            text.contains(&format!(
                "agents: agy (installed)   change: --chain a,b\nwhere:  a separate copy of your last commit; your own files stay as they are until you merge\n{}\n",
                crate::relay_defaults::CODEX_NOT_SIGNED_IN_NOTE
            )),
            "{text}"
        );
        assert!(
            text.contains("check:  none given; you review the diff and run the tests at the end"),
            "{text}"
        );
        assert!(
            text.contains("limits: 60s per agent, no silence limit"),
            "{text}"
        );
        assert!(text.contains("agy started (stage 1)"), "{text}");
        assert!(text.contains("acceptance: not checked"), "{text}");
        assert!(
            text.contains("Finished, NOT CHECKED: agy ended normally; 1 file(s) differ. Nothing has shown yet that the work is right."),
            "{text}"
        );
        assert!(
            text.contains("agy said (its own claim):\n  | finished change"),
            "{text}"
        );
        assert!(
            text.contains("If a test fails:  pipishrimp relay --resume ")
                && text.contains(" --detach --accept '<that test command>'"),
            "{text}"
        );
        assert!(
            text.contains("When it is right: git merge --no-edit "),
            "{text}"
        );
        assert!(!text.contains("Accepted"), "{text}");
        assert_eq!(
            std::fs::read_to_string(rec.path().join("in_relay")).unwrap(),
            "1"
        );
        let prompt = std::fs::read_to_string(rec.path().join("prompt")).unwrap();
        assert!(prompt.contains(STASH_NOTE), "{prompt}");
        assert!(prompt.contains(ALONE_NOTE), "{prompt}");
        assert!(prompt.contains(UNCHECKED_NOTE), "{prompt}");

        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert!(run_rec["accept"].is_null(), "{run_rec}");
        assert_eq!(run_rec["unchecked"], true);
        assert_eq!(run_rec["not_checked"], true);
        assert_eq!(run_rec["accepted"], false);
        assert_eq!(run_rec["chain_from"], "picked");
        assert_eq!(run_rec["stages"][0]["accepted"], false);
        assert_eq!(run_rec["stages"][0]["not_checked"], true);
        assert!(run_rec.get("base_passes").is_none(), "{run_rec}");
    }

    #[test]
    fn unchecked_run_handles_no_change_cut_off_and_second_agent_keeping_work() {
        // No change -> exit 1
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo 'nothing to do'");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.unchecked = true;
        o.accept.clear();
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(
            text.contains("No agent changed a file, so there is nothing to review."),
            "{text}"
        );
        assert!(text.contains("  | nothing to do"), "{text}");

        // Cut off after editing -> exit 1
        let bin2 = tempfile::tempdir().unwrap();
        script(bin2.path(), "agy", "echo wip > state.txt; exit 1");
        let mut out = Vec::new();
        let code = run(&mut out, bin2.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(
            text.contains("Not finished: agy exit 1. Its work is on relay/"),
            "{text}"
        );
        assert!(text.contains(", not checked."), "{text}");

        // Stage 1 edits and exits 1; stage 2 makes no change and finishes cleanly -> exit 3
        let bin3 = tempfile::tempdir().unwrap();
        script(bin3.path(), "agy", "echo wip > state.txt; exit 1");
        script(bin3.path(), "cursor-agent", "echo 'looks complete'");
        let mut o3 = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(60));
        o3.unchecked = true;
        o3.accept.clear();
        let mut out = Vec::new();
        let code = run(&mut out, bin3.path().as_os_str(), &o3);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 3, "{text}");
        assert!(
            text.contains("Finished, NOT CHECKED: cursor-agent ended normally; 1 file(s) differ."),
            "{text}"
        );
    }

    #[test]
    fn unchecked_run_refuses_review_and_accept_host_and_warns_unlinked_deps() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.unchecked = true;
        o.accept.clear();
        o.review = Some("agy".into());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 2);
        assert!(String::from_utf8(out).unwrap().contains(
            "relay: --review needs --accept '<command>' (a review follows a passed check)"
        ));

        o.review = None;
        o.accept_host = Some("host:/repo".into());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 2);
        assert!(String::from_utf8(out).unwrap().contains(
            "relay: --accept-host needs --accept '<command>' (the command to run on that host)"
        ));

        // Ignored node_modules triggers warning before stage 1 on unchecked runs.
        std::fs::write(r.path().join(".gitignore"), "node_modules/\n").unwrap();
        git(r.path(), &["add", ".gitignore"]);
        git(r.path(), &["commit", "-q", "-m", "ignore"]);
        std::fs::create_dir(r.path().join("node_modules")).unwrap();
        o.accept_host = None;
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 3);
        let text = String::from_utf8(out).unwrap();
        let note_pos = text
            .find("note: node_modules is not in the relay worktree; --link node_modules links yours in")
            .expect(&text);
        let start_pos = text.find("agy started (stage 1)").expect(&text);
        assert!(note_pos < start_pos, "{text}");
    }

    #[test]
    fn uncommitted_note_lists_up_to_five_paths_and_default_stage_timeout_is_2400() {
        assert_eq!(DEFAULT_STAGE_TIMEOUT_SECS, 2400);
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        for name in ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs", "f.rs", "g.rs"] {
            std::fs::write(r.path().join(name), "x").unwrap();
        }
        let o = opts(r.path(), &["agy"], Duration::from_secs(60));
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(
                "note: uncommitted changes in your checkout are not part of the relay (it starts from the last commit): a.rs, b.rs, c.rs, d.rs, e.rs and 2 more. If the task needs them, stop this run, commit, and start again"
            ),
            "{text}"
        );
    }

    #[test]
    fn last_check_line_names_npms_reason_not_its_log_file() {
        let log =
            "npm error A complete log of this run can be found in: /h/.npm/_logs/x-debug-0.log";
        let missing = format!(
            "npm error code E404\nnpm error 404 Not Found - GET https://r.example/jset - Not found\n\
             npm error 404\nnpm error 404 tarball, folder, http url, or git url.\nnpm notice\n\
             npm notice New major version of npm available!\nnpm notice\n{log}\n"
        );
        assert_eq!(
            last_check_line(&missing).as_deref(),
            Some("npm error 404 Not Found - GET https://r.example/jset - Not found")
        );
        assert_eq!(
            last_check_line(&format!(
                "npm ERR! Missing script: \"test\"\nnpm ERR! \nnpm ERR! To see a list of scripts, run:\n{}",
                log.replace("npm error", "npm ERR!")
            ))
            .as_deref(),
            Some("npm ERR! Missing script: \"test\"")
        );
        // Output without npm's closing block keeps its last line; a lone log line is still shown.
        assert_eq!(
            last_check_line("npm error early\n1 failing\n\n").as_deref(),
            Some("1 failing")
        );
        assert_eq!(last_check_line(log).as_deref(), Some(log));
        assert_eq!(last_check_line(" \n"), None);
        // The update notice comes and goes; it does not make two outputs different.
        assert_eq!(
            same_check_key(&missing),
            same_check_key(
                &missing.replace("npm notice New major version of npm available!\n", "")
            )
        );
        assert_ne!(
            same_check_key(&missing),
            same_check_key("npm error code E404")
        );
    }

    #[test]
    fn same_check_key_drops_volatile_tokens_only() {
        // Durations in all supported forms normalize equally.
        assert_eq!(
            same_check_key("failed in 0.03s   \nboom\n\n"),
            same_check_key("failed in 12.4 s\nboom")
        );
        assert_eq!(
            same_check_key("done (12 ms) in 2 sec, 5 secs, 3 seconds, 1m, 4 min"),
            same_check_key("done (999 ms) in 8 sec, 1 secs, 10 seconds, 9m, 20 min")
        );
        // Clock times (with and without fractional seconds), ISO dates, and hex addresses.
        assert_eq!(
            same_check_key("2026-12-28T12:34:56.789Z panic at 0x7fff5fbff8c0"),
            same_check_key("2026-01-02T03:04:05Z panic at 0xdeadbeef")
        );
        // ISO dates with filename-safe times and temp directory names normalize equally.
        assert_eq!(
            same_check_key("run-2026-12-29T01_53_29_655Z.log"),
            same_check_key("run-2026-01-02_03-04-05Z.log")
        );
        assert_eq!(
            same_check_key("2026-12-29-01-53-29-655Z_out"),
            same_check_key("2026-01-02T09:08:07.123Z_out")
        );
        assert_ne!(
            same_check_key("2026-12-29-1234-foo"),
            same_check_key("2026-12-29-5678-foo")
        );
        assert_eq!(
            same_check_key("/tmp/tmp.AbC123xyz/2026-12-29T01_53_29_655Z.log"),
            same_check_key("/tmp/tmp.Zz999qqq/2026-01-02_03-04-05Z.log")
        );
        assert_eq!(
            same_check_key("/tmp/.tmpAbC123/out"),
            same_check_key("/tmp/.tmpXyZ789/out")
        );
        assert_ne!(
            same_check_key("foo.tmpAbC123"),
            same_check_key("foo.tmpXyZ789")
        );
        // Changed counts, line numbers, and words starting with unit letters stay distinct.
        assert_ne!(
            same_check_key("3 tests failed in 0.03s"),
            same_check_key("1 tests failed in 0.03s")
        );
        assert_ne!(
            same_check_key("traceback at line 1"),
            same_check_key("traceback at line 2")
        );
        assert_ne!(
            same_check_key("3 src/lib.rs errors"),
            same_check_key("1 src/lib.rs errors")
        );
        assert_ne!(same_check_key("12 meters"), same_check_key("5 meters"));
        assert_ne!(same_check_key("foo12s"), same_check_key("foo99s"));
    }

    #[test]
    fn open_followup_blocks_accept_without_agent_across_stageless_runs() {
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let base = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();
        git(r.path(), &["branch", "relay/review", &base]);
        git(r.path(), &["branch", "relay/fu-empty", &base]);
        git(r.path(), &["branch", "relay/fu-empty-2", &base]);

        // Run A: accepted under --review (interrupted during review so plain resume could accept).
        write_run_json(
            logs.path(),
            "relay-review",
            &json!({
                "id": "relay-review", "started": 1_000, "finished": false, "interrupted": true,
                "accepted": null, "accepted_commit": base, "review": "cursor-agent",
                "task": "fix state.txt", "chain": ["agy"],
                "accept": "grep -q fixed state.txt", "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/review", "worktree": "",
                "stages": [{
                    "n": 1, "agent": "agy", "how": "finished", "exit": 0,
                    "timed_out": false, "stalled": false, "ended_early": false,
                    "result_error": false, "out_of_usage": false, "usage_limit": null,
                    "accepted": true, "accept_timed_out": false, "settled": "Ours", "files": 1,
                }],
            }),
        );
        // Run B: stage-less follow-up with followup_from recorded.
        write_run_json(
            logs.path(),
            "relay-fu-empty",
            &json!({
                "id": "relay-fu-empty", "started": 1_001, "finished": false, "interrupted": true,
                "resumed_from": "relay-review", "followup_from": base,
                "task": "fix state.txt\n\n## Asked for after looking at the work so far\nalso X",
                "chain": ["agy"], "accept": "grep -q fixed state.txt",
                "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/fu-empty", "worktree": "",
                "stages": [],
            }),
        );
        // Plain resume of B blocks accept without an agent and inherits followup_from.
        let req_b = resume_req("relay-fu-empty", r.path(), logs.path());
        let (_, plan_b) = relay_resume::prepare(&req_b, &fast_clock()).unwrap();
        assert!(plan_b.is_followup);
        assert_eq!(plan_b.followup_from.as_deref(), Some(base.as_str()));
        assert!(!plan_b.can_accept_without_agent_base);

        // Run C: another stage-less run without followup_from sitting in front of B.
        write_run_json(
            logs.path(),
            "relay-fu-empty-2",
            &json!({
                "id": "relay-fu-empty-2", "started": 1_002, "finished": false, "interrupted": true,
                "resumed_from": "relay-fu-empty",
                "task": "fix state.txt\n\n## Asked for after looking at the work so far\nalso X",
                "chain": ["agy"], "accept": "grep -q fixed state.txt",
                "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/fu-empty-2", "worktree": "",
                "stages": [],
            }),
        );
        let req_c = resume_req("relay-fu-empty-2", r.path(), logs.path());
        let (_, plan_c) = relay_resume::prepare(&req_c, &fast_clock()).unwrap();
        assert!(plan_c.is_followup);
        assert_eq!(plan_c.followup_from.as_deref(), Some(base.as_str()));
        assert!(!plan_c.can_accept_without_agent_base);
    }

    #[test]
    fn inherited_followup_counts_earlier_stage_work_and_clears_after_not_checked() {
        let bin = tempfile::tempdir().unwrap();
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        let base = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();

        // Run A: accepted run with state.txt=fixed.
        script(bin.path(), "agy", "echo fixed > state.txt");
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let a = crate::relay_log::runs(logs.path())
            .into_iter()
            .next()
            .unwrap();
        let a_id = a["id"].as_str().unwrap().to_string();

        // Run B: follow-up where agy edits extra.txt then exits 1 (not accepted).
        script(bin.path(), "agy", "echo x > extra.txt; exit 1");
        let mut req_b = resume_req(&a_id, r.path(), logs.path());
        req_b.followup = Some("add extra.txt".to_string());
        let mut out = Vec::new();
        assert_eq!(
            run_resume_inner(
                &mut out,
                bin.path().as_os_str(),
                &req_b,
                &StopFlag::new(),
                &fast_clock(),
            ),
            1
        );
        let b = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == a_id.as_str())
            .unwrap();
        let b_id = b["id"].as_str().unwrap().to_string();
        let followup_from = b["followup_from"].as_str().unwrap().to_string();

        // Run C: plain resume of B where agy makes no further edits and exits 0.
        // Because extra.txt changed since followup_from (B's work), C is accepted (with caution).
        script(bin.path(), "agy", "echo 'already edited'");
        let req_c = resume_req(&b_id, r.path(), logs.path());
        let mut out = Vec::new();
        let code_c = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req_c,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text_c = String::from_utf8(out).unwrap();
        assert_eq!(code_c, 0, "{text_c}");
        assert!(
            text_c.contains(
                "the acceptance command already passed on the carried-over work, so a pass does not show that the follow-up was done"
            ),
            "{text_c}"
        );
        let c = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == b_id.as_str())
            .unwrap();
        assert_eq!(c["followup_from"].as_str(), Some(followup_from.as_str()));

        // A settled NOT CHECKED run with followup_from does not pass it to a later plain resume.
        write_run_json(
            logs.path(),
            "relay-nc-done",
            &json!({
                "id": "relay-nc-done", "started": 2_000, "finished": true,
                "not_checked": true, "unchecked": true, "followup_from": base,
                "task": "task", "chain": ["agy"], "accept": null,
                "repo": r.path().display().to_string(),
                "base": base, "branch": b["branch"].as_str().unwrap(), "worktree": "",
                "stages": [],
            }),
        );
        let req_nc = resume_req("relay-nc-done", r.path(), logs.path());
        let (_, plan_nc) = relay_resume::prepare(&req_nc, &fast_clock()).unwrap();
        assert!(!plan_nc.is_followup);
        assert!(plan_nc.followup_from.is_none());
    }

    #[test]
    fn followup_left_conflict_markers_fail_stage_without_accept_and_unchecked_warns() {
        // Checked follow-up: leaving conflict markers fails the stage without running --accept,
        // triggers repair with the marker message, and ends as a failed check if left again.
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        std::fs::write(r.path().join("a.txt"), "base\n").unwrap();
        git(r.path(), &["add", "a.txt"]);
        git(r.path(), &["commit", "-q", "-m", "add a"]);

        script(
            bin.path(),
            "agy",
            "echo fixed > state.txt; echo relay > a.txt",
        );
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let a_id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();

        std::fs::write(r.path().join("a.txt"), "main\n").unwrap();
        git(r.path(), &["add", "a.txt"]);
        git(r.path(), &["commit", "-q", "-m", "conflict"]);

        let seen = rec.path().join("seen");
        let prompt2 = rec.path().join("prompt2");
        let accept_ran = rec.path().join("accept_ran");
        script(
            bin.path(),
            "agy",
            &format!(
                "if [ -f '{seen}' ]; then printf '%s' \"$2\" > '{prompt2}'; echo two > note.txt; else touch '{seen}'; echo one > note.txt; fi",
                seen = seen.display(),
                prompt2 = prompt2.display(),
            ),
        );
        let mut req = resume_req(&a_id, r.path(), logs.path());
        req.followup = Some("keep both changes".into());
        req.repair = Some(1);
        req.accept = Some(format!(
            "grep -q fixed state.txt && if [ -f note.txt ]; then touch '{}'; fi",
            accept_ran.display()
        ));
        let mut out = Vec::new();
        let code = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(!accept_ran.exists(), "accept must not run: {text}");
        assert!(text.contains("acceptance: FAILED"), "{text}");
        assert!(
            text.contains(
                "conflict markers are still in a.txt; resolve every block between <<<<<<< and >>>>>>>"
            ),
            "{text}"
        );
        assert!(text.contains("stage 2"), "{text}");
        let p2 = std::fs::read_to_string(&prompt2).unwrap();
        assert!(
            p2.contains(
                "conflict markers are still in a.txt; resolve every block between <<<<<<< and >>>>>>>"
            ),
            "{p2}"
        );

        // Unchecked follow-up: keeps the caution with the --resume command.
        let r2 = repo();
        let logs2 = tempfile::tempdir().unwrap();
        std::fs::write(r2.path().join("a.txt"), "base\n").unwrap();
        git(r2.path(), &["add", "a.txt"]);
        git(r2.path(), &["commit", "-q", "-m", "add a"]);
        script(bin.path(), "agy", "echo relay > a.txt");
        let mut o2 = opts(r2.path(), &["agy"], Duration::from_secs(60));
        o2.unchecked = true;
        o2.accept.clear();
        o2.log_root = Some(logs2.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o2), 3);
        let c_id = crate::relay_log::runs(logs2.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();

        std::fs::write(r2.path().join("a.txt"), "main\n").unwrap();
        git(r2.path(), &["add", "a.txt"]);
        git(r2.path(), &["commit", "-q", "-m", "conflict"]);
        script(bin.path(), "agy", "echo note > note.txt");
        let mut req2 = resume_req(&c_id, r2.path(), logs2.path());
        req2.followup = Some("keep both changes".into());
        let mut out = Vec::new();
        let code2 = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req2,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text2 = String::from_utf8(out).unwrap();
        assert_eq!(code2, 3, "{text2}");
        let d_id = crate::relay_log::runs(logs2.path())
            .into_iter()
            .find(|v| v["resumed_from"] == c_id.as_str())
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            text2.contains(&format!(
                "conflict markers are still in a.txt: pipishrimp relay --resume {d_id} \"resolve the conflict markers that are left\""
            )),
            "{text2}"
        );
    }

    #[test]
    fn unplaced_new_file_on_one_side_is_not_called_deleted_and_warns_if_dropped() {
        let setup = |bin: &Path, rec: &Path| {
            let logs = tempfile::tempdir().unwrap();
            let r = repo();
            std::fs::create_dir_all(r.path().join("e")).unwrap();
            std::fs::write(r.path().join("e/keep.txt"), "keep\n").unwrap();
            git(r.path(), &["add", "e/keep.txt"]);
            git(r.path(), &["commit", "-q", "-m", "add e/keep"]);

            script(
                bin,
                "agy",
                "mkdir -p f && git mv e/keep.txt f/keep.txt && echo fixed > state.txt",
            );
            let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
            o.log_root = Some(logs.path().to_path_buf());
            let mut out = Vec::new();
            assert_eq!(run(&mut out, bin.as_os_str(), &o), 0);
            let a_id = crate::relay_log::runs(logs.path())[0]["id"]
                .as_str()
                .unwrap()
                .to_string();

            std::fs::write(r.path().join("e/new.txt"), "from-main\n").unwrap();
            git(r.path(), &["add", "e/new.txt"]);
            git(r.path(), &["commit", "-q", "-m", "main adds e/new"]);

            let prompt_path = rec.join("prompt.txt");
            script(
                bin,
                "agy",
                &format!(
                    "printf '%s' \"$2\" > '{}' && echo note > note.txt",
                    prompt_path.display()
                ),
            );
            let mut req = resume_req(&a_id, r.path(), logs.path());
            req.followup = Some("keep main's new file".into());
            let mut out = Vec::new();
            let code = run_resume_inner(
                &mut out,
                bin.as_os_str(),
                &req,
                &StopFlag::new(),
                &fast_clock(),
            );
            let text = String::from_utf8(out).unwrap();
            assert_eq!(code, 0, "{text}");
            let b = crate::relay_log::runs(logs.path())
                .into_iter()
                .find(|v| v["resumed_from"] == a_id.as_str())
                .unwrap();
            let b_id = b["id"].as_str().unwrap().to_string();
            (r, logs, b_id, b, text, prompt_path)
        };

        // git moves the file along with the renamed folder. Leaving it unchanged warns to check the place (never "relay had deleted it").
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let (r, logs, b_id, b, text, prompt_path) = setup(bin.path(), rec.path());
        let prompt = std::fs::read_to_string(&prompt_path).unwrap();
        assert!(
            prompt.contains(
                "f/new.txt (new on one side; git could not decide where it belongs, keep it and check the place)"
            ),
            "{prompt}"
        );
        assert!(!prompt.contains("relay had deleted it"), "{prompt}");
        assert!(
            text.contains("git could not decide where f/new.txt belongs: check the place"),
            "{text}"
        );
        assert_eq!(b["open_conflicts"][0]["path"], "f/new.txt");
        assert_eq!(b["open_conflicts"][0]["kind"], "unplaced");
        assert_eq!(b["open_conflicts"][0]["from_theirs"], true);

        // Removing f/new.txt without placing its blob elsewhere warns it is missing.
        script(bin.path(), "agy", "rm f/new.txt");
        let mut req_rm = resume_req(&b_id, r.path(), logs.path());
        req_rm.followup = Some("remove the new file".into());
        let mut out = Vec::new();
        let code_rm = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req_rm,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text_rm = String::from_utf8(out).unwrap();
        assert_eq!(code_rm, 0, "{text_rm}");
        assert!(
            text_rm.contains("the new file f/new.txt of master is not on the relay branch"),
            "{text_rm}"
        );

        // Moving it keeps the blob and clears the caution.
        let bin2 = tempfile::tempdir().unwrap();
        let rec2 = tempfile::tempdir().unwrap();
        let (r2, logs2, b_id2, _, _, _) = setup(bin2.path(), rec2.path());
        script(bin2.path(), "agy", "mv f/new.txt other.txt");
        let mut req_mv = resume_req(&b_id2, r2.path(), logs2.path());
        req_mv.followup = Some("move the new file".into());
        let mut out = Vec::new();
        let code_mv = run_resume_inner(
            &mut out,
            bin2.path().as_os_str(),
            &req_mv,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text_mv = String::from_utf8(out).unwrap();
        assert_eq!(code_mv, 0, "{text_mv}");
        assert!(!text_mv.contains("f/new.txt"), "{text_mv}");
        let moved = crate::relay_log::runs(logs2.path())
            .into_iter()
            .find(|v| v["resumed_from"] == b_id2.as_str())
            .unwrap();
        assert_eq!(moved["open_conflicts"], json!([]));
    }

    #[test]
    fn edited_or_moved_and_edited_unplaced_file_is_not_missing() {
        let initial = (1..=10)
            .map(|n| format!("line-{n}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let edited_copy = (1..=10)
            .map(|n| {
                if n == 1 {
                    "changed-1".to_string()
                } else {
                    format!("line-{n}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let setup = |bin: &Path| {
            let logs = tempfile::tempdir().unwrap();
            let r = repo();
            std::fs::create_dir_all(r.path().join("e")).unwrap();
            std::fs::write(r.path().join("e/keep.txt"), "keep\n").unwrap();
            git(r.path(), &["add", "e/keep.txt"]);
            git(r.path(), &["commit", "-q", "-m", "add e/keep"]);
            script(
                bin,
                "agy",
                "mkdir -p f && git mv e/keep.txt f/keep.txt && echo fixed > state.txt",
            );
            let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
            o.log_root = Some(logs.path().to_path_buf());
            let mut out = Vec::new();
            assert_eq!(run(&mut out, bin.as_os_str(), &o), 0);
            let a_id = crate::relay_log::runs(logs.path())[0]["id"]
                .as_str()
                .unwrap()
                .to_string();

            std::fs::write(r.path().join("e/new.txt"), &initial).unwrap();
            git(r.path(), &["add", "e/new.txt"]);
            git(r.path(), &["commit", "-q", "-m", "main adds e/new"]);

            script(bin, "agy", "echo note > note.txt");
            let mut req = resume_req(&a_id, r.path(), logs.path());
            req.followup = Some("keep main's new file".into());
            let mut out = Vec::new();
            assert_eq!(
                run_resume_inner(
                    &mut out,
                    bin.as_os_str(),
                    &req,
                    &StopFlag::new(),
                    &fast_clock(),
                ),
                0
            );
            let b = crate::relay_log::runs(logs.path())
                .into_iter()
                .find(|v| v["resumed_from"] == a_id.as_str())
                .unwrap();
            assert!(
                b["open_conflicts"][0]["merge"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty()),
                "{b}"
            );
            let b_id = b["id"].as_str().unwrap().to_string();
            (r, logs, b_id)
        };

        // Editing f/new.txt in place is not missing.
        let bin = tempfile::tempdir().unwrap();
        let (r, logs, b_id) = setup(bin.path());
        script(bin.path(), "agy", "echo completely-new > f/new.txt");
        let mut req = resume_req(&b_id, r.path(), logs.path());
        req.followup = Some("edit f/new.txt".into());
        let mut out = Vec::new();
        assert_eq!(
            run_resume_inner(
                &mut out,
                bin.path().as_os_str(),
                &req,
                &StopFlag::new(),
                &fast_clock(),
            ),
            0
        );
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("is not on the relay branch"), "{text}");
        let c = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == b_id.as_str())
            .unwrap();
        assert_eq!(c["open_conflicts"], json!([]));

        // Moving f/new.txt and editing one line is not missing.
        let bin2 = tempfile::tempdir().unwrap();
        let (r2, logs2, b_id2) = setup(bin2.path());
        script(
            bin2.path(),
            "agy",
            &format!("mkdir -p g && rm f/new.txt && printf '%s' '{edited_copy}' > g/new.txt"),
        );
        let mut req2 = resume_req(&b_id2, r2.path(), logs2.path());
        req2.followup = Some("move and edit f/new.txt".into());
        let mut out = Vec::new();
        assert_eq!(
            run_resume_inner(
                &mut out,
                bin2.path().as_os_str(),
                &req2,
                &StopFlag::new(),
                &fast_clock(),
            ),
            0
        );
        let text2 = String::from_utf8(out).unwrap();
        assert!(!text2.contains("is not on the relay branch"), "{text2}");
        let c2 = crate::relay_log::runs(logs2.path())
            .into_iter()
            .find(|v| v["resumed_from"] == b_id2.as_str())
            .unwrap();
        assert_eq!(c2["open_conflicts"], json!([]));
    }

    #[test]
    fn missing_unplaced_file_warning_persists_across_resumes_until_settled() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        std::fs::create_dir_all(r.path().join("e")).unwrap();
        std::fs::write(r.path().join("e/keep.txt"), "keep\n").unwrap();
        git(r.path(), &["add", "e/keep.txt"]);
        git(r.path(), &["commit", "-q", "-m", "add e/keep"]);

        script(
            bin.path(),
            "agy",
            "mkdir -p f && git mv e/keep.txt f/keep.txt && echo fixed > state.txt",
        );
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let a_id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();

        std::fs::write(r.path().join("e/new.txt"), "from-main\n").unwrap();
        git(r.path(), &["add", "e/new.txt"]);
        git(r.path(), &["commit", "-q", "-m", "main adds e/new"]);

        script(bin.path(), "agy", "echo note > note.txt");
        let mut req_b = resume_req(&a_id, r.path(), logs.path());
        req_b.followup = Some("keep main's new file".into());
        let mut out = Vec::new();
        assert_eq!(
            run_resume_inner(
                &mut out,
                bin.path().as_os_str(),
                &req_b,
                &StopFlag::new(),
                &fast_clock(),
            ),
            0
        );
        let b_id = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == a_id.as_str())
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // Run C deletes f/new.txt and fails accept so later runs are plain resumes.
        script(bin.path(), "agy", "rm f/new.txt");
        let mut req_c = resume_req(&b_id, r.path(), logs.path());
        req_c.followup = Some("remove f/new.txt".into());
        req_c.accept = Some("false".into());
        let mut out = Vec::new();
        assert_eq!(
            run_resume_inner(
                &mut out,
                bin.path().as_os_str(),
                &req_c,
                &StopFlag::new(),
                &fast_clock(),
            ),
            1
        );
        let text_c = String::from_utf8(out).unwrap();
        assert!(
            text_c.contains("the new file f/new.txt of master is not on the relay branch"),
            "{text_c}"
        );
        let c = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == b_id.as_str())
            .unwrap();
        let c_id = c["id"].as_str().unwrap().to_string();
        assert_eq!(c["open_conflicts"][0]["path"], "f/new.txt");
        assert_eq!(c["open_conflicts"][0]["kind"], "unplaced");

        // Run D resumes C without touching f/new.txt: warning and record persist.
        script(bin.path(), "agy", "echo more > more.txt");
        let req_d = resume_req(&c_id, r.path(), logs.path());
        let mut out = Vec::new();
        assert_eq!(
            run_resume_inner(
                &mut out,
                bin.path().as_os_str(),
                &req_d,
                &StopFlag::new(),
                &fast_clock(),
            ),
            1
        );
        let text_d = String::from_utf8(out).unwrap();
        assert!(
            text_d.contains("the new file f/new.txt of master is not on the relay branch"),
            "{text_d}"
        );
        let d = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == c_id.as_str())
            .unwrap();
        let d_id = d["id"].as_str().unwrap().to_string();
        assert_eq!(d["open_conflicts"][0]["path"], "f/new.txt");

        // Main moves e/new.txt to another path (same blob): still missing and kept.
        git(r.path(), &["mv", "e/new.txt", "moved.txt"]);
        git(r.path(), &["commit", "-q", "-m", "main moves new"]);
        let req_e = resume_req(&d_id, r.path(), logs.path());
        let mut out = Vec::new();
        assert_eq!(
            run_resume_inner(
                &mut out,
                bin.path().as_os_str(),
                &req_e,
                &StopFlag::new(),
                &fast_clock(),
            ),
            1
        );
        let text_e = String::from_utf8(out).unwrap();
        assert!(
            text_e.contains("the new file f/new.txt of master is not on the relay branch"),
            "{text_e}"
        );
        let e = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == d_id.as_str())
            .unwrap();
        let e_id = e["id"].as_str().unwrap().to_string();
        assert_eq!(e["open_conflicts"][0]["path"], "f/new.txt");

        // Main removes the blob: settled and cleared.
        git(r.path(), &["rm", "-q", "moved.txt"]);
        git(r.path(), &["commit", "-q", "-m", "main drops new"]);
        let req_f = resume_req(&e_id, r.path(), logs.path());
        let mut out = Vec::new();
        assert_eq!(
            run_resume_inner(
                &mut out,
                bin.path().as_os_str(),
                &req_f,
                &StopFlag::new(),
                &fast_clock(),
            ),
            1
        );
        let text_f = String::from_utf8(out).unwrap();
        assert!(!text_f.contains("is not on the relay branch"), "{text_f}");
        let f = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == e_id.as_str())
            .unwrap();
        assert_eq!(f["open_conflicts"], json!([]));
    }

    #[test]
    fn followup_rename_on_both_sides_prompts_and_cautions_until_one_is_removed() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        std::fs::write(r.path().join("orig.txt"), "same content\n").unwrap();
        git(r.path(), &["add", "orig.txt"]);
        git(r.path(), &["commit", "-q", "-m", "add orig"]);

        script(
            bin.path(),
            "agy",
            "git mv orig.txt A.txt && echo fixed > state.txt",
        );
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let a_id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();

        git(r.path(), &["mv", "orig.txt", "B.txt"]);
        git(r.path(), &["commit", "-q", "-m", "main renames orig"]);

        let prompt_path = rec.path().join("prompt.txt");
        script(
            bin.path(),
            "agy",
            &format!(
                "printf '%s' \"$2\" > '{}' && echo note > note.txt",
                prompt_path.display()
            ),
        );
        let mut req = resume_req(&a_id, r.path(), logs.path());
        req.followup = Some("finish rename".into());
        let mut out = Vec::new();
        let code = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        let prompt = std::fs::read_to_string(&prompt_path).unwrap();
        assert!(
            prompt.contains(
                "orig.txt (renamed on both sides: A.txt here, B.txt on master; keep one of the two and remove the other)"
            ),
            "{prompt}"
        );
        assert!(!prompt.contains("new on one side"), "{prompt}");
        assert!(
            text.contains("orig.txt has two names now, A.txt and B.txt: keep one"),
            "{text}"
        );
        let b = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == a_id.as_str())
            .unwrap();
        let b_id = b["id"].as_str().unwrap().to_string();
        assert_eq!(b["open_conflicts"].as_array().unwrap().len(), 1, "{b}");
        assert_eq!(b["open_conflicts"][0]["kind"], "both_renamed");
        assert_eq!(b["open_conflicts"][0]["path"], "orig.txt");
        assert_eq!(b["open_conflicts"][0]["names"], json!(["A.txt", "B.txt"]));

        script(bin.path(), "agy", "git rm B.txt");
        let mut req_c = resume_req(&b_id, r.path(), logs.path());
        req_c.followup = Some("keep A.txt".into());
        let mut out = Vec::new();
        let code_c = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req_c,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text_c = String::from_utf8(out).unwrap();
        assert_eq!(code_c, 0, "{text_c}");
        assert!(!text_c.contains("has two names now"), "{text_c}");
        let c = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == b_id.as_str())
            .unwrap();
        assert_eq!(c["open_conflicts"], json!([]));
    }

    #[test]
    fn marker_caution_command_omits_filename_with_dollar_sign() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        std::fs::create_dir_all(r.path().join("app")).unwrap();
        std::fs::write(r.path().join("app/$id.tsx"), "base\n").unwrap();
        git(r.path(), &["add", "app/$id.tsx"]);
        git(r.path(), &["commit", "-q", "-m", "add route"]);

        script(bin.path(), "agy", "echo relay > 'app/$id.tsx'");
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.unchecked = true;
        o.accept.clear();
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 3);
        let a_id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();

        std::fs::write(r.path().join("app/$id.tsx"), "main\n").unwrap();
        git(r.path(), &["add", "app/$id.tsx"]);
        git(r.path(), &["commit", "-q", "-m", "conflict route"]);

        script(bin.path(), "agy", "echo note > note.txt");
        let mut req = resume_req(&a_id, r.path(), logs.path());
        req.followup = Some("keep both changes".into());
        let mut out = Vec::new();
        assert_eq!(
            run_resume_inner(
                &mut out,
                bin.path().as_os_str(),
                &req,
                &StopFlag::new(),
                &fast_clock(),
            ),
            3
        );
        let text = String::from_utf8(out).unwrap();
        let b_id = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == a_id.as_str())
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            text.contains(&format!(
                "conflict markers are still in app/$id.tsx: pipishrimp relay --resume {b_id} \"resolve the conflict markers that are left\""
            )),
            "{text}"
        );
        assert!(
            !text.contains("resolve the conflict markers in app/$id.tsx"),
            "{text}"
        );
    }

    #[test]
    fn remembered_conflict_settled_on_both_branches_is_dropped_at_start() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        std::fs::write(r.path().join("a.txt"), "base\n").unwrap();
        git(r.path(), &["add", "a.txt"]);
        git(r.path(), &["commit", "-q", "-m", "add a"]);

        script(
            bin.path(),
            "agy",
            "echo relay > a.txt && echo fixed > state.txt",
        );
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let a_id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();

        // Main deletes a.txt -> follow-up records a `deleted_there` open conflict (exits 1 so
        // the next run is a plain resume without bringing in new commits).
        git(r.path(), &["rm", "-q", "a.txt"]);
        git(r.path(), &["commit", "-q", "-m", "delete a"]);
        script(bin.path(), "agy", "echo note > note.txt && exit 1");
        let mut req = resume_req(&a_id, r.path(), logs.path());
        req.followup = Some("keep going".into());
        let mut out = Vec::new();
        assert_eq!(
            run_resume_inner(
                &mut out,
                bin.path().as_os_str(),
                &req,
                &StopFlag::new(),
                &fast_clock(),
            ),
            1
        );
        let b = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == a_id.as_str())
            .unwrap();
        let b_id = b["id"].as_str().unwrap().to_string();
        let b_branch = b["branch"].as_str().unwrap().to_string();
        assert_eq!(b["open_conflicts"][0]["kind"], "deleted_there");

        // User restores the exact relay blob on main: now both branches agree.
        git(r.path(), &["checkout", &b_branch, "--", "a.txt"]);
        git(r.path(), &["commit", "-q", "-m", "keep relay a.txt"]);

        script(bin.path(), "agy", "echo 'done'");
        let req_c = resume_req(&b_id, r.path(), logs.path());
        let mut out = Vec::new();
        let code_c = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req_c,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text_c = String::from_utf8(out).unwrap();
        assert_eq!(code_c, 0, "{text_c}");
        assert!(!text_c.contains("main deleted a.txt"), "{text_c}");
        let c = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == b_id.as_str())
            .unwrap();
        assert_eq!(c["open_conflicts"], json!([]));
    }

    #[test]
    fn followup_file_with_own_marker_lines_resolves_cleanly_and_fails_if_left() {
        let own = "intro\n<<<<<<< ours\nmid\n>>>>>>> theirs\n";
        let setup = |bin: &Path| {
            let r = repo();
            let logs = tempfile::tempdir().unwrap();
            std::fs::write(r.path().join("doc.md"), format!("{own}base\n")).unwrap();
            git(r.path(), &["add", "doc.md"]);
            git(r.path(), &["commit", "-q", "-m", "add doc"]);
            script(
                bin,
                "agy",
                &format!("echo fixed > state.txt; printf '%s' '{own}relay\n' > doc.md"),
            );
            let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
            o.log_root = Some(logs.path().to_path_buf());
            let mut out = Vec::new();
            assert_eq!(run(&mut out, bin.as_os_str(), &o), 0);
            let a_id = crate::relay_log::runs(logs.path())[0]["id"]
                .as_str()
                .unwrap()
                .to_string();
            std::fs::write(r.path().join("doc.md"), format!("{own}main\n")).unwrap();
            git(r.path(), &["add", "doc.md"]);
            git(r.path(), &["commit", "-q", "-m", "conflict in doc"]);
            (r, logs, a_id)
        };

        // Resolving the conflict while keeping the file's own two marker lines is accepted with no
        // caution.
        let bin = tempfile::tempdir().unwrap();
        let (r, logs, a_id) = setup(bin.path());
        script(
            bin.path(),
            "agy",
            &format!("printf '%s' '{own}relay+main\n' > doc.md"),
        );
        let mut req = resume_req(&a_id, r.path(), logs.path());
        req.followup = Some("keep both changes".into());
        req.accept = Some("grep -q relay+main doc.md".into());
        let mut out = Vec::new();
        let code = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("conflicts in doc.md are left for the agent to resolve"),
            "{text}"
        );
        assert!(text.contains("\nAccepted."), "{text}");
        assert!(!text.contains("Accepted, but check these first:"), "{text}");
        assert!(
            !text.contains("conflict markers are still in doc.md"),
            "{text}"
        );
        let run_ok = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == a_id.as_str())
            .unwrap();
        assert_eq!(run_ok["open_conflicts"], json!([]));

        // Leaving the conflict fails the stage without running --accept.
        let bin2 = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let (r2, logs2, a_id2) = setup(bin2.path());
        let accept_ran = rec.path().join("accept_ran");
        script(bin2.path(), "agy", "echo note > note.txt");
        let mut req2 = resume_req(&a_id2, r2.path(), logs2.path());
        req2.followup = Some("keep both changes".into());
        req2.accept = Some(format!(
            "grep -q fixed state.txt && if [ -f note.txt ]; then touch '{}'; fi",
            accept_ran.display()
        ));
        let mut out = Vec::new();
        let code2 = run_resume_inner(
            &mut out,
            bin2.path().as_os_str(),
            &req2,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text2 = String::from_utf8(out).unwrap();
        assert_eq!(code2, 1, "{text2}");
        assert!(!accept_ran.exists(), "accept must not run: {text2}");
        assert!(text2.contains("acceptance: FAILED"), "{text2}");
        assert!(
            text2.contains(
                "conflict markers are still in doc.md; resolve every block between <<<<<<< and >>>>>>>"
            ),
            "{text2}"
        );
        let run_fail = crate::relay_log::runs(logs2.path())
            .into_iter()
            .find(|v| v["resumed_from"] == a_id2.as_str())
            .unwrap();
        assert_eq!(run_fail["open_conflicts"][0]["path"], "doc.md");
        assert_eq!(run_fail["open_conflicts"][0]["kind"], "markers");
        assert_eq!(run_fail["open_conflicts"][0]["own_markers"], 2);
    }

    #[test]
    fn same_check_note_only_in_ending_with_review_line() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo attempt > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.accept = "echo 'still broken'; exit 1".into();
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let text = String::from_utf8(out).unwrap();
        let ending = text.find("\nNo stage passed ").expect(&text);
        assert!(
            !text[..ending].contains("the check says the same"),
            "{text}"
        );
        assert!(!text.contains("the command itself is wrong"), "{text}");
        let review_pos = text[ending..].find("Review:  git diff ").expect(&text);
        let out_pos = text[ending..]
            .find("The acceptance command's last output:")
            .expect(&text);
        assert!(review_pos < out_pos, "{text}");
        assert!(
            text[ending..].contains(
                "note: the check says the same as before any agent worked. Read the change to see which it is: the work misses something, or the check is wrong: still broken"
            ),
            "{text}"
        );
    }

    #[test]
    fn preflight_fail_line_omits_empty_output_and_says_what_it_said() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let r = repo();
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.accept = "test -f done.txt".into();
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let silent = String::from_utf8(out).unwrap();
        assert!(
            silent.contains("check:  fails now, as expected before the work\n"),
            "{silent}"
        );
        assert!(!silent.contains("it says:"), "{silent}");
        assert!(!silent.contains("as it should"), "{silent}");

        o.accept = "echo boom; exit 1".into();
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let loud = String::from_utf8(out).unwrap();
        assert!(
            loud.contains("check:  fails now, as expected before the work; it says: boom\n"),
            "{loud}"
        );
    }

    #[test]
    fn followup_with_no_file_change_uses_exact_ending_and_ask_again() {
        let bin = tempfile::tempdir().unwrap();
        let r = repo();
        let logs = tempfile::tempdir().unwrap();
        script(bin.path(), "agy", "echo fixed > state.txt");
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let a_id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();

        script(bin.path(), "agy", "echo 'nothing changed'");
        let mut req = resume_req(&a_id, r.path(), logs.path());
        req.followup = Some("also add foo".into());
        let mut out = Vec::new();
        let code = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        let b_id = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == a_id.as_str())
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            text.contains(
                "Not finished: agy changed no file, so what you asked for was not done (the check passes, but it passed before that too)."
            ),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "Ask again, more exactly:  pipishrimp relay --resume {b_id} \"<what to change, and in which file>\""
            )),
            "{text}"
        );
        assert!(!text.contains("Continue:"), "{text}");
    }

    #[test]
    fn no_agent_could_work_usage_limit_suggests_wait_and_unchecked_lists_agents() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        let reset_at = default_now_secs() + 1800;
        let rl = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{reset_at},"rateLimitType":"five_hour"}}}}"#
        );
        script(bin.path(), "claude", &format!("{}\nexit 1", echo_json(&rl)));
        let mut o = opts(r.path(), &["claude"], Duration::from_secs(60));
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
        assert_eq!(code, 1, "{text}");
        let id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!text.contains("The work so far is on"), "{text}");
        assert!(!text.contains("Change it:"), "{text}");
        assert!(
            text.contains(&format!(
                "Continue:  pipishrimp relay --resume {id} --detach --wait-for-limit 2h   (waits until "
            )) && text.contains(", then goes on by itself)"),
            "{text}"
        );

        // When --wait-for-limit is already given, keep the plain Continue line.
        let logs_wait = tempfile::tempdir().unwrap();
        o.log_root = Some(logs_wait.path().to_path_buf());
        o.wait_for_limit = Some(Duration::from_secs(60));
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
        assert!(!text.contains("--wait-for-limit 2h"), "{text}");
        assert!(
            text.contains("Continue:  pipishrimp relay --resume "),
            "{text}"
        );

        // Without --accept: signed-out and out-of-usage agents are listed under
        // No agent could work.
        script(bin.path(), "grok", &fails_with(NOT_SIGNED_IN));
        let logs_u = tempfile::tempdir().unwrap();
        let mut ou = opts(r.path(), &["grok", "claude"], Duration::from_secs(60));
        ou.unchecked = true;
        ou.accept.clear();
        ou.log_root = Some(logs_u.path().to_path_buf());
        let mut out = Vec::new();
        let code = run_inner(
            &mut out,
            bin.path().as_os_str(),
            &ou,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        let u_id = crate::relay_log::runs(logs_u.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            text.contains("No agent could work:\n  grok: Error: Not signed in.")
                && text.contains("\n  claude: out of usage:"),
            "{text}"
        );
        assert!(
            !text.contains("No agent changed a file, so there is nothing to review."),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "Continue:  pipishrimp relay --resume {u_id} --detach --wait-for-limit 2h   (waits until "
            )),
            "{text}"
        );
    }

    #[test]
    fn check_exit_127_same_output_keeps_running_and_uses_cannot_run_ending() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let ran_second = rec.path().join("ran_second");
        script(bin.path(), "agy", "echo fixed > state.txt");
        script(
            bin.path(),
            "cursor-agent",
            &format!("touch '{}'", ran_second.display()),
        );
        let r = repo();
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(60));
        o.accept = "definitely-missing-cmd-xyz-127".into();
        o.repair = 2;
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        let id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(ran_second.exists(), "next agent must run: {text}");
        assert!(text.contains("stage 2"), "repair must run: {text}");
        assert!(
            text.contains("The check cannot run here (exit 127): ")
                && text.contains(". The work has not been checked."),
            "{text}"
        );
        assert!(text.contains("Review:  git diff "), "{text}");
        assert!(
            text.contains(&format!(
                "Continue:  pipishrimp relay --resume {id} --detach --accept '<a command that works>'"
            )),
            "{text}"
        );

        // When exit 127 output changes after a stage, the next agent still runs and the ending is
        // the normal failure ending.
        let rec2 = tempfile::tempdir().unwrap();
        let ran_second2 = rec2.path().join("ran_second2");
        script(
            bin.path(),
            "cursor-agent",
            &format!("touch '{}'", ran_second2.display()),
        );
        let mut o2 = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(60));
        o2.accept = "if [ -f state.txt ] && grep -q fixed state.txt; then echo 'second-missing' >&2; else echo 'first-missing' >&2; fi; exit 127".into();
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o2), 1);
        let text2 = String::from_utf8(out).unwrap();
        assert!(ran_second2.exists(), "{text2}");
        assert!(
            !text2.contains("The check cannot run here (exit 127):"),
            "{text2}"
        );
    }

    #[test]
    fn no_agent_could_work_beats_check_exit_127_ending() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        let reset_at = default_now_secs() + 1800;
        let rl = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{reset_at},"rateLimitType":"five_hour"}}}}"#
        );
        script(bin.path(), "claude", &format!("{}\nexit 1", echo_json(&rl)));
        let mut o = opts(r.path(), &["claude"], Duration::from_secs(60));
        o.accept = "definitely-missing-cmd-xyz-127".into();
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
        assert_eq!(code, 1, "{text}");
        let id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            text.contains("No agent could work:\n  claude: out of usage:"),
            "{text}"
        );
        assert!(
            text.contains("The check cannot run here either (exit 127): "),
            "{text}"
        );
        assert!(
            !text.contains("The acceptance command still fails."),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "Continue:  pipishrimp relay --resume {id} --accept '<a command that works>' --detach --wait-for-limit 2h"
            )),
            "{text}"
        );

        // Resuming while claude is still exhausted skips all stages and still reports exit 127.
        let req_skip = resume_req(&id, r.path(), logs.path());
        let mut out = Vec::new();
        let code_skip = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req_skip,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text_skip = String::from_utf8(out).unwrap();
        assert_eq!(code_skip, 1, "{text_skip}");
        let id_skip = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["resumed_from"] == id.as_str())
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            text_skip.contains("The check cannot run here either (exit 127): "),
            "{text_skip}"
        );
        assert!(
            text_skip.contains(&format!(
                "Continue:  pipishrimp relay --resume {id_skip} --accept '<a command that works>' --detach --wait-for-limit 2h"
            )),
            "{text_skip}"
        );

        // Without --wait-for-limit (signed out): Continue also gets --accept right after the id.
        let logs2 = tempfile::tempdir().unwrap();
        script(bin.path(), "grok", &fails_with(NOT_SIGNED_IN));
        let mut o2 = opts(r.path(), &["grok"], Duration::from_secs(60));
        o2.accept = "definitely-missing-cmd-xyz-127".into();
        o2.log_root = Some(logs2.path().to_path_buf());
        let mut out = Vec::new();
        let code2 = run_inner(
            &mut out,
            bin.path().as_os_str(),
            &o2,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text2 = String::from_utf8(out).unwrap();
        assert_eq!(code2, 1, "{text2}");
        let id2 = crate::relay_log::runs(logs2.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            text2.contains("No agent could work:\n  grok: Error: Not signed in.")
                && text2.contains("The check cannot run here either (exit 127): ")
                && !text2.contains("--wait-for-limit")
                && text2.contains(&format!(
                    "Continue:  pipishrimp relay --resume {id2} --accept '<a command that works>'"
                )),
            "{text2}"
        );
    }

    #[test]
    fn missing_relative_accept_script_is_not_treated_as_cannot_run() {
        let checkout = tempfile::tempdir().unwrap();
        let missing = |text: &str| missing_relative_program(text, checkout.path(), "", "", "");
        assert!(missing("/bin/sh: 1: ./check.sh: not found"));
        assert!(missing("/bin/sh: ./check.sh: No such file or directory"));
        assert!(missing(
            "zsh:1: no such file or directory: scripts/check.sh"
        ));
        assert!(missing("sh: 0: cannot open ./check.sh: No such file"));
        assert!(!missing("/bin/sh: 1: definitely-missing-cmd: not found"));
        assert!(!missing(
            "/bin/sh: /abs/path/check.sh: No such file or directory"
        ));

        std::fs::create_dir(checkout.path().join("tools")).unwrap();
        std::fs::write(checkout.path().join("tools/run"), "").unwrap();
        assert!(!missing("/bin/sh: 1: ./tools/run: not found"));

        assert_eq!(
            leading_cd("cd web && node_modules/.bin/jest").as_deref(),
            Some("web/")
        );
        assert_eq!(leading_cd("cd a/b; ./x").as_deref(), Some("a/b/"));
        assert_eq!(leading_cd("cd \"a b\" && ./x").as_deref(), Some("a b/"));
        assert_eq!(leading_cd("cd 'a b' ; ./x").as_deref(), Some("a b/"));
        assert_eq!(leading_cd("cd ./web/ && ./x").as_deref(), Some("web/"));
        assert_eq!(leading_cd("cd /abs && ./x"), None);
        assert_eq!(leading_cd("cd $DIR && ./x"), None);
        assert_eq!(leading_cd("cd \"$DIR\" && ./x"), None);
        assert_eq!(leading_cd("cd '$DIR' && ./x"), None);
        assert_eq!(leading_cd("cd ../other && ./x"), None);
        assert_eq!(leading_cd("cd - && ./x"), None);
        assert_eq!(leading_cd("cd . && ./x"), None);
        assert_eq!(leading_cd("cdrom && ./x"), None);

        // Under a leading `cd`, an ignored file only in checkout is not the task's to create,
        // while a script absent from both checkout and base still is.
        std::fs::create_dir_all(checkout.path().join("web/node_modules/.bin")).unwrap();
        std::fs::write(checkout.path().join("web/node_modules/.bin/jest"), "").unwrap();
        assert!(!missing_relative_program(
            "/bin/sh: 1: node_modules/.bin/jest: not found",
            checkout.path(),
            "",
            "",
            "cd web && node_modules/.bin/jest",
        ));
        assert!(missing_relative_program(
            "/bin/sh: 1: ./check.sh: not found",
            checkout.path(),
            "",
            "",
            "cd web && ./check.sh",
        ));

        // When the base commit tracks the path, relay's own work removed it -> returns true.
        let tracked = repo();
        std::fs::create_dir_all(tracked.path().join("sub/tools")).unwrap();
        std::fs::write(tracked.path().join("sub/tools/run"), "#!/bin/sh\nexit 0\n").unwrap();
        git(tracked.path(), &["add", "sub/tools/run"]);
        git(tracked.path(), &["commit", "-q", "-m", "add tools/run"]);
        let tracked_base = git(tracked.path(), &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        assert!(missing_relative_program(
            "/bin/sh: 1: ./tools/run: not found",
            tracked.path(),
            &tracked_base,
            "sub/",
            "./tools/run",
        ));
        assert!(missing_relative_program(
            "/bin/sh: 1: ./run: not found",
            tracked.path(),
            &tracked_base,
            "sub/",
            "cd tools; ./run",
        ));

        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        script(bin.path(), "grok", &fails_with(NOT_SIGNED_IN));
        let mut o = opts(r.path(), &["grok"], Duration::from_secs(60));
        o.accept = "./check.sh".into();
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
        assert_eq!(code, 1, "{text}");
        let id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!text.contains("could not run (exit 127)"), "{text}");
        assert!(!text.contains("The check cannot run here"), "{text}");
        assert!(
            !text.contains("--accept '<a command that works>'"),
            "{text}"
        );
        assert!(
            text.contains("The acceptance command still fails."),
            "{text}"
        );
        assert!(
            text.contains(&format!("Continue:  pipishrimp relay --resume {id}")),
            "{text}"
        );
    }

    #[test]
    fn accept_timeout_verdict_and_flags() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        script(bin.path(), "agy", "echo partial > a.txt");
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(20));
        o.accept = "echo before-timeout; sleep 5".into();
        o.accept_timeout = Duration::from_secs(1);
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        let verdict = "The check did not finish within 1s, so nothing is known about the work.";
        let vpos = text.find(verdict).unwrap_or_else(|| panic!("{text}"));
        let opos = text
            .find("The acceptance command's last output:")
            .unwrap_or_else(|| panic!("{text}"));
        assert!(vpos < opos, "{text}");
        let id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            text.contains(&format!(
                "Change it:  pipishrimp relay --resume {id} --accept-timeout 2 \"<what is still wrong>\""
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "Continue:  pipishrimp relay --resume {id} --accept-timeout 2"
            )),
            "{text}"
        );
    }

    #[test]
    fn resume_of_picked_chain_reorders_signed_out_agy_and_typed_chain_does_not() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        let agy_calls = rec.path().join("agy.calls");
        script(
            bin.path(),
            "agy",
            &format!(
                "if [ \"$1\" = models ]; then\n\
                   printf '%s\\n' \"$*\" >> '{}'\n\
                   echo 'Error: Please sign in to view available models.' >&2\n\
                   exit 1\n\
                 fi\n\
                 echo 'Error: authentication timed out.' >&2\n\
                 exit 1",
                agy_calls.display()
            ),
        );
        script(bin.path(), "claude", "exit 1");

        // Run 1: picked chain with agy (model preserved) and claude.
        let mut o1 = opts(
            r.path(),
            &["agy:gemini-helium-high", "claude:sonnet"],
            Duration::from_secs(60),
        );
        o1.chain_from = Some("picked".into());
        o1.log_root = Some(logs.path().to_path_buf());
        let mut out1 = Vec::new();
        let code1 = run(&mut out1, bin.path().as_os_str(), &o1);
        let text1 = String::from_utf8(out1).unwrap();
        assert_eq!(code1, 1, "{text1}");
        assert!(
            text1.contains("(sign in to agy on this machine)"),
            "{text1}"
        );
        let rec1 = crate::relay_log::runs(logs.path())
            .into_iter()
            .find(|v| v["chain_from"] == "picked")
            .unwrap();
        let id1 = rec1["id"].as_str().unwrap().to_string();
        assert_eq!(rec1["stages"][0]["needs_sign_in"], true, "{rec1}");

        let resume_req = |run_id: &str, chain: Option<Vec<String>>| ResumeOptions {
            run: run_id.to_string(),
            cwd: r.path().to_path_buf(),
            log_root: Some(logs.path().to_path_buf()),
            followup: None,
            chain,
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

        // Resume without --chain of a picked run: asks agy once, moves it to the end, keeps
        // models, and prints the note.
        let _ = std::fs::remove_file(&agy_calls);
        let mut out2 = Vec::new();
        let _ = run_resume(&mut out2, bin.path().as_os_str(), &resume_req(&id1, None));
        let text2 = String::from_utf8(out2).unwrap();
        assert_eq!(std::fs::read_to_string(&agy_calls).unwrap(), "models\n");
        assert!(
            text2.contains(crate::relay_defaults::AGY_NOT_SIGNED_IN_NOTE),
            "{text2}"
        );
        let rec2 = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(
            rec2["chain"],
            json!(["claude:sonnet", "agy:gemini-helium-high"])
        );
        assert_eq!(rec2["stages"][0]["agent"], "claude");

        // Resume WITH --chain: does not ask agy, keeps typed order, no note.
        let _ = std::fs::remove_file(&agy_calls);
        let mut out3 = Vec::new();
        let _ = run_resume(
            &mut out3,
            bin.path().as_os_str(),
            &resume_req(
                &id1,
                Some(vec![
                    "agy:gemini-helium-high".into(),
                    "claude:sonnet".into(),
                ]),
            ),
        );
        let text3 = String::from_utf8(out3).unwrap();
        assert!(!agy_calls.exists(), "typed --chain must not call models");
        assert!(
            !text3.contains(crate::relay_defaults::AGY_NOT_SIGNED_IN_NOTE),
            "{text3}"
        );
        let rec3 = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(
            rec3["chain"],
            json!(["agy:gemini-helium-high", "claude:sonnet"])
        );
        assert_eq!(rec3["chain_from"], "typed");

        // Resume of a typed run without --chain: does not ask agy, keeps order, no note.
        let id3 = rec3["id"].as_str().unwrap().to_string();
        let _ = std::fs::remove_file(&agy_calls);
        let mut out4 = Vec::new();
        let _ = run_resume(&mut out4, bin.path().as_os_str(), &resume_req(&id3, None));
        let text4 = String::from_utf8(out4).unwrap();
        assert!(!agy_calls.exists(), "typed run resume must not call models");
        assert!(
            !text4.contains(crate::relay_defaults::AGY_NOT_SIGNED_IN_NOTE),
            "{text4}"
        );
        let rec4 = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(
            rec4["chain"],
            json!(["agy:gemini-helium-high", "claude:sonnet"])
        );
        assert_eq!(rec4["stages"][0]["agent"], "agy");
    }

    #[test]
    fn early_stage_record_stopped_during_check_writes_needs_sign_in() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        let ran_agent = rec.path().join("ran_agent");
        let pid_file = rec.path().join("check.pid");
        script(
            bin.path(),
            "grok",
            &format!(
                "touch '{}'\n{}",
                ran_agent.display(),
                fails_with(NOT_SIGNED_IN)
            ),
        );
        let mut o = opts(r.path(), &["grok"], Duration::from_secs(20));
        o.accept = format!(
            "if [ -f '{}' ]; then echo $$ > '{}'; sleep 30; fi; exit 1",
            ran_agent.display(),
            pid_file.display()
        );
        o.log_root = Some(logs.path().to_path_buf());
        let stop = StopFlag::new();
        let mut out = Vec::new();
        std::thread::scope(|s| {
            s.spawn(|| {
                wait_pid(&pid_file, Duration::from_secs(5));
                stop.request(143);
            });
            run_with_stop(&mut out, bin.path().as_os_str(), &o, &stop);
        });
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run_rec["stages"][0]["needs_sign_in"], true, "{run_rec}");
        assert_eq!(run_rec["stages"][0]["could_not_work"], true, "{run_rec}");
    }

    #[test]
    fn refused_stage_for_unknown_model_keeps_previous_agent_and_marks_could_not_work() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        script(bin.path(), "agy", "echo partial > a.txt; echo agy-marker");
        script(bin.path(), "claude", &fails_with("Error: unknown model"));
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "printf '%s' \"$2\" > '{}/prompt3.txt'; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let mut o = opts(
            r.path(),
            &["agy", "claude", "cursor-agent"],
            Duration::from_secs(20),
        );
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        let prompt = std::fs::read_to_string(rec.path().join("prompt3.txt")).unwrap();
        assert!(
            prompt.contains("The previous agent (agy) worked on it first"),
            "{prompt}"
        );
        assert!(!prompt.contains("(claude)"), "{prompt}");
        let run_rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(run_rec["stages"][1]["could_not_work"], true, "{run_rec}");
    }

    #[test]
    fn both_renamed_caution_names_missing_files_when_both_gone() {
        let r = repo();
        git(r.path(), &["commit", "-q", "--allow-empty", "-m", "empty"]);
        let rev = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();
        let c = relay_resume::OpenConflict {
            path: "f.txt".into(),
            kind: relay_resume::ConflictKind::BothRenamed,
            branch: "main".into(),
            left: None,
            own_markers: 0,
            from_theirs: false,
            missing: false,
            merge: None,
            names: vec!["A.txt".into(), "B.txt".into()],
        };
        let cautions = build_conflict_cautions(
            r.path(),
            &rev,
            std::slice::from_ref(&c),
            std::slice::from_ref(&c),
            None,
        );
        assert_eq!(
            cautions,
            vec!["f.txt (A.txt here, B.txt on main) is not on the relay branch any more"]
        );
    }

    #[test]
    fn resume_before_limit_resets_ends_with_no_agent_could_work_and_wait() {
        let bin = tempfile::tempdir().unwrap();
        let r = repo();
        let reset_at = default_now_secs() + 1800;
        let rl = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{reset_at},"rateLimitType":"five_hour"}}}}"#
        );
        script(bin.path(), "claude", &format!("{}\nexit 1", echo_json(&rl)));

        for unchecked in [false, true] {
            let logs = tempfile::tempdir().unwrap();
            let mut o = opts(r.path(), &["claude"], Duration::from_secs(60));
            o.unchecked = unchecked;
            if unchecked {
                o.accept.clear();
            }
            o.log_root = Some(logs.path().to_path_buf());
            let mut out = Vec::new();
            assert_eq!(
                run_inner(
                    &mut out,
                    bin.path().as_os_str(),
                    &o,
                    &StopFlag::new(),
                    &fast_clock(),
                ),
                1
            );
            let a_id = crate::relay_log::runs(logs.path())[0]["id"]
                .as_str()
                .unwrap()
                .to_string();

            let req = resume_req(&a_id, r.path(), logs.path());
            let mut out = Vec::new();
            let code = run_resume_inner(
                &mut out,
                bin.path().as_os_str(),
                &req,
                &StopFlag::new(),
                &fast_clock(),
            );
            let text = String::from_utf8(out).unwrap();
            assert_eq!(code, 1, "unchecked={unchecked}: {text}");
            let b_id = crate::relay_log::runs(logs.path())
                .into_iter()
                .find(|v| v["resumed_from"] == a_id.as_str())
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(
                text.contains("note: skipping claude (claude already ran out of usage)"),
                "unchecked={unchecked}: {text}"
            );
            assert!(
                text.contains("No agent could work:\n  claude: out of usage:"),
                "unchecked={unchecked}: {text}"
            );
            assert!(
                text.contains(&format!(
                    "Continue:  pipishrimp relay --resume {b_id} --detach --wait-for-limit 2h"
                )),
                "unchecked={unchecked}: {text}"
            );
            assert!(
                !text.contains("No agent changed a file, so there is nothing to review."),
                "unchecked={unchecked}: {text}"
            );
            assert!(
                !text.contains("for you to inspect"),
                "unchecked={unchecked}: {text}"
            );
            assert!(
                !text.contains("Change it:"),
                "unchecked={unchecked}: {text}"
            );
        }
    }

    #[test]
    fn wait_for_limit_only_when_all_blocked_and_keeps_continue_options() {
        // One agent out of usage, another fails normally -> Continue without --wait-for-limit.
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        let reset_at = default_now_secs() + 1800;
        let rl = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{reset_at},"rateLimitType":"five_hour"}}}}"#
        );
        script(bin.path(), "claude", &format!("{}\nexit 1", echo_json(&rl)));
        script(bin.path(), "cursor-agent", "exit 1");
        let mut o = opts(
            r.path(),
            &["claude", "cursor-agent"],
            Duration::from_secs(60),
        );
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
        assert_eq!(code, 1, "{text}");
        let id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!text.contains("--wait-for-limit"), "{text}");
        assert!(
            text.contains(&format!("Continue:  pipishrimp relay --resume {id}")),
            "{text}"
        );

        // When both apply (all blocked + continue_command adds --stage-timeout), keep the options.
        let mut log = crate::relay_log::RunLog::create(
            logs.path(),
            "relay/wait-opt",
            json!({ "stage_timeout": 300, "detached": false }),
        )
        .unwrap();
        log.stage(1, "", "", "", json!({ "timed_out": true }));
        let mut exhausted = HashMap::new();
        exhausted.insert(
            "claude".to_string(),
            ExhaustedAgent {
                chain_index: Some(0),
                resets_at: Some(reset_at),
                message: Some("limit".to_string()),
            },
        );
        let mut out = Vec::new();
        note_continue_or_wait(&mut out, &Some(log), &o, &exhausted, true, &fast_clock());
        let line = String::from_utf8(out).unwrap();
        assert!(
            line.contains(
                "Continue:  pipishrimp relay --resume relay-wait-opt --detach --stage-timeout 600 --wait-for-limit 2h   (waits until "
            ),
            "{line}"
        );

        let mut det_log = crate::relay_log::RunLog::create(
            logs.path(),
            "relay/wait-opt-det",
            json!({ "stage_timeout": 300, "detached": true }),
        )
        .unwrap();
        det_log.stage(1, "", "", "", json!({ "timed_out": true }));
        let mut out = Vec::new();
        note_continue_or_wait(
            &mut out,
            &Some(det_log),
            &o,
            &exhausted,
            true,
            &fast_clock(),
        );
        let det_line = String::from_utf8(out).unwrap();
        assert!(
            det_line.contains(
                "Continue:  pipishrimp relay --resume relay-wait-opt-det --detach --stage-timeout 600 --wait-for-limit 2h   (waits until "
            ),
            "{det_line}"
        );
        assert_eq!(det_line.matches("--detach").count(), 1, "{det_line}");
    }

    #[test]
    fn unchecked_no_change_uses_ask_again_only_after_clean_finish() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        script(bin.path(), "agy", "echo 'nothing to do'");
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.unchecked = true;
        o.accept.clear();
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let text = String::from_utf8(out).unwrap();
        let ok_id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            text.contains("No agent changed a file, so there is nothing to review."),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "Ask again, more exactly:  pipishrimp relay --resume {ok_id} \"<what to change, and in which file>\""
            )),
            "{text}"
        );
        assert!(!text.contains("Continue:"), "{text}");

        // Failed exit 1 with no file change keeps Continue:.
        script(bin.path(), "agy", "echo boom >&2; exit 1");
        let logs2 = tempfile::tempdir().unwrap();
        o.log_root = Some(logs2.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 1);
        let text2 = String::from_utf8(out).unwrap();
        let fail_id = crate::relay_log::runs(logs2.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            text2.contains("No agent could work:\n  agy: boom\n"),
            "{text2}"
        );
        assert!(
            text2.contains(&format!("Continue:  pipishrimp relay --resume {fail_id}")),
            "{text2}"
        );
        assert!(!text2.contains("Ask again, more exactly:"), "{text2}");
    }

    #[test]
    fn codex_try_again_reset_times_and_sign_in_hint() {
        let resolve_hhmm = |_now: i64, h: u32, m: u32| Some(i64::from(h * 3600 + m * 60));
        let resolve_date = |y: i32, mo: u32, d: u32, h: u32, m: u32| {
            Some(i64::from(y) * 100_000_000 + i64::from(mo * 1_000_000 + d * 10_000 + h * 100 + m))
        };
        assert_eq!(
            parse_reset_time_full(
                "You've hit your usage limit. Try again at 12:53 AM.",
                1000,
                resolve_hhmm,
                resolve_date
            ),
            Some(53 * 60)
        );
        assert_eq!(
            parse_reset_time_full(
                "You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/codex/settings/usage to purchase more credits or try again at Dec 25th, 2026 12:53 AM.",
                1000,
                resolve_hhmm,
                resolve_date
            ),
            Some(202612250053)
        );
        for (msg, expected) in [
            ("try again at Jan 1st, 2027 9:05 PM", Some(202701012105)),
            ("try again at Feb 2nd, 2026 12:00 PM", Some(202602021200)),
            ("try again at Mar 3rd, 2026 1:15 AM", Some(202603030115)),
            ("try again later.", None),
            ("try again at Feb 30th, 2026 12:53 AM", None),
        ] {
            assert_eq!(
                parse_reset_time_full(msg, 1000, resolve_hhmm, |y, mo, d, h, m| {
                    local_datetime_unix(y, mo, d, h, m)?;
                    resolve_date(y, mo, d, h, m)
                }),
                expected,
                "{msg}"
            );
        }
        assert_eq!(
            parse_reset_time("try again at Dec 25th, 2026 12:53 AM.", 1000),
            local_datetime_unix(2026, 12, 25, 0, 53)
        );
        assert_eq!(
            failure_reason("Reading additional input from stdin...\n", None),
            None
        );
        let auth = "Reconnecting... 2/5 (unexpected status 401 Unauthorized: Missing bearer or basic authentication in header)";
        assert!(needs_sign_in(auth, "codex"));
        assert!(!needs_sign_in(auth, "claude"));
        assert_eq!(
            reason_hint_with(auth, "codex", 0, Some("1-2-0"), |_| false),
            " (sign in to codex on this machine with `codex login`), then: pipishrimp relay --resume 1-2-0"
        );
        assert_eq!(
            reason_hint_with(auth, "codex", 0, Some("1-2-0"), |name| {
                name == "CODEX_API_KEY"
            }),
            " (codex used CODEX_API_KEY: correct it or unset it), then: pipishrimp relay --resume 1-2-0"
        );
        assert_eq!(
            reason_hint_with(auth, "codex", 0, None, |name| name == "CODEX_API_KEY"),
            " (codex used CODEX_API_KEY: correct it or unset it)"
        );
        for expired in [
            "Your access token could not be refreshed because your refresh token has expired. Please log out and sign in again.",
            "Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.",
            "Your access token could not be refreshed because your refresh token was revoked.",
            "Could not refresh your access token. Please log out and sign in again.",
        ] {
            assert!(needs_sign_in(expired, "codex"), "{expired}");
            assert!(!needs_sign_in(expired, "claude"), "{expired}");
            assert_eq!(
                reason_hint_with(expired, "codex", 0, Some("1-2-0"), |_| false),
                " (sign in to codex on this machine with `codex login`), then: pipishrimp relay --resume 1-2-0",
                "{expired}"
            );
        }
        for agy_msg in [
            "Error: authentication timed out.",
            "AUTHENTICATION REQUIRED to continue",
            "Error: Please sign in to view available models.",
        ] {
            assert!(needs_sign_in(agy_msg, "agy"), "{agy_msg}");
            assert!(!needs_sign_in(agy_msg, "claude"), "{agy_msg}");
            assert_eq!(
                reason_hint_with(agy_msg, "agy", 0, Some("1-2-0"), |_| false),
                " (sign in to agy on this machine), then: pipishrimp relay --resume 1-2-0",
                "{agy_msg}"
            );
        }
    }

    #[test]
    fn codex_stand_in_passes_add_dir_only_from_subfolder() {
        let read_args = |path: &Path| -> Vec<String> {
            std::fs::read(path)
                .unwrap()
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect()
        };
        let add_dir_of = |args: &[String]| -> Option<String> {
            args.windows(2)
                .find(|w| w[0] == "--add-dir")
                .map(|w| w[1].clone())
        };
        let r = repo();
        let sub = r.path().join("pkg");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("mod.rs"), "// pkg\n").unwrap();
        git(r.path(), &["add", "pkg/mod.rs"]);
        git(r.path(), &["commit", "-q", "-m", "add pkg"]);

        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let stage_args = rec.path().join("codex.stage.args");
        let review_args = rec.path().join("codex.review.args");
        let agy_args = rec.path().join("agy.args");
        let codex_body = format!(
            "if [ ! -f '{0}' ]; then printf '%s\\000' \"$@\" > '{0}'; else printf '%s\\000' \"$@\" > '{1}'; fi\n\
             top=$(git rev-parse --show-toplevel)\n\
             if ! grep -q fixed \"$top/state.txt\"; then echo fixed > \"$top/state.txt\"; fi\n\
             cat <<'EOF'\n\
             {{\"type\":\"thread.started\",\"thread_id\":\"t1\"}}\n\
             {{\"type\":\"turn.started\"}}\n\
             {{\"type\":\"item.completed\",\"item\":{{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"REVIEW: PASS\"}}}}\n\
             {{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"cached_input_tokens\":0,\"output_tokens\":1,\"reasoning_output_tokens\":0}}}}\n\
             EOF",
            stage_args.display(),
            review_args.display()
        );
        script(bin.path(), "codex", &codex_body);
        script(
            bin.path(),
            "agy",
            &format!(
                "printf '%s\\000' \"$@\" > '{}'\n\
                 top=$(git rev-parse --show-toplevel)\n\
                 echo fixed > \"$top/state.txt\"",
                agy_args.display()
            ),
        );

        // Started from a subfolder: codex stage gets `--add-dir <worktree>`.
        let logs1 = tempfile::tempdir().unwrap();
        let mut o1 = opts(&sub, &["codex"], Duration::from_secs(20));
        o1.accept = "grep -q fixed ../state.txt".into();
        o1.log_root = Some(logs1.path().to_path_buf());
        let mut out1 = Vec::new();
        assert_eq!(run(&mut out1, bin.path().as_os_str(), &o1), 0);
        let wt1 = crate::relay_log::runs(logs1.path())[0]["worktree"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            add_dir_of(&read_args(&stage_args)).as_deref(),
            Some(wt1.as_str())
        );

        // Started from a subfolder: agy stage does not get `--add-dir`; codex reviewer does.
        let _ = std::fs::remove_file(&stage_args);
        let _ = std::fs::remove_file(&review_args);
        let logs2 = tempfile::tempdir().unwrap();
        let mut o2 = opts(&sub, &["agy"], Duration::from_secs(20));
        o2.accept = "grep -q fixed ../state.txt".into();
        o2.review = Some("codex".into());
        o2.log_root = Some(logs2.path().to_path_buf());
        let mut out2 = Vec::new();
        assert_eq!(run(&mut out2, bin.path().as_os_str(), &o2), 0);
        let wt2 = crate::relay_log::runs(logs2.path())[0]["worktree"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(add_dir_of(&read_args(&agy_args)), None);
        assert_eq!(
            add_dir_of(&read_args(&stage_args)).as_deref(),
            Some(wt2.as_str())
        );

        // Started at the top of the worktree: neither codex stage nor reviewer gets `--add-dir`.
        let _ = std::fs::remove_file(&stage_args);
        let _ = std::fs::remove_file(&review_args);
        let mut o3 = opts(r.path(), &["codex"], Duration::from_secs(20));
        o3.review = Some("codex".into());
        let mut out3 = Vec::new();
        assert_eq!(run(&mut out3, bin.path().as_os_str(), &o3), 0);
        assert_eq!(add_dir_of(&read_args(&stage_args)), None);
        assert_eq!(add_dir_of(&read_args(&review_args)), None);
    }

    #[test]
    fn codex_stand_in_relay_run_uses_json_stream_and_records_final_text() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "codex",
            r#"echo fixed > state.txt
echo 'Reading additional input from stdin...' >&2
cat <<'EOF'
{"type":"thread.started","thread_id":"01a2a9f8-ac38-7822-b232-dd331c28e072"}
{"type":"turn.started"}
{"type":"item.completed","item":{"id":"item_0","type":"reasoning","text":"**Looking at the repo**"}}
{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"I will write the file."}}
{"type":"item.started","item":{"id":"item_2","type":"command_execution","command":"/bin/bash -lc 'echo good > f && cat f'","aggregated_output":"","exit_code":null,"status":"in_progress"}}
{"type":"item.completed","item":{"id":"item_2","type":"command_execution","command":"/bin/bash -lc 'echo good > f && cat f'","aggregated_output":"good\n","exit_code":0,"status":"completed"}}
{"type":"item.completed","item":{"id":"item_3","type":"command_execution","command":"/bin/bash -lc false","aggregated_output":"","exit_code":1,"status":"failed"}}
{"type":"item.started","item":{"id":"item_0","type":"file_change","changes":[{"path":"/w/f","kind":"add"}],"status":"in_progress"}}
{"type":"item.completed","item":{"id":"item_0","type":"file_change","changes":[{"path":"/w/f","kind":"add"}],"status":"completed"}}
{"type":"item.completed","item":{"id":"item_6","type":"agent_message","text":"Wrote f.\n\nAll done."}}
{"type":"turn.completed","usage":{"input_tokens":500,"cached_input_tokens":0,"output_tokens":100,"reasoning_output_tokens":0}}
EOF"#,
        );
        let r = repo();
        let mut o = opts(r.path(), &["codex"], Duration::from_secs(20));
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, bin.path().as_os_str(), &o), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Accepted"), "{text}");
        let runs = crate::relay_log::runs(logs.path());
        assert_eq!(runs.len(), 1);
        let rec = &runs[0];
        assert_eq!(rec["accepted"], true);
        assert_eq!(rec["stages"][0]["agent"], "codex");
        assert_eq!(rec["stages"][0]["tool_calls"], 3);
        let dir = logs.path().join(rec["id"].as_str().unwrap());
        let agent_log = std::fs::read_to_string(dir.join("stage1.agent.log")).unwrap();
        assert!(agent_log.contains("Wrote f.\n\nAll done."), "{agent_log}");
        assert!(!agent_log.contains("Looking at the repo"), "{agent_log}");
    }

    const CODEX_SIGNED_OUT_STDERR: &str = "Reading additional input from stdin...\n2026-12-29T01:22:37.969730Z ERROR codex_api::endpoint::responses_websocket: failed to connect to websocket: HTTP error: 401 Unauthorized, url: wss://api.openai.com/v1/responses";
    const CODEX_SIGNED_OUT_ERROR: &str = "unexpected status 401 Unauthorized: Missing bearer or basic authentication in header, url: https://api.openai.com/v1/responses, request id: req_123";

    #[test]
    fn program_log_line_yields_to_error_text_and_strips_prefix() {
        assert_eq!(
            failure_reason(CODEX_SIGNED_OUT_STDERR, Some(CODEX_SIGNED_OUT_ERROR)).as_deref(),
            Some(CODEX_SIGNED_OUT_ERROR)
        );
        let stripped = "failed to connect to websocket: HTTP error: 401 Unauthorized, url: wss://api.openai.com/v1/responses";
        assert_eq!(
            failure_reason(CODEX_SIGNED_OUT_STDERR, None).as_deref(),
            Some(stripped)
        );
        assert_eq!(
            failure_reason(CODEX_SIGNED_OUT_STDERR, Some("   ")).as_deref(),
            Some(stripped)
        );
        assert_eq!(
            failure_reason("Error: Not signed in.\n", Some(CODEX_SIGNED_OUT_ERROR)).as_deref(),
            Some("Error: Not signed in.")
        );
        for (stderr, error_text, expected) in [
            (
                "2026-12-29T01:22:37Z WARN a::b::c: retrying",
                None,
                "retrying",
            ),
            (
                "2026-12-29T01:22:37+00:00  INFO  a::b: starting up",
                None,
                "starting up",
            ),
            (
                "2026-12-29T01:22:37-0500 DEBUG a::b: details",
                Some("real error"),
                "real error",
            ),
            (
                "2026-12-29 01:22:37.123ZTRACE a::b: trace error",
                None,
                "trace error",
            ),
            (
                "2026-12-29T01:22:37Z ERROR Error: connection refused",
                None,
                "Error: connection refused",
            ),
            (
                "2026-12-29T01:22:37Z ERROR failed to connect: timeout",
                None,
                "failed to connect: timeout",
            ),
            (
                "2026-12-29T01:22:37Z ERRORS a::b: not a level",
                Some("real error"),
                "2026-12-29T01:22:37Z ERRORS a::b: not a level",
            ),
        ] {
            assert_eq!(
                failure_reason(stderr, error_text).as_deref(),
                Some(expected),
                "{stderr}"
            );
        }
    }

    #[test]
    fn unchecked_run_says_no_agent_could_work_for_signed_out_codex() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        script(
            bin.path(),
            "codex",
            &format!(
                "cat >&2 <<'EOF'\n{CODEX_SIGNED_OUT_STDERR}\nEOF\ncat <<'EOF'\n{{\"type\":\"thread.started\",\"thread_id\":\"01a2a9f8-ac38-7822-b232-dd331c28e072\"}}\n{{\"type\":\"turn.started\"}}\n{{\"type\":\"turn.failed\",\"error\":{{\"message\":\"{CODEX_SIGNED_OUT_ERROR}\"}}}}\nEOF\nexit 1"
            ),
        );
        let r = repo();
        let mut o = opts(r.path(), &["codex"], Duration::from_secs(60));
        o.unchecked = true;
        o.accept.clear();
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        let id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            text.contains(&format!(
                "note: codex said: {CODEX_SIGNED_OUT_ERROR} (sign in to codex on this machine with `codex login`), then: pipishrimp relay --resume {id}"
            )),
            "{text}"
        );
        let block = format!("\nNo agent could work:\n  codex: {CODEX_SIGNED_OUT_ERROR}\nLog:");
        assert!(text.contains(&block), "{text}");
        assert!(
            text.contains(&format!("Continue:  pipishrimp relay --resume {id}")),
            "{text}"
        );
        assert!(!text.contains("No agent changed a file"), "{text}");
        assert!(!text.contains("(its own claim)"), "{text}");

        // Edits inside a nested repository keep their ending even when the agent failed.
        let bin2 = tempfile::tempdir().unwrap();
        script(
            bin2.path(),
            "codex",
            &format!(
                "echo x > sub/file.txt\n{}",
                fails_with("Error: Not signed in.")
            ),
        );
        let r2 = repo();
        let head = git(r2.path(), &["rev-parse", "HEAD"]).trim().to_string();
        let link = format!("160000,{head},sub");
        git(r2.path(), &["update-index", "--add", "--cacheinfo", &link]);
        git(r2.path(), &["commit", "-q", "-m", "submodule"]);
        let mut o2 = opts(r2.path(), &["codex"], Duration::from_secs(60));
        o2.unchecked = true;
        o2.accept.clear();
        let mut out2 = Vec::new();
        let code2 = run(&mut out2, bin2.path().as_os_str(), &o2);
        let text2 = String::from_utf8(out2).unwrap();
        assert_eq!(code2, 1, "{text2}");
        assert!(
            text2.contains("the edits are inside sub (a submodule or nested repository)"),
            "{text2}"
        );
        assert!(!text2.contains("No agent could work"), "{text2}");
    }

    #[test]
    fn join_and_formats_one_two_and_three_names() {
        assert_eq!(join_and(&[]), "");
        assert_eq!(join_and(&["a".into()]), "a");
        assert_eq!(join_and(&["a".into(), "b".into()]), "a and b");
        assert_eq!(
            join_and(&["a".into(), "b".into(), "c".into()]),
            "a, b and c"
        );
    }

    #[test]
    fn picked_chain_extends_with_next_installed_agent_when_none_could_work() {
        // With --accept: two signed-out agents, third works -> accepted and recorded in chain.
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        script(bin.path(), "agy", &fails_with(NOT_SIGNED_IN));
        script(bin.path(), "cursor-agent", &fails_with(NOT_SIGNED_IN));
        script(bin.path(), "claude", "echo fixed > state.txt; exit 0");
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(60));
        o.chain_from = Some("picked".into());
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains(
                "note: agy and cursor-agent could not work; going on with claude (installed too)"
            ),
            "{text}"
        );
        assert!(!text.contains("Not tried:"), "{text}");
        let rec = &crate::relay_log::runs(logs.path())[0];
        assert_eq!(rec["chain"], json!(["agy", "cursor-agent", "claude"]));
        assert_eq!(rec["chain_from"], "picked");
        assert_eq!(rec["stages"].as_array().unwrap().len(), 3);

        // Without --accept: same extension, exits 3 and records chain.
        let logs_u = tempfile::tempdir().unwrap();
        let mut ou = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(60));
        ou.chain_from = Some("picked".into());
        ou.unchecked = true;
        ou.accept.clear();
        ou.log_root = Some(logs_u.path().to_path_buf());
        let mut out = Vec::new();
        let code_u = run(&mut out, bin.path().as_os_str(), &ou);
        let text_u = String::from_utf8(out).unwrap();
        assert_eq!(code_u, 3, "{text_u}");
        assert!(
            text_u.contains(
                "note: agy and cursor-agent could not work; going on with claude (installed too)"
            ),
            "{text_u}"
        );
        let rec_u = &crate::relay_log::runs(logs_u.path())[0];
        assert_eq!(rec_u["chain"], json!(["agy", "cursor-agent", "claude"]));
        assert_eq!(rec_u["chain_from"], "picked");
    }

    #[test]
    fn named_chain_and_failing_check_after_work_are_not_extended() {
        let bin = tempfile::tempdir().unwrap();
        let rec_dir = tempfile::tempdir().unwrap();
        let claude_ran = rec_dir.path().join("claude_ran");
        let r = repo();
        script(bin.path(), "agy", &fails_with(NOT_SIGNED_IN));
        script(bin.path(), "cursor-agent", &fails_with(NOT_SIGNED_IN));
        script(
            bin.path(),
            "claude",
            &format!(
                "touch '{}'; echo fixed > state.txt; exit 0",
                claude_ran.display()
            ),
        );

        // Named chain (chain_from is None / "typed") is never extended.
        let logs_named = tempfile::tempdir().unwrap();
        let mut o_named = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(60));
        o_named.log_root = Some(logs_named.path().to_path_buf());
        let mut out = Vec::new();
        let code_named = run(&mut out, bin.path().as_os_str(), &o_named);
        let text_named = String::from_utf8(out).unwrap();
        assert_eq!(code_named, 1, "{text_named}");
        assert!(!claude_ran.exists(), "{text_named}");
        assert!(!text_named.contains("going on with"), "{text_named}");
        assert_eq!(
            crate::relay_log::runs(logs_named.path())[0]["chain"],
            json!(["agy", "cursor-agent"])
        );

        // Picked chain where one stage worked with a failing check is not extended.
        script(
            bin.path(),
            "cursor-agent",
            "echo partial > state.txt; exit 0",
        );
        let logs_worked = tempfile::tempdir().unwrap();
        let mut o_worked = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(60));
        o_worked.chain_from = Some("picked".into());
        o_worked.log_root = Some(logs_worked.path().to_path_buf());
        let mut out = Vec::new();
        let code_worked = run(&mut out, bin.path().as_os_str(), &o_worked);
        let text_worked = String::from_utf8(out).unwrap();
        assert_eq!(code_worked, 1, "{text_worked}");
        assert!(!claude_ran.exists(), "{text_worked}");
        assert!(!text_worked.contains("going on with"), "{text_worked}");
        assert_eq!(
            crate::relay_log::runs(logs_worked.path())[0]["chain"],
            json!(["agy", "cursor-agent"])
        );
    }

    #[test]
    fn picked_chain_with_all_agents_failing_names_each_once_with_no_not_tried_line() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        script(bin.path(), "agy", &fails_with(NOT_SIGNED_IN));
        script(bin.path(), "cursor-agent", &fails_with(NOT_SIGNED_IN));
        script(bin.path(), "claude", &fails_with(NOT_SIGNED_IN));
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(60));
        o.chain_from = Some("picked".into());
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(
            text.contains(
                "note: agy and cursor-agent could not work; going on with claude (installed too)"
            ),
            "{text}"
        );
        assert!(!text.contains("Not tried:"), "{text}");
        let block = text
            .split("No agent could work:")
            .nth(1)
            .unwrap_or_default();
        assert_eq!(block.matches("  agy:").count(), 1, "{text}");
        assert_eq!(block.matches("  cursor-agent:").count(), 1, "{text}");
        assert_eq!(block.matches("  claude:").count(), 1, "{text}");
        assert_eq!(
            crate::relay_log::runs(logs.path())[0]["chain"],
            json!(["agy", "cursor-agent", "claude"])
        );
    }

    #[test]
    fn picked_chain_out_of_usage_with_wait_for_limit_goes_on_at_once() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        let reset_at = default_now_secs() + 1800;
        let rl = format!(
            r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{reset_at},"rateLimitType":"five_hour"}}}}"#
        );
        script(bin.path(), "agy", &format!("{}\nexit 1", echo_json(&rl)));
        script(
            bin.path(),
            "cursor-agent",
            &format!("{}\nexit 1", echo_json(&rl)),
        );
        script(bin.path(), "claude", "echo fixed > state.txt; exit 0");
        let mut o = opts(r.path(), &["agy", "cursor-agent"], Duration::from_secs(60));
        o.chain_from = Some("picked".into());
        o.wait_for_limit = Some(Duration::from_secs(7200));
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
        assert!(
            !text.contains("waiting for ") && !text.contains("usage limit to reset"),
            "{text}"
        );
        assert!(
            text.contains(
                "note: agy and cursor-agent could not work; going on with claude (installed too)"
            ),
            "{text}"
        );
        assert_eq!(
            crate::relay_log::runs(logs.path())[0]["chain"],
            json!(["agy", "cursor-agent", "claude"])
        );
    }

    #[test]
    fn silent_last_agent_in_picked_chain_is_not_retried_when_another_is_installed() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let grok_starts = rec.path().join("grok_starts");
        let r = repo();
        let init = r#"{"type":"system","subtype":"init","model":"grok-4.7"}"#;
        script(
            bin.path(),
            "grok",
            &format!(
                "echo x >> '{}'\n{}\nexit 0",
                grok_starts.display(),
                echo_json(init),
            ),
        );
        script(bin.path(), "claude", "echo fixed > state.txt; exit 0");
        let mut o = opts(r.path(), &["grok"], Duration::from_secs(60));
        o.chain_from = Some("picked".into());
        let mut out = Vec::new();
        let code = run(&mut out, bin.path().as_os_str(), &o);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("ended without a final answer"), "{text}");
        assert!(!text.contains("trying it once more"), "{text}");
        assert!(
            text.contains("note: grok could not work; going on with claude (installed too)"),
            "{text}"
        );
        let starts = std::fs::read_to_string(&grok_starts).unwrap();
        assert_eq!(starts.lines().count(), 1, "{starts}");
    }

    #[test]
    fn removed_tracked_accept_script_stays_ordinary_failure_after_resume() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        std::fs::create_dir(r.path().join("tools")).unwrap();
        let tool = r.path().join("tools/run");
        std::fs::write(&tool, "#!/bin/sh\ngrep -q fixed state.txt\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        git(r.path(), &["add", "tools/run"]);
        git(r.path(), &["commit", "-q", "-m", "add tools/run"]);

        // Stage 1 deletes the tracked script and fails.
        script(bin.path(), "agy", "rm tools/run");
        let mut o = opts(r.path(), &["agy"], Duration::from_secs(60));
        o.accept = "./tools/run".into();
        o.log_root = Some(logs.path().to_path_buf());
        let mut out = Vec::new();
        assert_eq!(
            run_inner(
                &mut out,
                bin.path().as_os_str(),
                &o,
                &StopFlag::new(),
                &fast_clock(),
            ),
            1
        );
        let a_id = crate::relay_log::runs(logs.path())[0]["id"]
            .as_str()
            .unwrap()
            .to_string();

        // On resume with an agent that cannot work, exit 127 must still be treated as an ordinary
        // failed check because the original base commit tracks `tools/run`.
        script(bin.path(), "grok", &fails_with(NOT_SIGNED_IN));
        let mut req = resume_req(&a_id, r.path(), logs.path());
        req.chain = Some(vec!["grok".into()]);
        let mut out = Vec::new();
        let code = run_resume_inner(
            &mut out,
            bin.path().as_os_str(),
            &req,
            &StopFlag::new(),
            &fast_clock(),
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{text}");
        assert!(!text.contains("could not run (exit 127)"), "{text}");
        assert!(!text.contains("The check cannot run here"), "{text}");
        assert!(
            !text.contains("--accept '<a command that works>'"),
            "{text}"
        );
        assert!(text.contains("No stage passed"), "{text}");
        assert!(text.contains("Change it:"), "{text}");
    }

    #[test]
    fn leading_cd_accept_reports_ignored_program_and_unlinked_deps() {
        let bin = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        std::fs::write(r.path().join(".gitignore"), "web/node_modules/\n").unwrap();
        std::fs::create_dir_all(r.path().join("web")).unwrap();
        std::fs::write(r.path().join("web/package.json"), "{}\n").unwrap();
        git(r.path(), &["add", ".gitignore", "web/package.json"]);
        git(
            r.path(),
            &["commit", "-q", "-m", "add web and ignore node_modules"],
        );
        std::fs::create_dir_all(r.path().join("web/node_modules/.bin")).unwrap();
        let jest = r.path().join("web/node_modules/.bin/jest");
        std::fs::write(&jest, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&jest, std::fs::Permissions::from_mode(0o755)).unwrap();

        script(bin.path(), "grok", &fails_with(NOT_SIGNED_IN));
        let mut o = opts(r.path(), &["grok"], Duration::from_secs(60));
        o.accept = "cd web && node_modules/.bin/jest".into();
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
        assert_eq!(code, 1, "{text}");
        assert!(
            text.contains("note: the acceptance command could not run (exit 127)"),
            "{text}"
        );
        assert!(
            text.contains(
                "note: web/node_modules is not in the relay worktree; --link web/node_modules links yours in"
            ),
            "{text}"
        );
    }

    #[test]
    fn empty_blocked_followup_and_interrupted_carry_over_prompts() {
        let bin = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let r = repo();
        let base = git(r.path(), &["rev-parse", "HEAD"]).trim().to_string();

        // Follow-up resume after a run whose only stage could not work keeps follow-up text,
        // acceptance command, and result, without handoff boilerplate or error output.
        git(r.path(), &["branch", "relay/blocked", &base]);
        write_run_json(
            logs.path(),
            "relay-blocked",
            &json!({
                "id": "relay-blocked", "started": 1_000, "finished": true, "accepted": false,
                "task": "make state.txt say fixed", "chain": ["grok"],
                "accept": "grep -q fixed state.txt", "repo": r.path().display().to_string(),
                "base": base, "branch": "relay/blocked", "worktree": "/no/such/wt",
                "stages": [{
                    "n": 1, "agent": "grok", "how": "exit 1", "exit": 1,
                    "files": 0, "tool_calls": 0, "could_not_work": true,
                    "error_text": "Error: Not signed in.", "accepted": false,
                }],
            }),
        );
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "printf '%s' \"$2\" > '{}/followup.txt'; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let mut req_fu = resume_req("relay-blocked", r.path(), logs.path());
        req_fu.chain = Some(vec!["cursor-agent".into()]);
        req_fu.followup = Some("also keep docs updated".into());
        let mut out = Vec::new();
        assert_eq!(
            run_resume_inner(
                &mut out,
                bin.path().as_os_str(),
                &req_fu,
                &StopFlag::new(),
                &fast_clock(),
            ),
            0
        );
        let fu_prompt = std::fs::read_to_string(rec.path().join("followup.txt")).unwrap();
        assert!(!fu_prompt.contains("This is stage"), "{fu_prompt}");
        assert!(!fu_prompt.contains("previous agent"), "{fu_prompt}");
        assert!(!fu_prompt.contains("Not signed in"), "{fu_prompt}");
        assert!(fu_prompt.contains("also keep docs updated"), "{fu_prompt}");
        assert!(
            fu_prompt.contains("Acceptance command: grep -q fixed state.txt"),
            "{fu_prompt}"
        );
        assert!(
            fu_prompt.contains("Result of running the acceptance command"),
            "{fu_prompt}"
        );

        // Resume after an empty interrupted stage skips back to the worked agent when clean,
        // and keeps the interrupted agent when its worktree had uncommitted edits carried over.
        let r2 = repo();
        let logs2 = tempfile::tempdir().unwrap();
        let base2 = git(r2.path(), &["rev-parse", "HEAD"]).trim().to_string();
        let wt_parent = tempfile::tempdir().unwrap();
        let wt_b = wt_parent.path().join("wt-b");
        git(r2.path(), &["branch", "relay/a", &base2]);
        let a_dir = logs2.path().join("relay-a");
        std::fs::create_dir_all(&a_dir).unwrap();
        std::fs::write(a_dir.join("stage1.agent.log"), "agy-worked-report\n").unwrap();
        write_run_json(
            logs2.path(),
            "relay-a",
            &json!({
                "id": "relay-a", "started": 1_000, "finished": true, "accepted": false,
                "task": "make state.txt say fixed", "chain": ["agy"],
                "accept": "grep -q fixed state.txt", "repo": r2.path().display().to_string(),
                "base": base2, "branch": "relay/a", "worktree": "",
                "stages": [{
                    "n": 1, "agent": "agy", "how": "finished", "exit": 0,
                    "files": 1, "tool_calls": 2, "changed_paths": "a.txt",
                    "agent_log": "stage1.agent.log", "accepted": false,
                }],
            }),
        );
        git(
            r2.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "relay/b",
                wt_b.to_str().unwrap(),
                "relay/a",
            ],
        );
        write_run_json(
            logs2.path(),
            "relay-b",
            &json!({
                "id": "relay-b", "resumed_from": "relay-a", "started": 1_001,
                "finished": false, "interrupted": true,
                "task": "make state.txt say fixed", "chain": ["claude"],
                "accept": "grep -q fixed state.txt", "repo": r2.path().display().to_string(),
                "base": base2, "branch": "relay/b", "worktree": wt_b.display().to_string(),
                "stages": [{
                    "n": 1, "agent": "claude", "how": "stopped (SIGTERM)", "exit": null,
                    "files": 0, "tool_calls": 0, "interrupted": true, "accepted": false,
                }],
            }),
        );
        // Clean worktree: skips `claude` and hands `agy`'s report to `cursor-agent`.
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "printf '%s' \"$2\" > '{}/clean.txt'; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let mut req_clean = resume_req("relay-b", r2.path(), logs2.path());
        req_clean.chain = Some(vec!["cursor-agent".into()]);
        let mut out = Vec::new();
        assert_eq!(
            run_resume_inner(
                &mut out,
                bin.path().as_os_str(),
                &req_clean,
                &StopFlag::new(),
                &fast_clock(),
            ),
            0
        );
        let clean_prompt = std::fs::read_to_string(rec.path().join("clean.txt")).unwrap();
        assert!(
            clean_prompt.contains("The previous agent (agy) worked on it first"),
            "{clean_prompt}"
        );
        assert!(clean_prompt.contains("agy-worked-report"), "{clean_prompt}");
        assert!(!clean_prompt.contains("(claude)"), "{clean_prompt}");

        // Dirty worktree: carried-over edits belong to `claude`, so `claude` stays previous.
        // The accepted run from above would refuse another one from `relay-b`.
        for entry in std::fs::read_dir(logs2.path()).unwrap().flatten() {
            if entry.file_name() != "relay-a" && entry.file_name() != "relay-b" {
                let _ = std::fs::remove_dir_all(entry.path());
                let _ = std::fs::remove_file(entry.path());
            }
        }
        std::fs::write(wt_b.join("wip.txt"), "uncommitted\n").unwrap();
        script(
            bin.path(),
            "cursor-agent",
            &format!(
                "printf '%s' \"$2\" > '{}/dirty.txt'; echo fixed > state.txt",
                rec.path().display()
            ),
        );
        let mut req_dirty = resume_req("relay-b", r2.path(), logs2.path());
        req_dirty.chain = Some(vec!["cursor-agent".into()]);
        let mut out = Vec::new();
        assert_eq!(
            run_resume_inner(
                &mut out,
                bin.path().as_os_str(),
                &req_dirty,
                &StopFlag::new(),
                &fast_clock(),
            ),
            0
        );
        let dirty_prompt = std::fs::read_to_string(rec.path().join("dirty.txt")).unwrap();
        assert!(
            dirty_prompt.contains("The previous agent (claude) worked on it first"),
            "{dirty_prompt}"
        );
        assert!(
            !dirty_prompt.contains("agy-worked-report"),
            "{dirty_prompt}"
        );
    }
}
