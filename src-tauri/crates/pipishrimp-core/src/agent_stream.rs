//! Live events from another coding agent's stdout.
//!
//! `cursor-agent` and `grok` (`streaming-json`), `agy` (`stream-json`), Claude Code (`stream-json`)
//! and Codex (`--json`) each print one JSON object per line, in their own shape. [`parse_line`] turns
//! one line into the events it contains. [`StreamState`] folds those into what the relay needs
//! while the agent is still running: whether the stream is one we understand, whether a tool is
//! in flight, and the text to keep if the agent stops.

use std::collections::{HashSet, VecDeque};

use serde_json::Value;

use crate::external::LINE_CAP;

/// Assistant text kept in [`StreamState`]. The end is what a stalled agent was saying.
const TEXT_CAP: usize = 200_000;
/// `last_action` is one short status line.
const ACTION_CAP: usize = 120;
/// A single tool detail, model name or id. Longer than a status line, still bounded.
const DETAIL_CAP: usize = 2_000;
const NAME_CAP: usize = 80;
const ID_CAP: usize = 200;
const MODEL_CAP: usize = 200;
/// Retry notes are not the answer. Keep a bounded tail of them.
const RETRY_CAP: usize = 8_000;
/// Most tool ids kept in `seen`. Oldest are dropped past this.
const SEEN_CAP: usize = 10_000;
/// Most open tools tracked at once. Oldest are dropped past this.
const OPEN_CAP: usize = 1_000;

/// First match wins. Shell and edit lines carry many other fields (`description`, `streamContent`,
/// sandbox policy); those are not the action.
const DETAIL_KEYS: &[&str] = &[
    "command",
    "CommandLine",
    "file_path",
    "path",
    "Path",
    "pattern",
    "plan",
];

#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    Started {
        model: Option<String>,
    },
    ToolStarted {
        id: String,
        name: String,
        detail: String,
    },
    ToolFinished {
        id: String,
    },
    Text(String),
    Retry(String),
    /// The provider refused the request: the plan's usage is used up.
    UsageLimit(String),
    Finished {
        ok: bool,
        text: String,
    },
    Other,
}

/// [`StreamState::usage_limit_model`] for a model's own limit that names no family: it covers
/// the exact model that was running.
pub const ITS_OWN_MODEL: &str = "its-own";

/// The events in one output line; empty when the line is not a JSON object.
///
/// A recognised line that carries nothing to report (the user prompt, thinking) is also empty.
/// An object that is not one of the known event shapes, a `system` line other than `init`, and
/// an allowed rate-limit report are [`AgentEvent::Other`].
pub fn parse_line(line: &str) -> Vec<AgentEvent> {
    match classify(line) {
        Parsed::NotObject => Vec::new(),
        Parsed::Unknown => vec![AgentEvent::Other],
        Parsed::Known(events) => events
            .into_iter()
            .filter_map(|event| match event {
                StreamEvent::Public(event) => Some(event),
                StreamEvent::Subagent(event) => Some(event),
                StreamEvent::UsageLimit { message, .. } => Some(AgentEvent::UsageLimit(message)),
                StreamEvent::RateLimitAllowed => Some(AgentEvent::Other),
                StreamEvent::AgyIdlessFinished { .. } => {
                    Some(AgentEvent::ToolFinished { id: String::new() })
                }
                StreamEvent::Finished { ok, text, .. } => Some(AgentEvent::Finished { ok, text }),
                StreamEvent::AgySilentError => None,
                StreamEvent::Background { .. }
                | StreamEvent::ApiRetry(_)
                | StreamEvent::ShellEnded { .. }
                | StreamEvent::ShellsAborted => Some(AgentEvent::Other),
                StreamEvent::ShellBackgrounded { .. } | StreamEvent::NewRound => None,
                StreamEvent::CodexMessage(text) => Some(AgentEvent::Text(text)),
                StreamEvent::TurnCompleted => Some(AgentEvent::Finished {
                    ok: true,
                    text: String::new(),
                }),
            })
            .collect(),
    }
}

#[derive(Debug, Default)]
pub struct StreamState {
    saw_events: bool,
    tool_calls: usize,
    /// Started and not yet finished, oldest first. The last one is what `last_action` shows
    /// while something is still running.
    open: Vec<OpenTool>,
    /// Ids already counted. A repeated done-without-active line must not count again.
    /// A start with no id is not recorded: there is nothing to tell it from the next one.
    seen: HashSet<String>,
    /// Insertion order for `seen` so the oldest ids can be evicted past [`SEEN_CAP`].
    seen_order: VecDeque<String>,
    /// Internal ids handed to starts that carried no id. They must not share `""`.
    idless_seq: u64,
    last_action: Option<String>,
    assistant: String,
    /// Character count of `assistant` so `add_text` trims only past twice [`TEXT_CAP`].
    assistant_chars: usize,
    retries: String,
    /// Last retry/error message from the agent's own stream, kept apart from assistant text.
    last_retry: Option<String>,
    /// Bumped whenever `last_retry` is replaced (not when cleared or kept over a generic error).
    retry_seq: u64,
    /// Bumped on main-agent progress or allowed rate-limit recovery.
    progress_seq: u64,
    usage_limit: Option<String>,
    /// Unix seconds when the stream reported the rejected limit resets.
    usage_limit_resets_at: Option<i64>,
    /// The model family the rejected limit covers, when it is not the whole plan.
    usage_limit_model: Option<&'static str>,
    /// The result texts of the rounds before the current one, oldest first.
    earlier: String,
    /// The model the agent last said it runs.
    model: Option<String>,
    /// The main agent's last step was text, not a tool call or its end.
    text_last: bool,
    /// The descriptions of the background tasks, when every one is a command.
    background_commands: Option<String>,
    /// `3/10` after an `api_retry` event with nothing newer.
    api_retry: Option<String>,
    /// The worktree's own paths, longest first; taken out of action lines.
    roots: Vec<String>,
    /// Set by the result event. `ok` is the verdict; the string is the result text.
    result: Option<(bool, String)>,
    /// Explicit error field (or non-agy error result text) for a failed result.
    result_error_text: Option<String>,
    /// The status line for the background tasks still running; `None` when there are none.
    background: Option<String>,
    /// agy reported an error without text, and no tool call or answer has come since.
    silent_error: bool,
    /// The last `agent_message` text seen in a Codex run, used as the `turn.completed` result.
    codex_last_message: Option<String>,
    /// Inside a `{` line too long to arrive whole.
    oversized: bool,
    /// The last line pushed was a piece of such a line.
    raw_piece: bool,
}

#[derive(Debug)]
struct OpenTool {
    id: String,
    /// The event had no id. A finish with no id closes the newest of these.
    idless: bool,
    action: String,
    /// Set when the call is a shell that was moved to the background and is still running.
    shell: Option<BackgroundShell>,
}

/// What a later line can name a background shell by. Empty strings were not given.
#[derive(Debug)]
struct BackgroundShell {
    shell_id: String,
    command: String,
    description: String,
}

impl StreamState {
    /// Feed one raw stdout line.
    pub fn push_line(&mut self, line: &str) {
        // A line past `LINE_CAP` arrives in pieces; all but the last are about that long (the
        // cut may step back 3 bytes to keep a character whole).
        let long = line.len() >= LINE_CAP - 3;
        self.raw_piece = self.oversized;
        if self.oversized {
            if !long {
                self.oversized = false;
                // Which tool the lost event ended cannot be known.
                self.open.clear();
            }
            return;
        }
        let parsed = classify(line);
        if long && matches!(parsed, Parsed::NotObject) && starts_object(line) {
            self.oversized = true;
            self.raw_piece = true;
        }
        if let Parsed::Known(events) = parsed {
            self.api_retry = None;
            // Known, even when this particular line has no event to apply (a user prompt).
            self.saw_events = true;
            for event in events {
                match event {
                    StreamEvent::Public(event) => self.apply(event, false),
                    StreamEvent::Subagent(event) => self.apply(event, true),
                    StreamEvent::UsageLimit {
                        message,
                        resets_at,
                        model,
                    } => {
                        self.push_retry_text(&message);
                        // A limit on the whole plan is not replaced by a later one for a model.
                        // Message, reset time and model belong together; the same limit said again
                        // without a reset time keeps the one it had.
                        let known = self.usage_limit.is_some();
                        if !known || model.is_none() || self.usage_limit_model.is_some() {
                            let again = known && self.usage_limit_model == model;
                            let had = self.usage_limit_resets_at.filter(|_| again);
                            self.usage_limit_model = model;
                            self.usage_limit = Some(message);
                            self.usage_limit_resets_at = resets_at.or(had);
                        }
                    }
                    StreamEvent::RateLimitAllowed => {
                        if self.result.is_none() {
                            self.clear_usage_limit();
                        }
                    }
                    StreamEvent::AgyIdlessFinished {
                        name,
                        detail,
                        subagent,
                    } => {
                        self.on_agy_idless_finished(name, detail, subagent);
                    }
                    StreamEvent::Finished {
                        ok,
                        text,
                        error_text,
                    } => self.on_finished(ok, text, error_text),
                    StreamEvent::Background {
                        names,
                        commands_only,
                    } => {
                        let names = names.map(|n| self.within(&n));
                        self.background = names.as_deref().map(|n| action_line("waiting for", n));
                        self.background_commands = names
                            .filter(|_| commands_only)
                            .map(|n| cut_start(&one_line(&n), ACTION_CAP));
                    }
                    StreamEvent::ApiRetry(retry) => self.api_retry = Some(retry),
                    StreamEvent::AgySilentError => self.silent_error = self.result.is_none(),
                    StreamEvent::ShellBackgrounded { id, shell } => {
                        self.on_shell_backgrounded(&id, shell)
                    }
                    StreamEvent::ShellEnded { task_id, title } => {
                        self.on_shell_ended(&task_id, &title)
                    }
                    StreamEvent::ShellsAborted => self.on_shells_aborted(),
                    // The agent went on after a result, so that was not its last one.
                    StreamEvent::NewRound => {
                        if let Some((_, text)) = self.result.take() {
                            self.keep_round(&text);
                        }
                        self.result_error_text = None;
                    }
                    StreamEvent::CodexMessage(text) => {
                        self.codex_last_message = Some(text.clone());
                        self.apply(AgentEvent::Text(text), false);
                    }
                    StreamEvent::TurnCompleted => {
                        let text = self.codex_last_message.take().unwrap_or_default();
                        self.on_finished(true, text, None);
                    }
                }
            }
        }
    }

    /// The last line pushed was a piece of an oversized `{` line, not text of its own.
    pub fn raw_piece(&self) -> bool {
        self.raw_piece
    }

    /// At least one line was a recognised event object.
    pub fn saw_events(&self) -> bool {
        self.saw_events
    }

    /// A started tool call has not finished. After the result event this is false.
    pub fn tool_running(&self) -> bool {
        !self.open.is_empty()
    }

    /// Claude Code has background tasks and will start another round when one ends.
    pub fn background_running(&self) -> bool {
        self.background.is_some()
    }

    /// The background commands a successful answer left running, when nothing else is open.
    pub fn commands_left_running(&self) -> Option<&str> {
        self.background_commands
            .as_deref()
            .filter(|_| self.finished() == Some(true) && !self.tool_running())
    }

    /// Only shells moved to the background are open: nobody is waiting for them.
    pub fn only_background_shells(&self) -> bool {
        !self.open.is_empty() && self.open.iter().all(|t| t.shell.is_some())
    }

    /// The main agent's last step was text: it was not in the middle of a tool call.
    pub fn ended_with_text(&self) -> bool {
        self.text_last && !self.open.iter().any(|t| t.shell.is_none())
    }

    /// What `relay-status` says instead of the last action, when that is not what goes on.
    pub fn doing(&self) -> Option<String> {
        if let Some(retry) = &self.api_retry {
            return Some(format!("waiting for the provider (retry {retry})"));
        }
        let last = self.last_action()?;
        let running = self
            .open
            .iter()
            .any(|t| t.shell.is_none() || t.action == last);
        let done =
            !running && !self.silent_error && self.result.is_none() && self.background.is_none();
        done.then(|| format!("thinking, last: {last}"))
    }

    /// Take `path`, the worktree, out of the action lines from here on.
    pub fn in_worktree(&mut self, path: &str) {
        let path = path.trim_end_matches('/');
        if !path.is_empty() {
            self.roots.push(path.to_string());
            // `/private/var/x` before `/var/x`, which it contains.
            self.roots.sort_by_key(|r| std::cmp::Reverse(r.len()));
        }
    }

    fn within(&self, detail: &str) -> String {
        let mut out = detail.to_string();
        for root in &self.roots {
            if out == *root {
                return ".".to_string();
            }
            out = out.replace(&format!("{root}/"), "");
        }
        if out.is_empty() && !detail.is_empty() {
            out.push('.');
        }
        out
    }

    /// Tool calls started so far.
    pub fn tool_calls(&self) -> usize {
        self.tool_calls
    }

    /// What the agent is doing, for example `shell: cargo test` or `edit: src/a.rs`.
    /// One line, at most 120 characters. Stays on the latest tool after it finishes,
    /// and moves back to an older tool when that one is the one still running.
    /// With no tool open, the background tasks being waited for come first.
    pub fn last_action(&self) -> Option<&str> {
        if self.silent_error {
            return Some("agy reported an error (no text)");
        }
        self.background
            .as_deref()
            .filter(|_| self.open.is_empty())
            .or(self.last_action.as_deref())
    }

    /// Last retry or error message emitted by the agent's own stream, kept apart from
    /// assistant text.
    pub fn last_retry(&self) -> Option<&str> {
        self.last_retry.as_deref()
    }

    /// Bumped whenever `last_retry` is replaced.
    pub fn retry_seq(&self) -> u64 {
        self.retry_seq
    }

    /// Bumped whenever the main agent makes progress or a rate-limit event allows continuing.
    pub fn main_progress(&self) -> u64 {
        self.progress_seq
    }

    /// Set when the stream itself said the usage limit was hit, not merely quoted such words.
    pub fn usage_limit(&self) -> Option<&str> {
        self.usage_limit.as_deref()
    }

    /// Unix seconds when the stream's rejected usage limit resets, if reported.
    pub fn usage_limit_resets_at(&self) -> Option<i64> {
        self.usage_limit_resets_at
    }

    /// `opus`, `sonnet` or [`ITS_OWN_MODEL`] when the rejected limit covers one model only.
    pub fn usage_limit_model(&self) -> Option<&'static str> {
        self.usage_limit_model
    }

    /// Error text of the result event when it reported an error (`ok == false`). For agy,
    /// returns only the `error` field so assistant prose in `response` is not misread as a limit.
    pub fn error_result_text(&self) -> Option<&str> {
        match &self.result {
            Some((false, _)) => self.result_error_text.as_deref(),
            _ => None,
        }
    }

    /// `Some(ok)` after a result event, until a new round starts.
    pub fn finished(&self) -> Option<bool> {
        self.result.as_ref().map(|(ok, _)| *ok)
    }

    /// The model the agent last said it runs.
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    fn keep_round(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.earlier.is_empty() {
            self.earlier.push_str("\n\n");
        }
        self.earlier.push_str(text);
        trim_tail(&mut self.earlier, TEXT_CAP);
    }

    /// The result event's text when it is non-empty, after those of earlier rounds. An empty result is not an answer:
    /// the assistant text so far, plus retry messages, as when no result has arrived.
    pub fn final_text(&self) -> String {
        if let Some((_, text)) = &self.result {
            if !text.is_empty() {
                if self.earlier.is_empty() {
                    return text.clone();
                }
                return format!("{}\n\n{text}", self.earlier);
            }
        }
        let assistant = &self.assistant[tail_start(&self.assistant, TEXT_CAP)..];
        if self.retries.is_empty() {
            return assistant.to_string();
        }
        if assistant.is_empty() {
            return self.retries.clone();
        }
        let mut out = String::with_capacity(assistant.len() + 1 + self.retries.len());
        out.push_str(assistant);
        out.push('\n');
        out.push_str(&self.retries);
        out
    }

    fn apply(&mut self, event: AgentEvent, subagent: bool) {
        match event {
            AgentEvent::Started { model } => self.model = model.or(self.model.take()),
            AgentEvent::Other => {}
            AgentEvent::ToolStarted { id, name, detail } => {
                self.text_last &= subagent;
                self.on_tool_started(id, name, detail, subagent)
            }
            AgentEvent::ToolFinished { id } => {
                self.text_last &= subagent;
                self.on_tool_finished(&id)
            }
            AgentEvent::Text(text) => {
                // Main-agent text after a rejection means the agent went on.
                if !subagent && self.result.is_none() && !text.is_empty() {
                    self.clear_usage_limit();
                }
                if !text.is_empty() {
                    self.silent_error = false;
                    self.text_last |= !subagent;
                }
                self.add_text(&text)
            }
            AgentEvent::Retry(message) => {
                self.push_retry_text(&message);
                if self.result.is_none() && !message.is_empty() {
                    let next = cut_start(&message, DETAIL_CAP);
                    let keep_existing = self
                        .last_retry
                        .as_deref()
                        .is_some_and(|prev| usage_limit_line(prev).is_some())
                        && usage_limit_line(&next).is_none();
                    if !keep_existing {
                        self.last_retry = Some(next);
                        self.retry_seq = self.retry_seq.wrapping_add(1);
                    }
                }
            }
            AgentEvent::UsageLimit(message) => {
                self.push_retry_text(&message);
                self.usage_limit = Some(message);
            }
            AgentEvent::Finished { ok, text } => self.on_finished(ok, text, None),
        }
    }

    fn clear_usage_limit(&mut self) {
        self.last_retry = None;
        self.usage_limit = None;
        self.usage_limit_resets_at = None;
        self.usage_limit_model = None;
        self.progress_seq = self.progress_seq.wrapping_add(1);
    }

    fn record_seen(&mut self, id: String) -> bool {
        if !self.seen.insert(id.clone()) {
            return false;
        }
        self.seen_order.push_back(id);
        while self.seen_order.len() > SEEN_CAP {
            if let Some(oldest) = self.seen_order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        true
    }

    fn on_tool_started(&mut self, id: String, name: String, detail: String, subagent: bool) {
        // No id would make every such call the same tool, and `seen` would swallow the next one.
        let idless = id.is_empty();
        // The result already closed the run: a late start must not look still in flight.
        if self.result.is_some() {
            if idless || self.record_seen(id) {
                self.tool_calls += 1;
            }
            return;
        }
        let action = action_line(&name, &self.within(&detail));
        if !idless {
            if let Some(pos) = self.open.iter().position(|t| !t.idless && t.id == id) {
                self.open[pos].action.clone_from(&action);
                if pos + 1 == self.open.len() {
                    self.last_action = Some(action);
                }
                return;
            }
            // Already counted and already finished: a second copy of the same done line.
            if !self.record_seen(id.clone()) {
                return;
            }
        }
        if !subagent {
            // A new tool call of the main agent means it went on past the rejection.
            self.clear_usage_limit();
        }
        self.tool_calls += 1;
        self.silent_error = false;
        let id = if idless {
            self.idless_seq = self.idless_seq.saturating_add(1);
            format!("\u{0}{}", self.idless_seq)
        } else {
            id
        };
        if self.open.len() >= OPEN_CAP {
            let drop = self.open.len() - OPEN_CAP + 1;
            self.open.drain(..drop);
        }
        self.open.push(OpenTool {
            id,
            idless,
            action: action.clone(),
            shell: None,
        });
        self.last_action = Some(action);
    }

    fn on_agy_idless_finished(&mut self, name: String, detail: String, subagent: bool) {
        if self.result.is_some() {
            return;
        }
        if let Some(pos) = self.open.iter().rposition(|t| t.idless) {
            let newest = pos + 1 == self.open.len();
            self.open.remove(pos);
            if newest {
                if let Some(next) = self.open.last().map(|current| current.action.clone()) {
                    self.last_action = Some(next);
                }
            }
            return;
        }
        if !subagent {
            self.clear_usage_limit();
        }
        self.tool_calls += 1;
        self.silent_error = false;
        if self.open.is_empty() {
            self.last_action = Some(action_line(&name, &self.within(&detail)));
        }
    }

    fn on_tool_finished(&mut self, id: &str) {
        if self.result.is_some() {
            return;
        }
        // No id closes the newest id-less tool still open, and nothing when there is none.
        // A real id must not match one of those internal ids.
        let pos = if id.is_empty() {
            self.open.iter().rposition(|t| t.idless)
        } else {
            self.open.iter().position(|t| !t.idless && t.id == id)
        };
        // Finished twice, or finished without a start: nothing to close.
        let Some(pos) = pos else {
            return;
        };
        let newest = pos + 1 == self.open.len();
        let ended = self.open.remove(pos);
        let shell = ended.shell.is_some();
        // The tool we were showing just finished. Point at one that is still running.
        // When nothing is left, keep the action of the tool that just ended. A newer action is
        // not given up for a command in the background.
        if newest && (!shell || self.last_action.as_ref() == Some(&ended.action)) {
            let next = self
                .open
                .iter()
                .rev()
                .find(|t| shell || t.shell.is_none())
                .map(|current| current.action.clone());
            if let Some(next) = next {
                self.last_action = Some(next);
            }
        }
    }

    fn on_shell_backgrounded(&mut self, id: &str, shell: BackgroundShell) {
        if let Some(tool) = self.open.iter_mut().find(|t| !t.idless && t.id == id) {
            tool.shell = Some(shell);
        }
    }

    /// Close the background shell a notification is about. The title counts only for a shell
    /// that gave no id: notifications about other tasks may carry the same words.
    fn on_shell_ended(&mut self, task_id: &str, title: &str) {
        let by_id = self.open.iter().find(|t| {
            t.shell
                .as_ref()
                .is_some_and(|s| !task_id.is_empty() && s.shell_id == task_id)
        });
        let ended = by_id.or_else(|| {
            self.open.iter().find(|t| {
                t.shell.as_ref().is_some_and(|s| {
                    s.shell_id.is_empty()
                        && !title.is_empty()
                        && (s.command == title || s.description == title)
                })
            })
        });
        if let Some(id) = ended.map(|t| t.id.clone()) {
            self.on_tool_finished(&id);
        }
    }

    fn on_shells_aborted(&mut self) {
        let ids: Vec<String> = self
            .open
            .iter()
            .filter(|t| t.shell.is_some())
            .map(|t| t.id.clone())
            .collect();
        for id in ids {
            self.on_tool_finished(&id);
        }
    }

    fn add_text(&mut self, text: &str) {
        if self.result.is_some() || text.is_empty() {
            return;
        }
        self.assistant.push_str(text);
        self.assistant_chars = self.assistant_chars.saturating_add(text.chars().count());
        // Trim only past twice the cap so small deltas do not shift the whole buffer each time.
        if self.assistant_chars > TEXT_CAP.saturating_mul(2) {
            trim_tail(&mut self.assistant, TEXT_CAP);
            self.assistant_chars = TEXT_CAP;
        }
    }

    fn push_retry_text(&mut self, message: &str) {
        if self.result.is_some() || message.is_empty() {
            return;
        }
        let message = cut_start(message, DETAIL_CAP);
        if !self.retries.is_empty() {
            self.retries.push('\n');
        }
        self.retries.push_str(&message);
        trim_tail(&mut self.retries, RETRY_CAP);
    }

    fn on_finished(&mut self, ok: bool, mut text: String, error_text: Option<String>) {
        self.silent_error = false;
        // A tool that never printed its completion is not still running once the agent is done.
        self.open.clear();
        trim_tail(&mut text, TEXT_CAP);
        self.result_error_text = if ok {
            None
        } else {
            error_text.filter(|s| !s.is_empty()).map(|mut s| {
                trim_tail(&mut s, TEXT_CAP);
                s
            })
        };
        self.result = Some((ok, text));
    }
}

enum StreamEvent {
    Public(AgentEvent),
    /// Event from a subagent: counts as activity, but must not clear the main agent's limit.
    Subagent(AgentEvent),
    /// A rejected usage-limit event, keeping `resetsAt` as a timestamp instead of only text.
    UsageLimit {
        message: String,
        resets_at: Option<i64>,
        model: Option<&'static str>,
    },
    /// An agy `error_message` step without any text.
    AgySilentError,
    /// A non-rejected (or overage) `rate_limit_event`: clears a previous rejection.
    RateLimitAllowed,
    /// An agy tool/subagent finish without `step_index`: closes the newest open id-less tool,
    /// or counts one call and leaves nothing open when none is open.
    AgyIdlessFinished {
        name: String,
        detail: String,
        subagent: bool,
    },
    /// A result event whose explicit error field is kept separate from assistant prose.
    Finished {
        ok: bool,
        text: String,
        error_text: Option<String>,
    },
    /// The complete list of background tasks: their descriptions, `None` when there are none.
    Background {
        names: Option<String>,
        /// Every one of them is a command, not a sub-agent.
        commands_only: bool,
    },
    /// Claude Code is trying a failed request again: `3/10`.
    ApiRetry(String),
    /// cursor-agent moved a running shell to the background; the call `id` stays open.
    ShellBackgrounded {
        id: String,
        shell: BackgroundShell,
    },
    /// A `task_notification`: the end of a background shell, or news about some other task.
    ShellEnded {
        task_id: String,
        title: String,
    },
    /// cursor-agent stopped waiting and aborted every shell left in the background.
    ShellsAborted,
    /// The start of a turn of the main agent.
    NewRound,
    /// A completed Codex `agent_message` item (kept as the `turn.completed` result text).
    CodexMessage(String),
    /// Codex `turn.completed`: succeeds with the last `agent_message` of the run.
    TurnCompleted,
}

enum Parsed {
    NotObject,
    Unknown,
    Known(Vec<StreamEvent>),
}

fn public_events(events: Vec<AgentEvent>) -> Parsed {
    Parsed::Known(events.into_iter().map(StreamEvent::Public).collect())
}

/// The line starts like a JSON object, whether or not it parses as one.
pub fn starts_object(line: &str) -> bool {
    line.trim().trim_start_matches('\u{feff}').starts_with('{')
}

/// Parse one line. Node writes half an emoji as a lone `\ud83d` escape when it cuts a tool's
/// output, which serde_json rejects, so an object is tried again with those replaced.
fn json_value(line: &str) -> Option<Value> {
    serde_json::from_str(line).ok().or_else(|| {
        line.starts_with('{')
            .then(|| serde_json::from_str(&replace_lone_surrogates(line)).ok())
            .flatten()
    })
}

fn replace_lone_surrogates(line: &str) -> String {
    let unit = |at: usize| {
        let hex = line.get(at..at + 6)?.strip_prefix("\\u")?;
        u16::from_str_radix(hex, 16).ok()
    };
    let mut out = String::with_capacity(line.len());
    let (mut copied, mut at) = (0, 0);
    while let Some(found) = line.get(at..).and_then(|rest| rest.find('\\')) {
        at += found;
        match unit(at) {
            Some(0xD800..=0xDBFF) if matches!(unit(at + 6), Some(0xDC00..=0xDFFF)) => at += 12,
            Some(0xD800..=0xDFFF) => {
                out.push_str(&line[copied..at]);
                out.push_str("\\ufffd");
                at += 6;
                copied = at;
            }
            // Past the escaped character too, so the second half of `\\` starts nothing.
            _ => at += 2,
        }
    }
    out.push_str(&line[copied..]);
    out
}

fn classify(line: &str) -> Parsed {
    let line = line.trim().trim_start_matches('\u{feff}');
    if line.is_empty() {
        return Parsed::NotObject;
    }
    let Some(value) = json_value(line) else {
        return Parsed::NotObject;
    };
    let Some(obj) = value.as_object() else {
        return Parsed::NotObject;
    };
    if let Some(parsed) = obj
        .get("event")
        .and_then(Value::as_str)
        .and_then(|event| classify_agy(event, &value))
    {
        return parsed;
    }
    if let Some(parsed) = obj
        .get("type")
        .and_then(Value::as_str)
        .and_then(|typ| classify_type(typ, &value))
    {
        return parsed;
    }
    // Not one of the stream shapes, but the object carries an error of its own.
    if let Some(text) = object_error_message(&value) {
        return public_events(vec![AgentEvent::Retry(text)]);
    }
    Parsed::Unknown
}

fn classify_agy(event: &str, value: &Value) -> Option<Parsed> {
    let parsed = match event {
        "init" => public_events(vec![AgentEvent::Started {
            model: model_of(value.get("model")).or_else(|| model_of(value.pointer("/init/model"))),
        }]),
        "step_update" => Parsed::Known(step_events(value)),
        "result" => Parsed::Known(vec![agy_result(value)]),
        // Some builds put the delta on the event itself rather than on a step.
        "agent_response" => public_events(text_delta(value)),
        _ => return None,
    };
    Some(parsed)
}

fn classify_type(typ: &str, value: &Value) -> Option<Parsed> {
    let parsed = match typ {
        "system" => match value.get("subtype").and_then(Value::as_str) {
            Some("init") => Parsed::Known(vec![
                StreamEvent::NewRound,
                StreamEvent::Public(AgentEvent::Started {
                    model: model_of(value.get("model")),
                }),
            ]),
            Some("background_tasks_changed") => Parsed::Known(vec![background_tasks(value)]),
            Some("api_retry") => Parsed::Known(vec![match value.get("attempt") {
                Some(attempt) => {
                    let mut retry = id_str(Some(attempt));
                    let max = id_str(value.get("max_retries"));
                    if !max.is_empty() {
                        retry = format!("{retry}/{max}");
                    }
                    StreamEvent::ApiRetry(retry)
                }
                None => StreamEvent::Public(AgentEvent::Other),
            }]),
            Some("task_notification") => Parsed::Known(vec![StreamEvent::ShellEnded {
                task_id: id_str(value.get("task_id")),
                title: shell_text(value.get("title")),
            }]),
            Some("background_shell_timeout") => Parsed::Known(vec![StreamEvent::ShellsAborted]),
            _ => public_events(vec![AgentEvent::Other]),
        },
        "rate_limit_event" => Parsed::Known(vec![rate_limit(value)]),
        "user" => {
            let subagent = from_subagent(value);
            let events = content_events(value, false).into_iter().map(|event| {
                if subagent {
                    StreamEvent::Subagent(event)
                } else {
                    StreamEvent::Public(event)
                }
            });
            Parsed::Known(events.collect())
        }
        "assistant" => {
            let subagent = from_subagent(value);
            let new_round = (!subagent).then_some(StreamEvent::NewRound);
            // Claude Code words its own API errors as an assistant message of this model; that
            // is not the agent going on, so it must not clear a limit.
            let notice =
                value.pointer("/message/model").and_then(Value::as_str) == Some("<synthetic>");
            let events = content_events(value, true).into_iter().map(|event| {
                if subagent || notice {
                    StreamEvent::Subagent(event)
                } else {
                    StreamEvent::Public(event)
                }
            });
            Parsed::Known(new_round.into_iter().chain(events).collect())
        }
        "thinking" => public_events(vec![]),
        "error" => public_events(vec![AgentEvent::Retry(
            agent_error_text(value).unwrap_or_default(),
        )]),
        "tool_call" => match backgrounded_shell(value) {
            Some(event) => Parsed::Known(vec![event]),
            None => {
                let events = tool_call_events(value).into_iter().map(StreamEvent::Public);
                Parsed::Known(events.chain(awaited_shell(value)).collect())
            }
        },
        "retry" => public_events(vec![AgentEvent::Retry(retry_message(value))]),
        "result" => {
            let ok = !is_error(value)
                && value
                    .get("subtype")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s == "success");
            let mut text = value.get("result").map(value_text).unwrap_or_default();
            // claude and grok put the reasons of an error without a `result` in `errors`.
            if !ok && text.is_empty() {
                if let Some(errors) = value.get("errors").and_then(Value::as_array) {
                    let reasons: Vec<String> = errors
                        .iter()
                        .map(error_text)
                        .filter(|s| !s.is_empty())
                        .collect();
                    text = reasons.join("\n");
                }
            }
            let error_text = (!ok && !text.is_empty()).then(|| text.clone());
            Parsed::Known(vec![StreamEvent::Finished {
                ok,
                text,
                error_text,
            }])
        }
        "thread.started" => public_events(vec![AgentEvent::Started {
            model: model_of(value.get("model")),
        }]),
        "turn.started" => public_events(vec![]),
        "turn.completed" => Parsed::Known(vec![StreamEvent::TurnCompleted]),
        "turn.failed" => {
            let raw = value
                .get("error")
                .map(error_text)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    value
                        .get("message")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .unwrap_or_default();
            let text = unwrap_error_json(&raw);
            let error_text = (!text.is_empty()).then(|| text.clone());
            Parsed::Known(vec![StreamEvent::Finished {
                ok: false,
                text,
                error_text,
            }])
        }
        "item.started" => Parsed::Known(codex_item_events(true, value)),
        "item.completed" => Parsed::Known(codex_item_events(false, value)),
        _ => return None,
    };
    Some(parsed)
}

/// Claude Code reports its limits on every run; only `rejected` means it was refused.
fn rate_limit(value: &Value) -> StreamEvent {
    let Some(info) = value.get("rate_limit_info") else {
        return StreamEvent::Public(AgentEvent::Other);
    };
    let field = |key: &str| info.get(key);
    // With overage in use the run goes on although the plan's own limit is reached.
    if field("status").and_then(Value::as_str) != Some("rejected")
        || field("isUsingOverage").and_then(Value::as_bool) == Some(true)
    {
        return StreamEvent::RateLimitAllowed;
    }
    let mut text = "usage limit reached".to_string();
    let model = match field("rateLimitType").and_then(Value::as_str) {
        Some("seven_day_opus") => Some("opus"),
        Some("seven_day_sonnet") => Some("sonnet"),
        Some(kind) if kind.starts_with("seven_day_") => Some(ITS_OWN_MODEL),
        _ => None,
    };
    if let Some(kind) = field("rateLimitType").and_then(Value::as_str) {
        text.push_str(&format!(" ({})", cut_start(&one_line(kind), NAME_CAP)));
    }
    let resets_at = field("resetsAt")
        .and_then(Value::as_i64)
        .filter(|&secs| chrono::DateTime::from_timestamp(secs, 0).is_some());
    if let Some(at) = resets_at.and_then(|secs| chrono::DateTime::from_timestamp(secs, 0)) {
        text.push_str(&format!(", resets at {}", at.format("%Y-%m-%d %H:%M UTC")));
    }
    StreamEvent::UsageLimit {
        message: text,
        resets_at,
        model,
    }
}

fn step_events(value: &Value) -> Vec<StreamEvent> {
    let Some(step) = value.get("step_update") else {
        return Vec::new();
    };
    let step_type = step.get("step_type").and_then(Value::as_str).unwrap_or("");
    let mut events = Vec::new();
    if step_type == "agent_response" {
        events.extend(text_delta(step).into_iter().map(StreamEvent::Public));
    }
    // A subagent is work in flight, same as a tool. user_input and the other types are not.
    if step_type == "tool" || step_type == "subagent" {
        events.extend(agy_tool(step));
    }
    // An error step is the agent (`step_type` "error", state ERROR), not tool output.
    // The message has to be a retry, or the raw JSON is mistaken for what it said.
    // agy's server errors come as `error_message`, often with nothing to show.
    if step_type == "error" || step_type == "error_message" {
        match agent_error_text(step) {
            Some(text) => events.push(StreamEvent::Public(AgentEvent::Retry(text))),
            None if step_type == "error_message" => events.push(StreamEvent::AgySilentError),
            None => {}
        }
    }
    events
}

fn text_delta(value: &Value) -> Vec<AgentEvent> {
    match value.get("text_delta").and_then(Value::as_str) {
        Some(text) if !text.is_empty() => vec![AgentEvent::Text(text.to_string())],
        _ => Vec::new(),
    }
}

fn is_agy_final_state(state: &str) -> bool {
    state.eq_ignore_ascii_case("DONE")
        || state.eq_ignore_ascii_case("ERROR")
        || state.eq_ignore_ascii_case("FAILED")
        || state.eq_ignore_ascii_case("CANCELLED")
        || state.eq_ignore_ascii_case("INTERRUPTED")
}

/// `ACTIVE` starts a tool. Only known final states finish it; any other or missing state does
/// nothing. A final line with an id also emits a start so a tool that skipped `ACTIVE` still
/// counts once; [`StreamState`] collapses it when that id is already open.
fn agy_tool(step: &Value) -> Vec<StreamEvent> {
    let Some(state) = step.get("state").and_then(Value::as_str) else {
        return Vec::new();
    };
    let active = state.eq_ignore_ascii_case("ACTIVE");
    if !active && !is_agy_final_state(state) {
        return Vec::new();
    }
    let id = id_str(step.get("step_index"));
    let is_subagent = step.get("step_type").and_then(Value::as_str) == Some("subagent");
    let name = if is_subagent {
        "subagent"
    } else {
        step.get("tool_name")
            .and_then(Value::as_str)
            .or_else(|| step.pointer("/tool_info/name").and_then(Value::as_str))
            .unwrap_or("tool")
    };
    let name = normalize_name(name);
    let detail = step
        .pointer("/tool_info/parameters")
        .map(detail_of)
        .unwrap_or_default();
    let wrap = |event| {
        if is_subagent {
            StreamEvent::Subagent(event)
        } else {
            StreamEvent::Public(event)
        }
    };
    if active {
        return vec![wrap(AgentEvent::ToolStarted { id, name, detail })];
    }
    if id.is_empty() {
        return vec![StreamEvent::AgyIdlessFinished {
            name,
            detail,
            subagent: is_subagent,
        }];
    }
    vec![
        wrap(AgentEvent::ToolStarted {
            id: id.clone(),
            name,
            detail,
        }),
        wrap(AgentEvent::ToolFinished { id }),
    ]
}

fn agy_result(value: &Value) -> StreamEvent {
    let body = value
        .get("result")
        .filter(|v| v.is_object())
        .unwrap_or(value);
    let ok = body.get("status").and_then(Value::as_str) == Some("SUCCESS");
    let response = body.get("response").map(value_text).unwrap_or_default();
    let err = body.get("error").map(error_text).filter(|s| !s.is_empty());
    // For a failed result, `error` must win over assistant prose in `response`; prose is kept
    // only when there is no error field, and never passed as `error_text` for limit detection.
    let text = if !ok {
        err.clone().unwrap_or(response)
    } else if response.is_empty() {
        err.clone().unwrap_or_default()
    } else {
        response
    };
    let error_text = if ok { None } else { err };
    StreamEvent::Finished {
        ok,
        text,
        error_text,
    }
}

fn error_text(value: &Value) -> String {
    if let Some(msg) = value
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return msg.to_string();
    }
    value_text(value)
}

fn from_subagent(value: &Value) -> bool {
    value
        .get("parent_tool_use_id")
        .is_some_and(|id| !id.is_null())
}

fn background_tasks(value: &Value) -> StreamEvent {
    let tasks = value
        .get("tasks")
        .and_then(Value::as_array)
        .filter(|tasks| !tasks.is_empty());
    let names = tasks.map(|tasks| {
        let names: Vec<&str> = tasks
            .iter()
            .filter_map(|task| task.get("description").and_then(Value::as_str))
            .collect();
        names.join(", ")
    });
    let commands_only = tasks.is_some_and(|tasks| {
        tasks.iter().all(|task| {
            task.get("task_type")
                .and_then(Value::as_str)
                .is_none_or(|kind| kind == "local_bash")
        })
    });
    StreamEvent::Background {
        names,
        commands_only,
    }
}

/// cursor-agent's `await` came back with the background command finished.
fn awaited_shell(value: &Value) -> Option<StreamEvent> {
    if value.get("subtype").and_then(Value::as_str) != Some("completed") {
        return None;
    }
    let call = value.pointer("/tool_call/awaitToolCall")?;
    call.pointer("/result/success/complete")
        .filter(|v| !v.is_null() && v.as_bool() != Some(false))?;
    Some(StreamEvent::ShellEnded {
        task_id: id_str(call.pointer("/args/taskId")),
        title: String::new(),
    })
}

fn content_events(value: &Value, assistant: bool) -> Vec<AgentEvent> {
    // A sub-agent's words are not this agent's answer. Its tool calls still show as activity.
    let assistant = assistant && !from_subagent(value);
    let Some(content) = value.pointer("/message/content") else {
        return Vec::new();
    };
    match content {
        Value::String(text) if assistant && !text.is_empty() => {
            vec![AgentEvent::Text(text.clone())]
        }
        Value::Array(items) => items
            .iter()
            .filter_map(|item| content_item(item, assistant))
            .collect(),
        _ => Vec::new(),
    }
}

fn content_item(item: &Value, assistant: bool) -> Option<AgentEvent> {
    if let Some(text) = item.as_str() {
        if assistant && !text.is_empty() {
            return Some(AgentEvent::Text(text.to_string()));
        }
        return None;
    }
    match item.get("type").and_then(Value::as_str).unwrap_or("") {
        "text" if assistant => {
            let text = item.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() {
                None
            } else {
                Some(AgentEvent::Text(text.to_string()))
            }
        }
        "tool_use" => {
            let id = id_str(item.get("id"));
            let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
            let detail = item.get("input").map(detail_of).unwrap_or_default();
            Some(AgentEvent::ToolStarted {
                id,
                name: normalize_name(name),
                detail,
            })
        }
        "tool_result" => {
            let id = if item.get("tool_use_id").is_some() {
                id_str(item.get("tool_use_id"))
            } else {
                id_str(item.get("id"))
            };
            Some(AgentEvent::ToolFinished { id })
        }
        _ => None,
    }
}

fn tool_call_events(value: &Value) -> Vec<AgentEvent> {
    let id = call_id_of(value);
    match value.get("subtype").and_then(Value::as_str) {
        Some("started") => {
            let (name, detail) = value
                .get("tool_call")
                .map(tool_name_and_detail)
                .unwrap_or_else(|| ("tool".into(), String::new()));
            vec![AgentEvent::ToolStarted { id, name, detail }]
        }
        Some("completed") => vec![AgentEvent::ToolFinished { id }],
        _ => Vec::new(),
    }
}

/// Moving a shell to the background reports `completed` at once, with `result.isBackground`.
/// The command is still running.
fn backgrounded_shell(value: &Value) -> Option<StreamEvent> {
    if value.get("subtype").and_then(Value::as_str) != Some("completed") {
        return None;
    }
    let call = value.pointer("/tool_call/shellToolCall")?;
    let result = call.get("result")?;
    if result.get("isBackground").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let shell_id = [Some(result), result.get("success")]
        .into_iter()
        .flatten()
        .flat_map(|at| [at.get("shellId"), at.get("backgroundShellId")])
        .map(id_str)
        .find(|id| !id.is_empty())
        .unwrap_or_default();
    Some(StreamEvent::ShellBackgrounded {
        id: call_id_of(value),
        shell: BackgroundShell {
            shell_id,
            command: shell_text(call.pointer("/args/command")),
            description: shell_text(call.pointer("/args/description")),
        },
    })
}

/// A command or title, bounded the same way on both sides so that they still compare.
fn shell_text(value: Option<&Value>) -> String {
    cut_start(
        value.and_then(Value::as_str).unwrap_or_default(),
        DETAIL_CAP,
    )
}

fn call_id_of(value: &Value) -> String {
    let id = id_str(value.get("call_id"));
    if !id.is_empty() {
        return id;
    }
    let id = id_str(value.pointer("/tool_call/toolCallId"));
    if !id.is_empty() {
        return id;
    }
    String::new()
}

/// `tool_call.function` (name + a JSON string of arguments) or `tool_call.<x>ToolCall`.
fn tool_name_and_detail(tool_call: &Value) -> (String, String) {
    let Some(obj) = tool_call.as_object() else {
        return ("tool".into(), String::new());
    };
    if let Some(func) = obj.get("function").and_then(Value::as_object) {
        let name = func.get("name").and_then(Value::as_str).unwrap_or("tool");
        let detail = func.get("arguments").map(detail_of).unwrap_or_default();
        return (normalize_name(name), detail);
    }
    for (key, val) in obj {
        let Some(name) = key.strip_suffix("ToolCall") else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let detail = val.get("args").map(detail_of).unwrap_or_default();
        return (normalize_name(name), detail);
    }
    ("tool".into(), String::new())
}

fn detail_of(value: &Value) -> String {
    match value {
        Value::Object(map) => first_detail(map),
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(map)) => first_detail(&map),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

fn first_detail(map: &serde_json::Map<String, Value>) -> String {
    for key in DETAIL_KEYS {
        if let Some(text) = map
            .get(*key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return cut_start(&one_line(text), DETAIL_CAP);
        }
    }
    String::new()
}

fn codex_item_events(started: bool, value: &Value) -> Vec<StreamEvent> {
    let Some(item) = value.get("item") else {
        return Vec::new();
    };
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
    match item_type {
        // Codex opens a `todo_list` item with the first plan and completes it only at turn end.
        "reasoning" | "todo_list" => Vec::new(),
        "agent_message" => {
            if started {
                return Vec::new();
            }
            match item.get("text").and_then(Value::as_str) {
                Some(text) if !text.is_empty() => vec![StreamEvent::CodexMessage(text.to_string())],
                _ => Vec::new(),
            }
        }
        "error" => {
            if started {
                return Vec::new();
            }
            agent_error_text(item)
                .into_iter()
                .map(|msg| StreamEvent::Public(AgentEvent::Retry(msg)))
                .collect()
        }
        _ => {
            let id = id_str(item.get("id"));
            let (name, detail) = codex_tool_name_and_detail(item_type, item);
            if started {
                return vec![StreamEvent::Public(AgentEvent::ToolStarted {
                    id,
                    name,
                    detail,
                })];
            }
            if id.is_empty() {
                return vec![StreamEvent::AgyIdlessFinished {
                    name,
                    detail,
                    subagent: false,
                }];
            }
            vec![
                StreamEvent::Public(AgentEvent::ToolStarted {
                    id: id.clone(),
                    name,
                    detail,
                }),
                StreamEvent::Public(AgentEvent::ToolFinished { id }),
            ]
        }
    }
}

fn codex_tool_name_and_detail(item_type: &str, item: &Value) -> (String, String) {
    match item_type {
        "command_execution" => {
            let command = item.get("command").and_then(Value::as_str).unwrap_or("");
            ("shell".to_string(), strip_shell_wrapper(command))
        }
        "file_change" => ("edit".to_string(), codex_file_change_detail(item)),
        "mcp_tool_call" => {
            let server = item
                .get("server")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let tool = item
                .get("tool")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let detail = match (server, tool) {
                (Some(s), Some(t)) => cut_start(&one_line(&format!("{s}.{t}")), DETAIL_CAP),
                (None, Some(t)) => cut_start(&one_line(t), DETAIL_CAP),
                _ => item.as_object().map(first_detail).unwrap_or_default(),
            };
            ("mcp_tool_call".to_string(), detail)
        }
        "web_search" => {
            let detail = item
                .get("query")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|q| cut_start(&one_line(q), DETAIL_CAP))
                .unwrap_or_else(|| item.as_object().map(first_detail).unwrap_or_default());
            ("web_search".to_string(), detail)
        }
        _ => {
            let detail = item.as_object().map(first_detail).unwrap_or_default();
            (normalize_name(item_type), detail)
        }
    }
}

fn codex_file_change_detail(item: &Value) -> String {
    let Some(changes) = item.get("changes").and_then(Value::as_array) else {
        return String::new();
    };
    let paths: Vec<&str> = changes
        .iter()
        .filter_map(|c| c.get("path").and_then(Value::as_str))
        .filter(|p| !p.is_empty())
        .collect();
    let Some((first, rest)) = paths.split_first() else {
        return String::new();
    };
    let detail = if rest.is_empty() {
        (*first).to_string()
    } else {
        format!("{first} +{} more", rest.len())
    };
    cut_start(&one_line(&detail), DETAIL_CAP)
}

/// Remove a `/bin/bash -lc` or `/bin/zsh -lc` wrapper and undo simple shell quoting;
/// otherwise keep `command` as it is.
fn strip_shell_wrapper(command: &str) -> String {
    let trimmed = command.trim();
    let Some(arg) = trimmed
        .strip_prefix("/bin/bash -lc ")
        .or_else(|| trimmed.strip_prefix("/bin/zsh -lc "))
    else {
        return cut_start(&one_line(command), DETAIL_CAP);
    };
    let unwrapped = if arg.starts_with('\'') {
        unquote_single(arg)
    } else if arg.starts_with('"') {
        unquote_double_simple(arg)
    } else {
        Some(arg.to_string())
    };
    let shown = unwrapped.unwrap_or_else(|| command.to_string());
    cut_start(&one_line(&shown), DETAIL_CAP)
}

/// Undo a single-quoted shell argument, allowing POSIX `'\''` (and trailing `\'`) for `'`.
fn unquote_single(arg: &str) -> Option<String> {
    let mut rest = arg.strip_prefix('\'')?;
    let mut out = String::new();
    loop {
        let close = rest.find('\'')?;
        out.push_str(&rest[..close]);
        rest = &rest[close + 1..];
        if rest.is_empty() {
            return Some(out);
        }
        let after = rest.strip_prefix("\\'")?;
        out.push('\'');
        if after.is_empty() {
            return Some(out);
        }
        rest = after.strip_prefix('\'')?;
    }
}

/// Undo a simple double-quoted shell argument with no expansions (`$`, `` ` ``) and only
/// `\"` / `\\` escapes.
fn unquote_double_simple(arg: &str) -> Option<String> {
    let rest = arg.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return chars.next().is_none().then_some(out),
            '$' | '`' => return None,
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                _ => return None,
            },
            other => out.push(other),
        }
    }
    None
}

/// If `msg` is itself a JSON object carrying `error.message`, return only that message.
fn unwrap_error_json(msg: &str) -> String {
    let trimmed = msg.trim();
    if trimmed.starts_with('{') {
        if let Ok(inner) = serde_json::from_str::<Value>(trimmed) {
            if let Some(nested) = inner
                .pointer("/error/message")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return nested.to_string();
            }
        }
    }
    msg.to_string()
}

/// `type: error` with `message`, or `error` as a string, or `error.message`.
fn agent_error_text(value: &Value) -> Option<String> {
    if let Some(text) = value
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(cut_start(text, DETAIL_CAP));
    }
    let err = value.get("error")?;
    if let Some(text) = err.as_str().filter(|s| !s.is_empty()) {
        return Some(cut_start(text, DETAIL_CAP));
    }
    let text = err
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    Some(cut_start(text, DETAIL_CAP))
}

/// An object that is not a known event, with `error: { message }`.
fn object_error_message(value: &Value) -> Option<String> {
    let text = value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    Some(cut_start(text, DETAIL_CAP))
}

fn retry_message(value: &Value) -> String {
    fn pick(value: &Value) -> Option<String> {
        for key in ["message", "text", "error", "reason", "content"] {
            if let Some(text) = value
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Some(text.to_string());
            }
        }
        None
    }
    if let Some(text) = pick(value) {
        return cut_start(&text, DETAIL_CAP);
    }
    if let Some(retry) = value.get("retry") {
        if let Some(text) = retry.as_str().filter(|s| !s.is_empty()) {
            return cut_start(text, DETAIL_CAP);
        }
        if let Some(text) = pick(retry) {
            return cut_start(&text, DETAIL_CAP);
        }
    }
    if let Some(text) = value
        .get("subtype")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return cut_start(text, DETAIL_CAP);
    }
    "retry".to_string()
}

fn is_error(value: &Value) -> bool {
    value
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn model_of(value: Option<&Value>) -> Option<String> {
    let text = value.and_then(Value::as_str).filter(|s| !s.is_empty())?;
    Some(cut_start(text, MODEL_CAP))
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(bit) => bit.to_string(),
        Value::Null => String::new(),
        // An object here is a blob of tool output, not the answer. Don't copy it.
        _ => String::new(),
    }
}

fn id_str(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => cut_start(text, ID_CAP),
        Some(Value::Number(number)) => cut_start(&number.to_string(), ID_CAP),
        _ => String::new(),
    }
}

fn normalize_name(name: &str) -> String {
    if name.is_empty() {
        "tool".to_string()
    } else {
        cut_start(name, NAME_CAP)
    }
}

fn action_line(name: &str, detail: &str) -> String {
    let detail = one_line(detail);
    let raw = if detail.is_empty() {
        name.to_string()
    } else {
        format!("{name}: {detail}")
    };
    cut_start(&one_line(&raw), ACTION_CAP)
}

/// Control characters would be printed raw by `relay-status`: an ESC sequence can rewrite the
/// terminal. Every one (`char::is_control`, not only line breaks) becomes a space, so the words
/// stay apart instead of being joined.
fn one_line(text: &str) -> String {
    if !text.chars().any(char::is_control) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out
}

/// Keep the start. The cut is on a char boundary, so a multibyte character is kept whole or not at all.
fn cut_start(text: &str, max_chars: usize) -> String {
    if text.len() <= max_chars {
        return text.to_string();
    }
    let mut out = String::with_capacity(max_chars);
    for (n, c) in text.chars().enumerate() {
        if n == max_chars {
            break;
        }
        out.push(c);
    }
    out
}

/// Byte offset where the last `max_chars` characters begin (`0` when already within limit).
fn tail_start(text: &str, max_chars: usize) -> usize {
    if text.len() <= max_chars {
        return 0;
    }
    let count = text.chars().count();
    if count <= max_chars {
        return 0;
    }
    let drop = count - max_chars;
    text.char_indices()
        .nth(drop)
        .map(|(i, _)| i)
        .unwrap_or(text.len())
}

/// Keep the end. Used for assistant text: the latest words are the ones that matter.
fn trim_tail(text: &mut String, max_chars: usize) {
    let byte = tail_start(text, max_chars);
    if byte > 0 {
        text.drain(..byte);
    }
}

/// Phrases agents print when their plan or quota is used up.
const LIMIT_PHRASES: [&str; 11] = [
    "usage limit",
    "rate limit",
    "limit reached",
    "too many requests",
    "out of credits",
    "out of usage",
    "out of extra usage",
    "credit balance is too low",
    "resets at",
    "resets in",
    "upgrade your plan",
];

/// Words too ordinary on their own: the first counts only with one of the others on the line.
const LIMIT_PAIRS: [(&str, &[&str]); 3] = [
    ("quota", &["exceed", "reached", "exhausted"]),
    ("insufficient", &["credit", "quota", "balance", "funds"]),
    ("reached your", &["limit", "quota", "usage"]),
];

/// The first line of `text` that reads like a usage-limit message, cut to 160 characters.
pub fn usage_limit_line(text: &str) -> Option<String> {
    text.lines()
        .find(|l| {
            let low = l.to_lowercase();
            if low.contains("not your usage limit") {
                return false;
            }
            LIMIT_PHRASES.iter().any(|p| low.contains(p))
                || LIMIT_PAIRS
                    .iter()
                    .any(|(a, with)| low.contains(a) && with.iter().any(|b| low.contains(b)))
                || says_hit_limit(&low)
                || says_exhausted(&low)
                || says_429(&low)
                || says_payment_required(&low)
        })
        .map(|l| {
            let l = l.trim();
            // A line of a printed JSON error: only what it says.
            let said = ["message", "error", "detail"].iter().find_map(|key| {
                l.starts_with(&format!("\"{key}\":"))
                    .then(|| json_string_value(l, key))
                    .flatten()
            });
            match said {
                Some(said) => one_line(&said).trim().chars().take(160).collect(),
                None => l.chars().take(160).collect(),
            }
        })
}

/// The string after `"<key>":` on a line of a printed JSON error.
pub fn json_string_value(line: &str, key: &str) -> Option<String> {
    let rest = line.split_once(&format!("\"{key}\""))?.1.trim_start();
    serde_json::Deserializer::from_str(rest.strip_prefix(':')?)
        .into_iter::<String>()
        .next()?
        .ok()
}

/// HTTP 402 about what the plan has left.
fn says_payment_required(low: &str) -> bool {
    // The words alone also describe a billing feature; ask for the form an error takes.
    (["status 402", "error 402", "http 402"]
        .iter()
        .any(|form| low.contains(form))
        || (low.contains("payment required") && low.contains("error")))
        && ["usage", "balance", "credit"]
            .iter()
            .any(|what| low.contains(what))
}

/// Match phrases such as "You've hit your 5-hour limit · resets 9pm", "hit your org's monthly
/// spend limit", "hit the credit limit", or "hit your spending cap.", while ignoring ordinary
/// phrases like "hit your limit switch" or "hit the size limit of the buffer".
fn says_hit_limit(low: &str) -> bool {
    for prefix in ["hit your ", "hit the "] {
        let is_the = prefix == "hit the ";
        let mut from = 0;
        while let Some(rel) = low[from..].find(prefix) {
            let start = from + rel;
            from = start + prefix.len();
            if low[..start].ends_with(|c: char| c.is_ascii_alphanumeric()) {
                continue;
            }
            let mut rest = &low[from..];
            let mut tokens = 0;
            while tokens < 4 {
                let rest_trimmed = rest.trim_start();
                let tok_end = rest_trimmed
                    .find(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '\'' && c != '’')
                    .unwrap_or(rest_trimmed.len());
                let tok = &rest_trimmed[..tok_end];
                if tok.is_empty() {
                    break;
                }
                let tail = &rest_trimmed[tok_end..];
                if matches!(tok, "limit" | "quota" | "cap")
                    && (tok == "quota"
                        || tokens > 0
                        || (!is_the && tok == "limit" && ok_after_bare_limit(tail)))
                {
                    return true;
                }
                let tok_base = tok
                    .strip_suffix("'s")
                    .or_else(|| tok.strip_suffix("’s"))
                    .unwrap_or(tok);
                if !is_limit_qualifier(tok_base) {
                    break;
                }
                tokens += 1;
                rest = tail;
            }
        }
    }
    false
}

fn ok_after_bare_limit(tail: &str) -> bool {
    let tail_trimmed = tail.trim_start();
    let next_word = tail_trimmed
        .split(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or("");
    tail_trimmed.is_empty()
        || tail_trimmed.starts_with(|c: char| !c.is_ascii_alphanumeric())
        || matches!(
            next_word,
            "for"
                | "on"
                | "in"
                | "until"
                | "reset"
                | "resets"
                | "please"
                | "try"
                | "today"
                | "now"
                | "again"
        )
}

fn is_limit_qualifier(tok: &str) -> bool {
    if matches!(
        tok,
        "usage"
            | "rate"
            | "plan"
            | "session"
            | "daily"
            | "weekly"
            | "monthly"
            | "hourly"
            | "hour"
            | "hours"
            | "day"
            | "days"
            | "minute"
            | "minutes"
            | "spend"
            | "spending"
            | "token"
            | "tokens"
            | "request"
            | "requests"
            | "api"
            | "credit"
            | "credits"
            | "message"
            | "messages"
            | "prompt"
            | "prompts"
            | "free"
            | "opus"
            | "sonnet"
            | "org"
            | "organization"
            | "team"
            | "workspace"
            | "account"
            | "channel"
            | "extra"
    ) {
        return true;
    }
    if tok.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    for suffix in [
        "-hour", "-hours", "-hr", "-day", "-days", "-minute", "-min", "-week",
    ] {
        if let Some(num) = tok.strip_suffix(suffix) {
            if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

fn says_exhausted(low: &str) -> bool {
    const WHAT: [&str; 7] = [
        "usage", "quota", "balance", "credit", "credits", "resource", "limit",
    ];
    let mut words = low.split(|c: char| !c.is_ascii_alphanumeric());
    low.contains("resourceexhausted")
        || (words.any(|w| w == "exhausted")
            && low
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|w| WHAT.contains(&w)))
}

/// 429 as an HTTP status, not a line number.
fn says_429(low: &str) -> bool {
    let is_word = |c: char| c.is_ascii_alphanumeric();
    low.match_indices("429").any(|(at, _)| {
        let (before, after) = (&low[..at], &low[at + 3..]);
        // `app.rs:429` is a place in a file; `"code":429` is JSON.
        if before.ends_with(is_word)
            || after.starts_with(is_word)
            || (before.ends_with(':') && !before.ends_with("\":"))
        {
            return false;
        }
        let mut earlier = before.rsplit(|c| !is_word(c)).filter(|w| !w.is_empty());
        let previous = earlier.next().unwrap_or("");
        // `HTTP/1.1 429`
        let http_version = previous.bytes().all(|b| b.is_ascii_digit())
            && earlier.find(|w| !w.bytes().all(|b| b.is_ascii_digit())) == Some("http");
        let next = after.split(|c| !is_word(c)).find(|w| !w.is_empty());
        http_version
            || matches!(
                previous,
                "http" | "status" | "statuscode" | "error" | "code"
            )
            || matches!(next, Some("error" | "status"))
    })
}

/// A clock time up to this far in the past still counts as reached.
const RESET_GRACE_SECS: i64 = 15 * 60;

/// Unix timestamp for local wall-clock `(hour, min, 0)` at or up to 15 minutes before `now_secs`,
/// else the next future occurrence. Tries both occurrences on fall-back nights.
pub fn next_local_time_unix(now_secs: i64, hour: u32, min: u32) -> Option<i64> {
    use chrono::{DateTime, Local, LocalResult, TimeZone};
    let now_date = DateTime::from_timestamp(now_secs, 0)?
        .with_timezone(&Local)
        .date_naive();
    next_local_time_with(now_secs, now_date, hour, min, |ndt| {
        match Local.from_local_datetime(&ndt) {
            LocalResult::Single(dt) => LocalResult::Single(dt.timestamp()),
            LocalResult::Ambiguous(a, b) => LocalResult::Ambiguous(a.timestamp(), b.timestamp()),
            LocalResult::None => LocalResult::None,
        }
    })
}

fn next_local_time_with(
    now_secs: i64,
    now_date: chrono::NaiveDate,
    hour: u32,
    min: u32,
    resolve: impl Fn(chrono::NaiveDateTime) -> chrono::LocalResult<i64>,
) -> Option<i64> {
    use chrono::{LocalResult, NaiveTime};
    let time = NaiveTime::from_hms_opt(hour, min, 0)?;
    let earliest_ok = now_secs.saturating_sub(RESET_GRACE_SECS);
    // Start from yesterday in case `now` is just past midnight and the message names late last night.
    let mut date = now_date.pred_opt().unwrap_or(now_date);
    for _ in 0..4 {
        let candidates = match resolve(date.and_time(time)) {
            LocalResult::Single(ts) => [Some(ts), None],
            LocalResult::Ambiguous(first, second) => [Some(first), Some(second)],
            LocalResult::None => [None, None],
        };
        for ts in candidates.into_iter().flatten() {
            if ts >= earliest_ok {
                return Some(ts);
            }
        }
        date = date.succ_opt()?;
    }
    None
}

/// Unix timestamp for local wall-clock date and time `(year, month, day, hour, min, 0)`.
/// On a fall-back night picks the earlier occurrence; on a spring-forward gap returns `None`.
pub fn local_datetime_unix(year: i32, month: u32, day: u32, hour: u32, min: u32) -> Option<i64> {
    use chrono::{Local, LocalResult, NaiveDate, NaiveTime, TimeZone};
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    let time = NaiveTime::from_hms_opt(hour, min, 0)?;
    match Local.from_local_datetime(&date.and_time(time)) {
        LocalResult::Single(dt) => Some(dt.timestamp()),
        LocalResult::Ambiguous(first, _) => Some(first.timestamp()),
        LocalResult::None => None,
    }
}

/// Format unix seconds as local `HH:MM`.
pub fn format_local_hhmm(secs: i64) -> Option<String> {
    use chrono::{DateTime, Local};
    Some(
        DateTime::from_timestamp(secs, 0)?
            .with_timezone(&Local)
            .format("%H:%M")
            .to_string(),
    )
}

/// Format unix seconds as local `"Sat 12-26 09:01"` (always with the date).
pub fn format_local_datetime(secs: i64) -> Option<String> {
    use chrono::{DateTime, Local};
    Some(
        DateTime::from_timestamp(secs, 0)?
            .with_timezone(&Local)
            .format("%a %m-%d %H:%M")
            .to_string(),
    )
}

/// Format unix seconds as local `HH:MM` when on the same local day as `now_secs`,
/// otherwise `"Sat 12-26 09:01"`.
pub fn format_local_time(secs: i64, now_secs: i64) -> Option<String> {
    use chrono::{DateTime, Local};
    let dt = DateTime::from_timestamp(secs, 0)?.with_timezone(&Local);
    let now_dt = DateTime::from_timestamp(now_secs, 0)?.with_timezone(&Local);
    Some(if dt.date_naive() == now_dt.date_naive() {
        dt.format("%H:%M").to_string()
    } else {
        dt.format("%a %m-%d %H:%M").to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROK: &str = r#"{"type": "system", "subtype": "init", "apiKeySource": "login", "cwd": "/w", "session_id": "01a29c31-9a4c-71f3-9ea3-60c199aff47f", "model": "grok-4.7", "permissionMode": "default"}
{"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": "Create a file named hello.txt containing exactly the word hi, then run `sleep 2 && cat hello.txt`, then reply with the single word done."}]}, "session_id": "01a29c31-9a4c-71f3-9ea3-60c199aff47f"}
{"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "I'll create `hello.txt` with exactly `hi`, then run the command you specified."}]}, "session_id": "01a29c31-9a4c-71f3-9ea3-60c199aff47f", "timestamp_ms": 1797916831001}
{"type": "tool_call", "subtype": "started", "call_id": "call-03035c79-068b-4777-a59d-38c0b4b3e218-0", "tool_call": {"function": {"name": "write", "arguments": "{\"file_path\":\"/w/hello.txt\",\"content\":\"hi\"}"}, "startedAtMs": "1797916831002"}, "session_id": "01a29c31-9a4c-71f3-9ea3-60c199aff47f", "timestamp_ms": 1797916831002}
{"type": "tool_call", "subtype": "started", "call_id": "call-03035c79-068b-4777-a59d-38c0b4b3e218-1", "tool_call": {"shellToolCall": {"args": {"command": "sleep 2 && cat hello.txt", "description": "Sleep then print hello.txt"}}, "startedAtMs": "1797916831074"}, "session_id": "01a29c31-9a4c-71f3-9ea3-60c199aff47f", "timestamp_ms": 1797916831074}
{"type": "tool_call", "subtype": "completed", "call_id": "call-03035c79-068b-4777-a59d-38c0b4b3e218-0", "tool_call": {"function": {"name": "write", "arguments": "{\"file_path\":\"/w/hello.txt\",\"content\":\"hi\"}", "result": {"success": {"type": "SearchReplace", "EditsApplied": {"old_string": "", "new_string": "hi", "tool_output_for_prompt": "The file /w/hello.txt has been created.", "tool_output_for_prompt_concise": "The file /w/hello.txt has been created.", "absolute_path": "/w/hello.txt", "edits": {"details": [{"old_string": "", "old_line": 1, "new_string": "hi", "new_line": 1, "context_before": "", "context_after": "", "line_prefix": ""}]}}}}}, "startedAtMs": "1797916831002", "completedAtMs": "1797916831149"}, "session_id": "01a29c31-9a4c-71f3-9ea3-60c199aff47f", "timestamp_ms": 1797916831149}
{"type": "tool_call", "subtype": "completed", "call_id": "call-03035c79-068b-4777-a59d-38c0b4b3e218-1", "tool_call": {"shellToolCall": {"args": {"command": "sleep 2 && cat hello.txt", "description": "Sleep then print hello.txt"}, "result": {"success": {"command": "sleep 2 && cat hello.txt", "stdout": "hi", "outputTruncated": false, "outputTotalBytes": "2"}, "isBackground": false}}, "startedAtMs": "1797916831074", "completedAtMs": "1797916833292"}, "session_id": "01a29c31-9a4c-71f3-9ea3-60c199aff47f", "timestamp_ms": 1797916833292}
{"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "done"}]}, "session_id": "01a29c31-9a4c-71f3-9ea3-60c199aff47f"}
{"type": "result", "subtype": "success", "duration_ms": 7717, "duration_api_ms": 7717, "is_error": false, "result": "I'll create `hello.txt` with exactly `hi`, then run the command you specified.done", "session_id": "01a29c31-9a4c-71f3-9ea3-60c199aff47f", "request_id": "56e7e39a-42d6-4791-b218-ab98892764c4", "usage": {"inputTokens": 10123, "outputTokens": 158, "cacheReadTokens": 30080, "cacheWriteTokens": 0, "reasoningTokens": 73}}"#;

    const CURSOR: &str = r#"{"type": "system", "subtype": "init", "apiKeySource": "login", "cwd": "/w", "session_id": "4f5354f0-4a53-4158-a920-5349782aa8b6", "model": "DeepSeek V4.1 Flash 1017 High", "permissionMode": "default"}
{"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": "Create a file named hello.txt containing exactly the word hi, then run `sleep 2 && cat hello.txt`, then reply with the single word done."}]}, "session_id": "4f5354f0-4a53-4158-a920-5349782aa8b6"}
{"type": "tool_call", "subtype": "started", "call_id": "call-1125a8a0-c8bb-45df-816e-aee4c4dc00f6-call_000000FTaqINP2Qu", "tool_call": {"editToolCall": {"args": {"path": "/w/hello.txt", "streamContent": "hi"}}, "hookAdditionalContexts": [], "toolCallId": "call-1125a8a0-c8bb-45df-816e-aee4c4dc00f6-call_000000FTaqINP2Qu", "startedAtMs": "1797916833396"}, "model_call_id": "b1a0f1c3-3ea0-4465-b3ff-4f6550191fd5-0-l0jn", "session_id": "4f5354f0-4a53-4158-a920-5349782aa8b6", "timestamp_ms": 1797916833431}
{"type": "tool_call", "subtype": "completed", "call_id": "call-1125a8a0-c8bb-45df-816e-aee4c4dc00f6-call_000000FTaqINP2Qu", "tool_call": {"editToolCall": {"args": {"path": "/w/hello.txt", "streamContent": "hi"}, "result": {"success": {"path": "/w/hello.txt", "linesAdded": 1, "linesRemoved": 0, "diffString": "--- /dev/null\n+++ b//w/hello.txt\n@@ -1,0 +1 @@\n+hi", "afterFullFileContent": "hi", "message": "Wrote contents to /w/hello.txt"}}}, "hookAdditionalContexts": [], "toolCallId": "call-1125a8a0-c8bb-45df-816e-aee4c4dc00f6-call_000000FTaqINP2Qu", "startedAtMs": "1797916833396", "completedAtMs": "1797916833890"}, "model_call_id": "b1a0f1c3-3ea0-4465-b3ff-4f6550191fd5-0-l0jn", "session_id": "4f5354f0-4a53-4158-a920-5349782aa8b6", "timestamp_ms": 1797916833906}
{"type": "tool_call", "subtype": "started", "call_id": "call-9867e996-7b7d-4aa0-b2e6-0d708121fe42-call_00000JujCZvhTnj5", "tool_call": {"shellToolCall": {"args": {"command": "sleep 2 && cat hello.txt", "workingDirectory": "/w", "timeout": 30000, "toolCallId": "call-9867e996-7b7d-4aa0-b2e6-0d708121fe42-call_00000JujCZvhTnj5", "simpleCommands": ["sleep", "cat"], "hasInputRedirect": false, "hasOutputRedirect": false, "parsingResult": {"parsingFailed": false, "executableCommands": [{"name": "sleep", "args": [{"type": "number", "value": "2"}], "fullText": "sleep 2"}, {"name": "cat", "args": [{"type": "word", "value": "hello.txt"}], "fullText": "cat hello.txt"}], "hasRedirects": false, "hasCommandSubstitution": false, "redirects": []}, "requestedSandboxPolicy": {"type": "TYPE_WORKSPACE_READWRITE", "networkAccess": false, "additionalReadwritePaths": ["/w"], "additionalReadonlyPaths": [], "enableSharedBuildCache": true, "readBoundary": "READ_BOUNDARY_MODE_UNSPECIFIED", "additionalReadPaths": []}, "fileOutputThresholdBytes": "40000", "isBackground": false, "skipApproval": false, "timeoutBehavior": "TIMEOUT_BEHAVIOR_BACKGROUND", "hardTimeout": 86400000, "closeStdin": true, "conversationId": "4f5354f0-4a53-4158-a920-5349782aa8b6", "adminCommandDenylist": [], "requestId": "b1a0f1c3-3ea0-4465-b3ff-4f6550191fd5", "smartModeClassifierAllowed": false, "secretScopeIds": []}}, "hookAdditionalContexts": [], "toolCallId": "call-9867e996-7b7d-4aa0-b2e6-0d708121fe42-call_00000JujCZvhTnj5", "startedAtMs": "1797916834593"}, "model_call_id": "b1a0f1c3-3ea0-4465-b3ff-4f6550191fd5-1-8xvs", "session_id": "4f5354f0-4a53-4158-a920-5349782aa8b6", "timestamp_ms": 1797916834626}
{"type": "tool_call", "subtype": "completed", "call_id": "call-9867e996-7b7d-4aa0-b2e6-0d708121fe42-call_00000JujCZvhTnj5", "tool_call": {"shellToolCall": {"args": {"command": "sleep 2 && cat hello.txt", "workingDirectory": "/w", "timeout": 30000, "toolCallId": "call-9867e996-7b7d-4aa0-b2e6-0d708121fe42-call_00000JujCZvhTnj5", "simpleCommands": ["sleep", "cat"], "hasInputRedirect": false, "hasOutputRedirect": false, "parsingResult": {"parsingFailed": false, "executableCommands": [{"name": "sleep", "args": [{"type": "number", "value": "2"}], "fullText": "sleep 2"}, {"name": "cat", "args": [{"type": "word", "value": "hello.txt"}], "fullText": "cat hello.txt"}], "hasRedirects": false, "hasCommandSubstitution": false, "redirects": []}, "requestedSandboxPolicy": {"type": "TYPE_WORKSPACE_READWRITE", "networkAccess": false, "additionalReadwritePaths": ["/w"], "additionalReadonlyPaths": [], "enableSharedBuildCache": true, "readBoundary": "READ_BOUNDARY_MODE_UNSPECIFIED", "additionalReadPaths": []}, "fileOutputThresholdBytes": "40000", "isBackground": false, "skipApproval": false, "timeoutBehavior": "TIMEOUT_BEHAVIOR_BACKGROUND", "hardTimeout": 86400000, "closeStdin": true, "conversationId": "4f5354f0-4a53-4158-a920-5349782aa8b6", "adminCommandDenylist": [], "requestId": "b1a0f1c3-3ea0-4465-b3ff-4f6550191fd5", "smartModeClassifierAllowed": false, "secretScopeIds": []}, "result": {"success": {"command": "sleep 2 && cat hello.txt", "workingDirectory": "/w", "exitCode": 0, "signal": "", "stdout": "hi", "stderr": "", "executionTime": 2829, "interleavedOutput": "hi", "localExecutionTimeMs": 2604}, "isBackground": false}}, "hookAdditionalContexts": [], "toolCallId": "call-9867e996-7b7d-4aa0-b2e6-0d708121fe42-call_00000JujCZvhTnj5", "startedAtMs": "1797916834593", "completedAtMs": "1797916837509"}, "model_call_id": "b1a0f1c3-3ea0-4465-b3ff-4f6550191fd5-1-8xvs", "session_id": "4f5354f0-4a53-4158-a920-5349782aa8b6", "timestamp_ms": 1797916837525}
{"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "done"}]}, "session_id": "4f5354f0-4a53-4158-a920-5349782aa8b6"}
{"type": "result", "subtype": "success", "duration_ms": 9576, "duration_api_ms": 9576, "is_error": false, "result": "done", "session_id": "4f5354f0-4a53-4158-a920-5349782aa8b6", "request_id": "b1a0f1c3-3ea0-4465-b3ff-4f6550191fd5", "usage": {"inputTokens": 15629, "outputTokens": 163, "cacheReadTokens": 30336, "cacheWriteTokens": 0}}"#;

    const AGY: &str = r#"{"event": "init", "conversation_id": "e5eafc32-e5fd-4cb8-811e-b42d75c66a00", "init": {"cwd": "/w", "tools": ["run_command", "write_file"], "permission_mode": "always-proceed"}}
{"event": "step_update", "step_update": {"conversation_id": "e5eafc32-e5fd-4cb8-811e-b42d75c66a00", "step_index": 0, "state": "DONE", "step_type": "user_input"}}
{"event": "step_update", "step_update": {"conversation_id": "e5eafc32-e5fd-4cb8-811e-b42d75c66a00", "step_index": 1, "state": "DONE", "step_type": "agent_response", "duration_seconds": 6.583595, "usage": {"input_tokens": 13575, "output_tokens": 598, "thinking_tokens": 442, "cache_read_tokens": 0, "total_tokens": 14173}}}
{"event": "step_update", "step_update": {"conversation_id": "e5eafc32-e5fd-4cb8-811e-b42d75c66a00", "step_index": 2, "state": "ACTIVE", "step_type": "tool", "tool_name": "exit_plan_mode", "tool_info": {"name": "exit_plan_mode", "parameters": {"plan": "1. Write `/w/hello.txt` with exact content `hi` (using `write_file` with `Overwrite: true`).\n2. Run `sleep 2 && cat hello.txt` using `run_command` (with `WaitMs"}}}}
{"event": "step_update", "step_update": {"conversation_id": "e5eafc32-e5fd-4cb8-811e-b42d75c66a00", "step_index": 2, "state": "DONE", "step_type": "tool", "tool_name": "exit_plan_mode", "duration_seconds": 0.661738, "tool_info": {"name": "exit_plan_mode", "parameters": {"plan": "1. Write `/w/hello.txt` with exact content `hi` (using `write_file` with `Overwrite: true`).\n2. Run `sleep 2 && cat hello.txt` using `run_command` (with `WaitMs"}, "output": "Plan mode is off."}}}
{"event": "step_update", "step_update": {"conversation_id": "e5eafc32-e5fd-4cb8-811e-b42d75c66a00", "step_index": 3, "state": "DONE", "step_type": "system_message"}}
{"event": "step_update", "step_update": {"conversation_id": "e5eafc32-e5fd-4cb8-811e-b42d75c66a00", "step_index": 4, "state": "DONE", "step_type": "agent_response", "duration_seconds": 2.151183, "usage": {"input_tokens": 13794, "output_tokens": 152, "thinking_tokens": 88, "cache_read_tokens": 0, "total_tokens": 13946}}}
{"event": "step_update", "step_update": {"conversation_id": "e5eafc32-e5fd-4cb8-811e-b42d75c66a00", "step_index": 5, "state": "ACTIVE", "step_type": "tool", "tool_name": "write_file", "tool_info": {"name": "write_file", "parameters": {"Path": "/w/hello.txt"}}}}
{"event": "step_update", "step_update": {"conversation_id": "e5eafc32-e5fd-4cb8-811e-b42d75c66a00", "step_index": 5, "state": "DONE", "step_type": "tool", "tool_name": "write_file", "duration_seconds": 0.320312, "tool_info": {"name": "write_file", "parameters": {"Path": "/w/hello.txt"}}}}
{"event": "step_update", "step_update": {"conversation_id": "e5eafc32-e5fd-4cb8-811e-b42d75c66a00", "step_index": 6, "state": "DONE", "step_type": "agent_response", "duration_seconds": 1.566119, "usage": {"input_tokens": 2224, "output_tokens": 61, "thinking_tokens": 12, "cache_read_tokens": 11745, "total_tokens": 2285}}}
{"event": "step_update", "step_update": {"conversation_id": "e5eafc32-e5fd-4cb8-811e-b42d75c66a00", "step_index": 7, "state": "ACTIVE", "step_type": "tool", "tool_name": "run_command", "tool_info": {"name": "run_command", "parameters": {"CommandLine": "sleep 2 && cat hello.txt"}}}}
{"event": "step_update", "step_update": {"conversation_id": "e5eafc32-e5fd-4cb8-811e-b42d75c66a00", "step_index": 7, "state": "DONE", "step_type": "tool", "tool_name": "run_command", "duration_seconds": 2.116913, "tool_info": {"name": "run_command", "parameters": {"CommandLine": "sleep 2 && cat hello.txt"}, "output": "Command exited with code 0.\n\nCommand output:\nhi"}}}
{"event": "step_update", "step_update": {"conversation_id": "e5eafc32-e5fd-4cb8-811e-b42d75c66a00", "step_index": 8, "state": "ACTIVE", "step_type": "agent_response", "text_delta": "done"}}
{"event": "step_update", "step_update": {"conversation_id": "e5eafc32-e5fd-4cb8-811e-b42d75c66a00", "step_index": 8, "state": "DONE", "step_type": "agent_response", "text_delta": "\n", "duration_seconds": 1.351014, "usage": {"input_tokens": 2143, "output_tokens": 17, "thinking_tokens": 15, "cache_read_tokens": 11920, "total_tokens": 2160}}}
{"event": "result", "result": {"conversation_id": "e5eafc32-e5fd-4cb8-811e-b42d75c66a00", "status": "SUCCESS", "response": "done\n", "duration_seconds": 13.87977, "num_turns": 1, "usage": {"input_tokens": 31736, "output_tokens": 828, "thinking_tokens": 557, "cache_read_tokens": 23665, "total_tokens": 32564}}}"#;

    #[test]
    fn a_claude_round_after_a_background_task_keeps_the_first_result() {
        let mut state = StreamState::default();
        let first = [
            r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"ba5m6kki7","task_type":"local_bash","description":"Run delayed write","start_time":1797977284975}]}"#,
            r#"{"type":"system","subtype":"task_started","task_id":"ba5m6kki7","tool_use_id":"toolu_1","is_backgrounded":true}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_1","type":"tool_result","content":"Command running in background"}]},"parent_tool_use_id":null}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Started."}]},"parent_tool_use_id":null}"#,
            r#"{"type":"system","subtype":"post_turn_summary"}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Started."}"#,
        ];
        first.iter().for_each(|line| state.push_line(line));
        assert_eq!(state.finished(), Some(true));
        assert!(state.background_running());
        assert_eq!(state.last_action(), Some("waiting for: Run delayed write"));

        state.push_line(r#"{"type":"system","subtype":"task_updated","task_id":"ba5m6kki7"}"#);
        state.push_line(r#"{"type":"system","subtype":"background_tasks_changed","tasks":[]}"#);
        assert!(!state.background_running());
        assert_eq!(state.finished(), Some(true));
        state.push_line(r#"{"type":"system","subtype":"init","model":"claude-haiku-5-5"}"#);
        assert_eq!(state.finished(), None);

        state.push_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_2","name":"Read","input":{"file_path":"/work/done2.txt"}}]},"parent_tool_use_id":null}"#);
        assert!(state.tool_running());
        state.push_line(r#"{"type":"user","message":{"content":[{"tool_use_id":"toolu_2","type":"tool_result","content":"finished"}]},"parent_tool_use_id":null}"#);
        state.push_line(r#"{"type":"result","subtype":"success","is_error":false,"result":"done2.txt holds finished."}"#);
        state.push_line(r#"{"type":"system","subtype":"task_summary"}"#);
        assert_eq!(state.finished(), Some(true));
        assert_eq!(state.final_text(), "Started.\n\ndone2.txt holds finished.");
    }

    #[test]
    fn a_lone_surrogate_escape_does_not_lose_the_event() {
        let mut state = StreamState::default();
        state.push_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"Read","input":{}}]}}"#);
        assert!(state.tool_running());
        state.push_line(r#"{"type":"user","message":{"content":[{"tool_use_id":"t","type":"tool_result","content":"cut \ud83d"}]}}"#);
        assert!(!state.tool_running());
        assert_eq!(
            replace_lone_surrogates(r#"{"a":"😀 \\ud83d \\\udc00 \ud83d"}"#),
            r#"{"a":"😀 \\ud83d \\\ufffd \ufffd"}"#
        );
    }

    #[test]
    fn the_end_of_an_oversized_line_closes_the_open_tools() {
        let mut state = StreamState::default();
        state.push_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"Read","input":{}}]}}"#);
        state.push_line(&format!("{{\"a\":\"{}", "x".repeat(LINE_CAP)));
        state.push_line(&"x".repeat(LINE_CAP));
        assert!(state.raw_piece());
        assert!(state.tool_running());
        state.push_line("usage limit\"}");
        assert!(state.raw_piece());
        assert!(!state.tool_running());
        state.push_line("plain");
        assert!(!state.raw_piece());
    }

    #[test]
    fn a_rejected_rate_limit_paid_by_overage_is_not_a_usage_limit() {
        let mut state = StreamState::default();
        state.push_line(r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","isUsingOverage":true}}"#);
        assert_eq!(state.usage_limit(), None);
    }

    fn lines(fixture: &str) -> Vec<&str> {
        fixture
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect()
    }

    fn feed(fixture: &str) -> StreamState {
        let mut state = StreamState::default();
        for line in lines(fixture) {
            state.push_line(line);
        }
        state
    }

    #[test]
    fn grok_stream() {
        let lines = lines(GROK);
        assert_eq!(lines.len(), 9);
        assert_eq!(
            parse_line(lines[0]),
            vec![AgentEvent::Started {
                model: Some("grok-4.7".into())
            }]
        );
        let intro =
            "I'll create `hello.txt` with exactly `hi`, then run the command you specified.";
        assert_eq!(
            parse_line(lines[3]),
            vec![AgentEvent::ToolStarted {
                id: "call-03035c79-068b-4777-a59d-38c0b4b3e218-0".into(),
                name: "write".into(),
                detail: "/w/hello.txt".into(),
            }]
        );
        // The completion line still carries the tool body. It is only the finish.
        assert_eq!(
            parse_line(lines[5]),
            vec![AgentEvent::ToolFinished {
                id: "call-03035c79-068b-4777-a59d-38c0b4b3e218-0".into(),
            }]
        );

        let mut state = StreamState::default();
        state.push_line(lines[0]);
        assert!(state.saw_events());
        assert!(!state.tool_running());
        assert_eq!(state.finished(), None);
        assert_eq!(state.final_text(), "");

        state.push_line(lines[1]);
        assert_eq!(parse_line(lines[1]), Vec::<AgentEvent>::new());
        assert_eq!(state.final_text(), "");

        state.push_line(lines[2]);
        assert_eq!(state.final_text(), intro);
        assert_eq!(state.tool_calls(), 0);

        state.push_line(lines[3]);
        assert_eq!(state.tool_calls(), 1);
        assert!(state.tool_running());
        assert_eq!(state.last_action(), Some("write: /w/hello.txt"));

        state.push_line(lines[4]);
        assert_eq!(state.tool_calls(), 2);
        assert!(state.tool_running());
        assert_eq!(state.last_action(), Some("shell: sleep 2 && cat hello.txt"));

        state.push_line(lines[5]);
        assert_eq!(state.tool_calls(), 2);
        assert!(state.tool_running());
        assert_eq!(state.last_action(), Some("shell: sleep 2 && cat hello.txt"));

        state.push_line(lines[6]);
        assert_eq!(state.tool_calls(), 2);
        assert!(!state.tool_running());
        assert_eq!(state.last_action(), Some("shell: sleep 2 && cat hello.txt"));

        state.push_line(lines[7]);
        assert_eq!(state.final_text(), format!("{intro}done"));
        assert_eq!(state.finished(), None);

        state.push_line(lines[8]);
        assert_eq!(state.finished(), Some(true));
        assert!(!state.tool_running());
        assert_eq!(
            state.final_text(),
            "I'll create `hello.txt` with exactly `hi`, then run the command you specified.done"
        );
        assert_eq!(state.tool_calls(), 2);
        assert_eq!(state.last_action(), Some("shell: sleep 2 && cat hello.txt"));
    }

    #[test]
    fn cursor_stream() {
        let lines = lines(CURSOR);
        assert_eq!(lines.len(), 8);
        assert_eq!(
            parse_line(lines[0]),
            vec![AgentEvent::Started {
                model: Some("DeepSeek V4.1 Flash 1017 High".into()),
            }]
        );
        let edit_id = "call-1125a8a0-c8bb-45df-816e-aee4c4dc00f6-call_000000FTaqINP2Qu";
        assert_eq!(
            parse_line(lines[2]),
            vec![AgentEvent::ToolStarted {
                id: edit_id.into(),
                name: "edit".into(),
                detail: "/w/hello.txt".into(),
            }]
        );
        assert_eq!(
            parse_line(lines[3]),
            vec![AgentEvent::ToolFinished { id: edit_id.into() }]
        );

        let mut state = StreamState::default();
        state.push_line(lines[0]);
        state.push_line(lines[1]);
        assert_eq!(state.final_text(), "");
        assert!(state.saw_events());

        state.push_line(lines[2]);
        assert_eq!(state.tool_calls(), 1);
        assert!(state.tool_running());
        assert_eq!(state.last_action(), Some("edit: /w/hello.txt"));

        state.push_line(lines[3]);
        assert_eq!(state.tool_calls(), 1);
        assert!(!state.tool_running());

        state.push_line(lines[4]);
        assert_eq!(state.tool_calls(), 2);
        assert!(state.tool_running());
        assert_eq!(state.last_action(), Some("shell: sleep 2 && cat hello.txt"));

        state.push_line(lines[5]);
        assert!(!state.tool_running());
        assert_eq!(state.tool_calls(), 2);

        state.push_line(lines[6]);
        assert_eq!(state.final_text(), "done");
        state.push_line(lines[7]);
        assert_eq!(state.finished(), Some(true));
        assert_eq!(state.final_text(), "done");
        assert!(!state.tool_running());
        assert_eq!(state.last_action(), Some("shell: sleep 2 && cat hello.txt"));
    }

    #[test]
    fn agy_stream() {
        let lines = lines(AGY);
        assert_eq!(lines.len(), 15);
        assert_eq!(
            parse_line(lines[0]),
            vec![AgentEvent::Started { model: None }]
        );
        assert_eq!(
            parse_line(lines[7]),
            vec![AgentEvent::ToolStarted {
                id: "5".into(),
                name: "write_file".into(),
                detail: "/w/hello.txt".into(),
            }]
        );
        // The matching DONE repeats the start so a tool that never went ACTIVE still counts,
        // and the state collapses the pair when ACTIVE was already seen.
        assert_eq!(
            parse_line(lines[8]),
            vec![
                AgentEvent::ToolStarted {
                    id: "5".into(),
                    name: "write_file".into(),
                    detail: "/w/hello.txt".into(),
                },
                AgentEvent::ToolFinished { id: "5".into() },
            ]
        );

        let mut state = StreamState::default();
        state.push_line(lines[0]);
        assert!(state.saw_events());
        assert_eq!(state.final_text(), "");

        state.push_line(lines[1]);
        state.push_line(lines[2]);
        assert_eq!(state.tool_calls(), 0);
        assert_eq!(state.final_text(), "");

        state.push_line(lines[3]);
        assert_eq!(state.tool_calls(), 1);
        assert!(state.tool_running());
        let action = state.last_action().unwrap();
        assert!(action.starts_with("exit_plan_mode: 1. Write `/w/hello.txt`"));
        assert!(!action.contains('\n'));
        assert!(action.chars().count() <= 120);

        state.push_line(lines[4]);
        assert_eq!(state.tool_calls(), 1);
        assert!(!state.tool_running());

        state.push_line(lines[5]);
        state.push_line(lines[6]);
        assert_eq!(state.tool_calls(), 1);
        assert_eq!(state.final_text(), "");

        state.push_line(lines[7]);
        assert_eq!(state.tool_calls(), 2);
        assert!(state.tool_running());
        assert_eq!(state.last_action(), Some("write_file: /w/hello.txt"));

        state.push_line(lines[8]);
        assert_eq!(state.tool_calls(), 2);
        assert!(!state.tool_running());

        state.push_line(lines[9]);
        assert_eq!(state.final_text(), "");

        state.push_line(lines[10]);
        assert_eq!(state.tool_calls(), 3);
        assert!(state.tool_running());
        assert_eq!(
            state.last_action(),
            Some("run_command: sleep 2 && cat hello.txt")
        );

        state.push_line(lines[11]);
        assert_eq!(state.tool_calls(), 3);
        assert!(!state.tool_running());

        state.push_line(lines[12]);
        assert_eq!(state.final_text(), "done");
        state.push_line(lines[13]);
        assert_eq!(state.final_text(), "done\n");
        assert_eq!(state.finished(), None);

        state.push_line(lines[14]);
        assert_eq!(state.finished(), Some(true));
        assert_eq!(state.final_text(), "done\n");
        assert!(!state.tool_running());
        assert_eq!(state.tool_calls(), 3);
        assert_eq!(
            state.last_action(),
            Some("run_command: sleep 2 && cat hello.txt")
        );

        // Replaying the whole capture agrees with the walk above.
        let all = feed(AGY);
        assert_eq!(all.finished(), Some(true));
        assert_eq!(all.final_text(), "done\n");
        assert_eq!(all.tool_calls(), 3);
        assert!(!all.tool_running());
    }

    #[test]
    fn agy_tool_done_without_active_counts_once() {
        let done = r#"{"event":"step_update","step_update":{"step_index":9,"state":"DONE","step_type":"tool","tool_name":"write_file","tool_info":{"name":"write_file","parameters":{"Path":"/w/a.txt"}}}}"#;
        let mut state = StreamState::default();
        state.push_line(done);
        assert_eq!(state.tool_calls(), 1);
        assert!(!state.tool_running());
        assert_eq!(state.last_action(), Some("write_file: /w/a.txt"));
        state.push_line(done);
        assert_eq!(state.tool_calls(), 1);
        assert!(!state.tool_running());

        let active = r#"{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"parameters":{"CommandLine":"false"}}}}"#;
        let error = r#"{"event":"step_update","step_update":{"step_index":1,"state":"ERROR","step_type":"tool","tool_name":"run_command","tool_info":{"parameters":{"CommandLine":"false"}}}}"#;
        let mut state = StreamState::default();
        state.push_line(active);
        assert!(state.tool_running());
        assert_eq!(state.tool_calls(), 1);
        state.push_line(error);
        assert!(!state.tool_running());
        assert_eq!(state.tool_calls(), 1);
        assert_eq!(state.last_action(), Some("run_command: false"));
    }

    #[test]
    fn claude_one_line_holds_text_and_several_tools() {
        let assistant = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"working"},{"type":"thinking","thinking":"hidden"},{"type":"tool_use","id":"t1","name":"Edit","input":{"path":"src/a.rs"}},{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"cargo test"}}]}}"#;
        assert_eq!(
            parse_line(assistant),
            vec![
                AgentEvent::Text("working".into()),
                AgentEvent::ToolStarted {
                    id: "t1".into(),
                    name: "Edit".into(),
                    detail: "src/a.rs".into(),
                },
                AgentEvent::ToolStarted {
                    id: "t2".into(),
                    name: "Bash".into(),
                    detail: "cargo test".into(),
                },
            ]
        );
        let user = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"the prompt is not the answer"},{"type":"tool_result","tool_use_id":"t2","content":"ok"},{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"edited"}]}]}}"#;
        assert_eq!(
            parse_line(user),
            vec![
                AgentEvent::ToolFinished { id: "t2".into() },
                AgentEvent::ToolFinished { id: "t1".into() },
            ]
        );

        let mut state = StreamState::default();
        state.push_line(assistant);
        assert_eq!(state.final_text(), "working");
        assert_eq!(state.tool_calls(), 2);
        assert!(state.tool_running());
        assert_eq!(state.last_action(), Some("Bash: cargo test"));

        // t2 finishes first. t1 is still running, so the status follows t1.
        state.push_line(
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2","content":"ok"}]}}"#,
        );
        assert_eq!(state.final_text(), "working");
        assert!(state.tool_running());
        assert_eq!(state.tool_calls(), 2);
        assert_eq!(state.last_action(), Some("Edit: src/a.rs"));

        // The prompt text on a user line is not the answer. t1 finishing clears the running set.
        state.push_line(user);
        assert_eq!(state.final_text(), "working");
        assert!(!state.tool_running());
        assert_eq!(state.tool_calls(), 2);
        assert_eq!(state.last_action(), Some("Edit: src/a.rs"));

        state.push_line(
            r#"{"type":"result","subtype":"success","is_error":false,"result":"working"}"#,
        );
        assert_eq!(state.finished(), Some(true));
        assert!(!state.tool_running());
        assert_eq!(state.final_text(), "working");
    }

    #[test]
    fn retry_without_a_result_is_part_of_the_text() {
        let mut state = StreamState::default();
        state.push_line(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"partial"}]}}"#,
        );
        state.push_line(r#"{"type":"retry","message":"rate limit"}"#);
        state.push_line(r#"{"type":"retry","retry":{"reason":"overloaded"}}"#);
        assert_eq!(state.finished(), None);
        assert_eq!(state.final_text(), "partial\nrate limit\noverloaded");
        assert!(state.saw_events());

        let mut only = StreamState::default();
        only.push_line(r#"{"type":"retry"}"#);
        assert_eq!(only.final_text(), "retry");
        assert_eq!(only.finished(), None);

        state.push_line(r#"{"type":"result","is_error":true,"result":"gave up"}"#);
        assert_eq!(state.finished(), Some(false));
        assert_eq!(state.final_text(), "gave up");
    }

    #[test]
    fn garbage_lines_are_not_events() {
        let mut state = StreamState::default();
        for line in [
            "",
            "   ",
            "hello",
            "{",
            "}",
            "null",
            "[]",
            "42",
            "\"x\"",
            "{\"type\":",
        ] {
            assert_eq!(parse_line(line), Vec::<AgentEvent>::new(), "{line}");
            state.push_line(line);
        }
        assert!(!state.saw_events());
        assert_eq!(state.tool_calls(), 0);
        assert_eq!(state.final_text(), "");
        assert_eq!(state.finished(), None);

        let unknown = r#"{"not":"a known shape"}"#;
        assert_eq!(parse_line(unknown), vec![AgentEvent::Other]);
        state.push_line(unknown);
        assert!(!state.saw_events());

        state.push_line(r#"{"type":"thinking","text":"secret plan"}"#);
        assert!(state.saw_events());
        assert_eq!(state.final_text(), "");
        state.push_line("still garbage");
        state.push_line(r#"{"foo":1}"#);
        assert_eq!(state.final_text(), "");
        assert!(!state.tool_running());
    }

    #[test]
    fn unfinished_tool_is_cleared_by_the_result() {
        let mut state = StreamState::default();
        state.push_line(
            r#"{"type":"tool_call","subtype":"started","call_id":"c","tool_call":{"shellToolCall":{"args":{"command":"sleep 100"}}}}"#,
        );
        assert!(state.tool_running());
        assert_eq!(state.tool_calls(), 1);
        assert_eq!(state.finished(), None);
        assert_eq!(state.last_action(), Some("shell: sleep 100"));

        state.push_line(r#"{"type":"result","is_error":false,"result":"done"}"#);
        assert!(!state.tool_running());
        assert_eq!(state.finished(), Some(true));
        assert_eq!(state.final_text(), "done");
        assert_eq!(state.tool_calls(), 1);

        // A finish that matches nothing, then a second finish of a real call, does not stick or panic.
        let mut state = StreamState::default();
        state.push_line(r#"{"type":"tool_call","subtype":"completed","call_id":"missing"}"#);
        assert_eq!(state.tool_calls(), 0);
        assert!(!state.tool_running());
        state.push_line(
            r#"{"type":"tool_call","subtype":"started","call_id":"c","tool_call":{"readToolCall":{"args":{"path":"src/a.rs"}}}}"#,
        );
        state.push_line(r#"{"type":"tool_call","subtype":"completed","call_id":"c"}"#);
        state.push_line(r#"{"type":"tool_call","subtype":"completed","call_id":"c"}"#);
        assert_eq!(state.tool_calls(), 1);
        assert!(!state.tool_running());
        assert_eq!(state.last_action(), Some("read: src/a.rs"));
    }

    #[test]
    fn char_boundary_cut_keeps_whole_characters() {
        // 120 chars of status, with a 4-byte character sitting on the cut.
        // "shell: " is 7 chars, then 112 'a's, then the emoji (char 120), then a tail.
        let detail = format!("{}👋TAIL", "a".repeat(112));
        let line = serde_json::json!({
            "type": "tool_call",
            "subtype": "started",
            "call_id": "c",
            "tool_call": {"shellToolCall": {"args": {"command": detail}}}
        })
        .to_string();
        let mut state = StreamState::default();
        state.push_line(&line);
        let action = state.last_action().unwrap();
        assert_eq!(action.chars().count(), 120);
        assert!(action.ends_with('👋'));
        assert!(!action.contains("TAIL"));
        assert!(action.is_char_boundary(action.len()));
        assert_eq!(action.len(), "shell: ".len() + 112 + "👋".len());

        // Assistant text keeps the last 200_000 chars. The first char is multibyte, so a
        // byte-sized drop of 1 would split it (and panic, or leave the 'a' run short).
        let text = format!("你{}", "a".repeat(200_000));
        let line = serde_json::json!({
            "type": "assistant",
            "message": {"content": [{"type": "text", "text": text}]}
        })
        .to_string();
        let mut state = StreamState::default();
        state.push_line(&line);
        assert_eq!(state.final_text(), "a".repeat(200_000));
        assert_eq!(state.final_text().chars().count(), 200_000);
    }

    #[test]
    fn parallel_tools_finish_out_of_order() {
        // Built by hand: the tool name and the argument name are both object keys.
        let start = |id: &str, tool: &str, arg_key: &str, arg: &str| {
            format!(
                r#"{{"type":"tool_call","subtype":"started","call_id":"{id}","tool_call":{{"{tool}":{{"args":{{"{arg_key}":"{arg}"}}}}}}}}"#
            )
        };
        let finish =
            |id: &str| format!(r#"{{"type":"tool_call","subtype":"completed","call_id":"{id}"}}"#);

        let mut state = StreamState::default();
        state.push_line(&start("a", "editToolCall", "path", "src/a.rs"));
        state.push_line(&start("b", "shellToolCall", "command", "cargo test"));
        assert_eq!(state.tool_calls(), 2);
        assert!(state.tool_running());
        assert_eq!(state.last_action(), Some("shell: cargo test"));

        // The older call finishes first. The newer one is still running.
        state.push_line(&finish("a"));
        assert!(state.tool_running());
        assert_eq!(state.tool_calls(), 2);
        assert_eq!(state.last_action(), Some("shell: cargo test"));
        state.push_line(&finish("b"));
        assert!(!state.tool_running());
        assert_eq!(state.tool_calls(), 2);
        assert_eq!(state.last_action(), Some("shell: cargo test"));

        // The newer call finishes first: the status moves back to the one still running.
        let mut state = StreamState::default();
        state.push_line(&start("a", "editToolCall", "path", "src/a.rs"));
        state.push_line(&start("b", "shellToolCall", "command", "cargo test"));
        state.push_line(&finish("b"));
        assert!(state.tool_running());
        assert_eq!(state.last_action(), Some("edit: src/a.rs"));
        state.push_line(&finish("a"));
        assert!(!state.tool_running());
        assert_eq!(state.tool_calls(), 2);
        assert_eq!(state.last_action(), Some("edit: src/a.rs"));
        state.push_line(&finish("a"));
        state.push_line(&finish("no-such"));
        assert_eq!(state.tool_calls(), 2);
        assert!(!state.tool_running());
    }

    #[test]
    fn detail_uses_the_action_field_and_drops_line_breaks() {
        let line = serde_json::json!({
            "type": "tool_call",
            "subtype": "started",
            "call_id": "c",
            "tool_call": {"shellToolCall": {"args": {
                "command": "cargo\ntest",
                "description": "not the detail"
            }}}
        })
        .to_string();
        assert_eq!(
            parse_line(&line),
            vec![AgentEvent::ToolStarted {
                id: "c".into(),
                name: "shell".into(),
                detail: "cargo test".into(),
            }]
        );
        let mut state = StreamState::default();
        state.push_line(&line);
        assert_eq!(state.last_action(), Some("shell: cargo test"));
        assert!(!state.last_action().unwrap().contains('\n'));

        // file contents are not the detail; the path is. `arguments` is a JSON string.
        let write = r#"{"type":"tool_call","subtype":"started","call_id":"w","tool_call":{"function":{"name":"write","arguments":"{\"file_path\":\"/w/hello.txt\",\"content\":\"hi\\nthere\"}"}}}"#;
        assert_eq!(
            parse_line(write),
            vec![AgentEvent::ToolStarted {
                id: "w".into(),
                name: "write".into(),
                detail: "/w/hello.txt".into(),
            }]
        );
        // Broken arguments don't panic and don't get used as the detail.
        let broken = r#"{"type":"tool_call","subtype":"started","call_id":"b","tool_call":{"function":{"name":"write","arguments":"not-json"}}}"#;
        let mut state = StreamState::default();
        state.push_line(broken);
        assert!(state.tool_running());
        assert_eq!(state.last_action(), Some("write"));

        let agy_model = r#"{"event":"init","init":{"model":"gemini-helium-high"}}"#;
        assert_eq!(
            parse_line(agy_model),
            vec![AgentEvent::Started {
                model: Some("gemini-helium-high".into()),
            }]
        );
        let failed = r#"{"event":"result","result":{"status":"ERROR","response":"bad"}}"#;
        let mut state = StreamState::default();
        state.push_line(failed);
        assert_eq!(state.finished(), Some(false));
        assert_eq!(state.final_text(), "bad");
    }

    #[test]
    fn control_characters_in_a_tool_detail_become_spaces() {
        // NEXT LINE (C1), ESC and tab are all `char::is_control`. Only `\n` / `\r` used to be
        // replaced, so an ESC sequence in a command would be printed raw by relay-status.
        let command = "echo\u{85}hi\u{1b}[31m\tok";
        let line = serde_json::json!({
            "type": "tool_call",
            "subtype": "started",
            "call_id": "c",
            "tool_call": {"shellToolCall": {"args": {"command": command}}}
        })
        .to_string();
        assert_eq!(
            parse_line(&line),
            vec![AgentEvent::ToolStarted {
                id: "c".into(),
                name: "shell".into(),
                detail: "echo hi [31m ok".into(),
            }]
        );
        let mut state = StreamState::default();
        state.push_line(&line);
        assert_eq!(state.last_action(), Some("shell: echo hi [31m ok"));
        let action = state.last_action().unwrap();
        assert!(!action.chars().any(char::is_control));
        assert!(!action.contains('\n'));

        // The control character is in the tool name, which is the whole status when there
        // is no detail. `last_action` still must not carry it.
        let named = serde_json::json!({
            "type": "tool_call",
            "subtype": "started",
            "call_id": "n",
            "tool_call": {"function": {"name": "echo\u{1b}c", "arguments": "{}"}}
        })
        .to_string();
        let mut state = StreamState::default();
        state.push_line(&named);
        assert_eq!(state.last_action(), Some("echo c"));
        assert!(!state.last_action().unwrap().chars().any(char::is_control));
    }

    #[test]
    fn background_shell_completion_does_not_close_the_tool() {
        let start = serde_json::json!({
            "type": "tool_call",
            "subtype": "started",
            "call_id": "s",
            "tool_call": {"shellToolCall": {"args": {"command": "sleep 20"}}}
        })
        .to_string();
        let background = serde_json::json!({
            "type": "tool_call",
            "subtype": "completed",
            "call_id": "s",
            "tool_call": {"shellToolCall": {
                "args": {"command": "sleep 20"},
                "result": {"success": {"command": "sleep 20"}, "isBackground": true}
            }}
        })
        .to_string();
        let finished = serde_json::json!({
            "type": "tool_call",
            "subtype": "completed",
            "call_id": "s",
            "tool_call": {"shellToolCall": {
                "args": {"command": "sleep 20"},
                "result": {"success": {"stdout": "hi"}, "isBackground": false}
            }}
        })
        .to_string();
        assert_eq!(parse_line(&background), Vec::<AgentEvent>::new());
        assert_eq!(
            parse_line(&finished),
            vec![AgentEvent::ToolFinished { id: "s".into() }]
        );

        let mut state = StreamState::default();
        state.push_line(&start);
        state.push_line(&background);
        assert!(state.tool_running());
        assert_eq!(state.tool_calls(), 1);
        assert_eq!(state.last_action(), Some("shell: sleep 20"));
        // A later completion for the same id is the real end.
        state.push_line(&finished);
        assert!(!state.tool_running());
        assert_eq!(state.tool_calls(), 1);
        assert_eq!(state.last_action(), Some("shell: sleep 20"));

        // The final result also clears a background command that never completed again.
        let mut state = StreamState::default();
        state.push_line(&start);
        state.push_line(&background);
        assert!(state.tool_running());
        state.push_line(r#"{"type":"result","is_error":false,"result":"done"}"#);
        assert!(!state.tool_running());
        assert_eq!(state.finished(), Some(true));
        assert_eq!(state.final_text(), "done");
    }

    /// A state with one cursor-agent shell per `(call id, command, result fields)`, each moved
    /// to the background.
    fn backgrounded(shells: &[(&str, &str, serde_json::Value)]) -> StreamState {
        let mut state = StreamState::default();
        for (id, command, fields) in shells {
            let args = serde_json::json!({"command": command, "description": format!("Run {id}")});
            let mut result = fields.clone();
            result["isBackground"] = true.into();
            for (subtype, call) in [
                ("started", serde_json::json!({"args": args})),
                (
                    "completed",
                    serde_json::json!({"args": args, "result": result}),
                ),
            ] {
                state.push_line(
                    &serde_json::json!({
                        "type": "tool_call",
                        "subtype": subtype,
                        "call_id": id,
                        "tool_call": {"shellToolCall": call}
                    })
                    .to_string(),
                );
            }
        }
        state
    }

    fn notification(task_id: &str, title: &str) -> String {
        serde_json::json!({
            "type": "system",
            "subtype": "task_notification",
            "task_id": task_id,
            "status": "completed",
            "title": title
        })
        .to_string()
    }

    #[test]
    fn a_background_shell_ends_on_the_notification_with_its_id() {
        for fields in [
            serde_json::json!({"shellId": "41"}),
            serde_json::json!({"backgroundShellId": 41}),
            serde_json::json!({"success": {"shellId": 41}}),
            serde_json::json!({"success": {"backgroundShellId": "41"}}),
        ] {
            let mut state = backgrounded(&[("s", "sleep 20", fields.clone())]);
            // Progress of another task, even one with the same words.
            state.push_line(&notification("99", "sleep 20"));
            state.push_line(&notification("99", "Run s"));
            assert!(state.tool_running(), "{fields}");
            state.push_line(&notification("41", "something else"));
            assert!(!state.tool_running(), "{fields}");
            assert_eq!(state.tool_calls(), 1);
            assert_eq!(state.last_action(), Some("shell: sleep 20"));
        }
    }

    #[test]
    fn a_background_shell_without_an_id_ends_on_its_title() {
        for title in ["sleep 20", "Run a"] {
            let mut state = backgrounded(&[
                ("a", "sleep 20", serde_json::json!({})),
                ("b", "sleep 30", serde_json::json!({})),
            ]);
            state.push_line(&notification("7", "unrelated"));
            assert_eq!(state.last_action(), Some("shell: sleep 30"));
            state.push_line(&notification("8", "Run b"));
            assert!(state.tool_running(), "{title}");
            assert_eq!(state.last_action(), Some("shell: sleep 20"));
            state.push_line(&notification("9", title));
            assert!(!state.tool_running(), "{title}");
            assert_eq!(state.tool_calls(), 2);
        }
    }

    #[test]
    fn the_background_shell_timeout_closes_only_background_shells() {
        let mut state = backgrounded(&[
            ("a", "sleep 20", serde_json::json!({"shellId": 1})),
            ("b", "sleep 30", serde_json::json!({})),
        ]);
        state.push_line(r#"{"type":"tool_call","subtype":"started","call_id":"r","tool_call":{"readToolCall":{"args":{"path":"a.rs"}}}}"#);
        let timeout = r#"{"type":"system","subtype":"background_shell_timeout","aborted_count":2,"timeout_ms":120000}"#;
        state.push_line(timeout);
        assert!(state.tool_running());
        assert_eq!(state.last_action(), Some("read: a.rs"));
        state.push_line(r#"{"type":"tool_call","subtype":"completed","call_id":"r","tool_call":{"readToolCall":{"args":{"path":"a.rs"}}}}"#);
        assert!(!state.tool_running());
        assert_eq!(state.tool_calls(), 3);
        assert_eq!(parse_line(timeout), vec![AgentEvent::Other]);
    }

    #[test]
    fn a_successful_answer_with_only_commands_open_names_them() {
        let tasks = |kind: &str| {
            format!(
                r#"{{"type":"system","subtype":"background_tasks_changed","tasks":[{{"task_id":"b1","task_type":"{kind}","description":"Start the dev server"}}]}}"#
            )
        };
        for (kind, ok, left) in [
            ("local_bash", true, Some("Start the dev server")),
            ("local_bash", false, None),
            ("local_agent", true, None),
        ] {
            let mut state = StreamState::default();
            state.push_line(&tasks(kind));
            assert_eq!(state.commands_left_running(), None);
            state.push_line(&format!(
                r#"{{"type":"result","is_error":{},"result":"done"}}"#,
                !ok
            ));
            assert_eq!(state.commands_left_running(), left, "{kind} {ok}");
        }
    }

    #[test]
    fn an_await_that_completes_closes_its_background_command() {
        let mut state = backgrounded(&[("s", "sleep 20", serde_json::json!({"shellId": 41}))]);
        assert!(state.only_background_shells());
        let await_line = |subtype: &str, outcome: &str| {
            serde_json::json!({
                "type": "tool_call",
                "subtype": subtype,
                "call_id": "w",
                "tool_call": {"awaitToolCall": {
                    "args": {"taskId": "41"},
                    "result": {"success": {outcome: {}}}
                }}
            })
            .to_string()
        };
        state.push_line(&await_line("started", "stillRunning"));
        assert!(!state.only_background_shells());
        state.push_line(&await_line("completed", "stillRunning"));
        assert!(state.only_background_shells());
        // A newer action stays the last one; the command in the background does not come back.
        assert_ne!(state.last_action(), Some("shell: sleep 20"));
        state.push_line(&await_line("completed", "complete"));
        assert!(!state.tool_running());
    }

    #[test]
    fn a_models_own_weekly_limit_is_not_the_plans() {
        for (kind, model) in [
            ("seven_day_overage_included", Some(ITS_OWN_MODEL)),
            ("seven_day_something_new", Some(ITS_OWN_MODEL)),
            ("seven_day_opus", Some("opus")),
            ("seven_day", None),
            ("five_hour", None),
        ] {
            let mut state = StreamState::default();
            state.push_line(&format!(
                r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","rateLimitType":"{kind}"}}}}"#
            ));
            assert_eq!(state.usage_limit_model(), model, "{kind}");
        }
    }

    #[test]
    fn a_limits_message_reset_time_and_model_stay_together() {
        let plan = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1797991200,"rateLimitType":"five_hour"}}"#;
        let model = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1798500000,"rateLimitType":"seven_day_opus"}}"#;
        for lines in [[plan, model], [model, plan]] {
            let mut state = StreamState::default();
            lines.iter().for_each(|line| state.push_line(line));
            assert_eq!(state.usage_limit_model(), None);
            assert_eq!(state.usage_limit_resets_at(), Some(1797991200));
            assert!(state.usage_limit().unwrap().contains("five_hour"));
        }
    }

    #[test]
    fn a_finished_call_or_a_failing_request_is_what_the_agent_is_doing() {
        let mut state = StreamState::default();
        state.push_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"Bash","input":{"command":"cargo test"}}]}}"#);
        assert_eq!(state.doing(), None);
        state.push_line(
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t"}]}}"#,
        );
        assert_eq!(
            state.doing().as_deref(),
            Some("thinking, last: Bash: cargo test")
        );
        state.push_line(r#"{"type":"system","subtype":"api_retry","attempt":3,"max_retries":10}"#);
        assert_eq!(
            state.doing().as_deref(),
            Some("waiting for the provider (retry 3/10)")
        );
        state.push_line(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"ok"}]}}"#,
        );
        assert!(state.doing().unwrap().starts_with("thinking"));
    }

    #[test]
    fn the_worktrees_path_is_taken_out_before_the_line_is_cut() {
        let root = format!("/private/var/{}", "w".repeat(150));
        let mut state = StreamState::default();
        state.in_worktree(&root);
        for (path, shown) in [
            (format!("{root}/src/a.rs"), "Read: src/a.rs"),
            (format!("{root}/"), "Read: ."),
            (root.clone(), "Read: ."),
        ] {
            state.push_line(&format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"Read","input":{{"file_path":"{path}"}}}}]}}}}"#
            ));
            assert_eq!(state.last_action(), Some(shown));
        }
    }

    #[test]
    fn a_claude_task_notification_changes_nothing() {
        let mut state = StreamState::default();
        state.push_line(r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b1","description":"Run delayed write"}]}"#);
        state.push_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"sleep 20","description":"Run delayed write"}}]},"parent_tool_use_id":null}"#);
        let line = r#"{"type":"system","subtype":"task_notification","task_id":"b1","tool_use_id":"toolu_1","status":"completed","title":"Run delayed write"}"#;
        state.push_line(line);
        assert!(state.tool_running());
        assert!(state.background_running());
        assert_eq!(state.tool_calls(), 1);
        assert_eq!(state.last_action(), Some("Bash: sleep 20"));
        assert_eq!(parse_line(line), vec![AgentEvent::Other]);
    }

    #[test]
    fn id_less_starts_stay_separate_and_finish_newest_first() {
        let start = |command: &str| {
            format!(
                r#"{{"type":"tool_call","subtype":"started","tool_call":{{"shellToolCall":{{"args":{{"command":"{command}"}}}}}}}}"#
            )
        };
        let finish = r#"{"type":"tool_call","subtype":"completed"}"#;

        let mut state = StreamState::default();
        state.push_line(&start("one"));
        state.push_line(&start("two"));
        assert_eq!(state.tool_calls(), 2);
        assert!(state.tool_running());
        assert_eq!(state.last_action(), Some("shell: two"));

        // The newest id-less tool closes. The older one stays.
        state.push_line(finish);
        assert!(state.tool_running());
        assert_eq!(state.tool_calls(), 2);
        assert_eq!(state.last_action(), Some("shell: one"));
        state.push_line(finish);
        assert!(!state.tool_running());
        assert_eq!(state.tool_calls(), 2);
        assert_eq!(state.last_action(), Some("shell: one"));

        // Nothing id-less is open: a finish with no id changes nothing.
        state.push_line(finish);
        assert_eq!(state.tool_calls(), 2);
        assert!(!state.tool_running());

        // `seen` must not swallow the next start just because an earlier one had no id.
        state.push_line(&start("three"));
        assert_eq!(state.tool_calls(), 3);
        assert!(state.tool_running());
        assert_eq!(state.last_action(), Some("shell: three"));

        // An id-less finish does not close a tool that has an id, and it does not close an
        // older id-less tool while a newer one is open.
        let mut state = StreamState::default();
        state.push_line(&start("temp"));
        state.push_line(
            r#"{"type":"tool_call","subtype":"started","call_id":"real","tool_call":{"shellToolCall":{"args":{"command":"keep"}}}}"#,
        );
        state.push_line(&start("newer"));
        state.push_line(finish);
        assert!(state.tool_running());
        assert_eq!(state.tool_calls(), 3);
        assert_eq!(state.last_action(), Some("shell: keep"));
        state.push_line(finish);
        assert!(state.tool_running());
        assert_eq!(state.tool_calls(), 3);
        assert_eq!(state.last_action(), Some("shell: keep"));
        state.push_line(r#"{"type":"tool_call","subtype":"completed","call_id":"real"}"#);
        assert!(!state.tool_running());
        assert_eq!(state.last_action(), Some("shell: keep"));

        // Only a real tool is open: an id-less finish closes nothing.
        let mut state = StreamState::default();
        state.push_line(
            r#"{"type":"tool_call","subtype":"started","call_id":"real","tool_call":{"readToolCall":{"args":{"path":"src/a.rs"}}}}"#,
        );
        state.push_line(finish);
        assert!(state.tool_running());
        assert_eq!(state.tool_calls(), 1);
        assert_eq!(state.last_action(), Some("read: src/a.rs"));
    }

    #[test]
    fn agy_subagent_step_is_work_in_flight() {
        let active = r#"{"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"subagent","tool_info":{"parameters":{"CommandLine":"investigate"}}}}"#;
        let done = r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"subagent","tool_info":{"parameters":{"CommandLine":"investigate"}}}}"#;
        let other = r#"{"event":"step_update","step_update":{"step_index":4,"state":"ACTIVE","step_type":"system_message"}}"#;
        assert_eq!(
            parse_line(active),
            vec![AgentEvent::ToolStarted {
                id: "3".into(),
                name: "subagent".into(),
                detail: "investigate".into(),
            }]
        );
        assert_eq!(
            parse_line(done),
            vec![
                AgentEvent::ToolStarted {
                    id: "3".into(),
                    name: "subagent".into(),
                    detail: "investigate".into(),
                },
                AgentEvent::ToolFinished { id: "3".into() },
            ]
        );
        assert_eq!(parse_line(other), Vec::<AgentEvent>::new());

        let mut state = StreamState::default();
        state.push_line(active);
        assert!(state.tool_running());
        assert_eq!(state.tool_calls(), 1);
        assert_eq!(state.last_action(), Some("subagent: investigate"));
        state.push_line(other);
        assert!(state.tool_running());
        assert_eq!(state.tool_calls(), 1);
        state.push_line(done);
        assert!(!state.tool_running());
        assert_eq!(state.tool_calls(), 1);
        assert_eq!(state.last_action(), Some("subagent: investigate"));

        // Shows up already finished: still one call, and not left running.
        let mut state = StreamState::default();
        state.push_line(done);
        assert_eq!(state.tool_calls(), 1);
        assert!(!state.tool_running());
        state.push_line(done);
        assert_eq!(state.tool_calls(), 1);

        let error = r#"{"event":"step_update","step_update":{"step_index":3,"state":"ERROR","step_type":"subagent"}}"#;
        let mut state = StreamState::default();
        state.push_line(active);
        state.push_line(error);
        assert!(!state.tool_running());
        assert_eq!(state.tool_calls(), 1);
    }

    #[test]
    fn empty_result_text_falls_back_to_assistant_text_and_retries() {
        let mut state = StreamState::default();
        state.push_line(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"partial"}]}}"#,
        );
        state.push_line(r#"{"type":"retry","message":"rate limit"}"#);
        state.push_line(r#"{"type":"result","is_error":true,"result":""}"#);
        assert_eq!(state.finished(), Some(false));
        assert_eq!(state.final_text(), "partial\nrate limit");

        // A later non-empty result is the answer.
        state.push_line(r#"{"type":"result","is_error":false,"result":"done"}"#);
        assert_eq!(state.finished(), Some(true));
        assert_eq!(state.final_text(), "done");

        let missing = r#"{"event":"result","result":{"status":"ERROR"}}"#;
        let mut state = StreamState::default();
        state.push_line(
            r#"{"event":"step_update","step_update":{"step_type":"agent_response","state":"DONE","text_delta":"partial"}}"#,
        );
        state.push_line(r#"{"type":"retry","message":"again"}"#);
        state.push_line(missing);
        assert_eq!(state.finished(), Some(false));
        assert_eq!(state.final_text(), "partial\nagain");
    }

    #[test]
    fn agy_empty_response_uses_the_error_field() {
        let failed =
            r#"{"event":"result","result":{"status":"ERROR","response":"","error":"boom"}}"#;
        assert_eq!(
            parse_line(failed),
            vec![AgentEvent::Finished {
                ok: false,
                text: "boom".into(),
            }]
        );
        let mut state = StreamState::default();
        state.push_line(
            r#"{"event":"step_update","step_update":{"step_type":"agent_response","state":"ACTIVE","text_delta":"partial"}}"#,
        );
        state.push_line(failed);
        assert_eq!(state.finished(), Some(false));
        assert_eq!(state.final_text(), "boom");

        // No `response` at all: `error` is still the answer, and it wins over assistant text.
        let only_error = r#"{"event":"result","result":{"status":"ERROR","error":"nope"}}"#;
        let mut state = StreamState::default();
        state.push_line(
            r#"{"event":"step_update","step_update":{"step_type":"agent_response","state":"ACTIVE","text_delta":"partial"}}"#,
        );
        state.push_line(only_error);
        assert_eq!(state.final_text(), "nope");

        // A real response wins over `error`.
        let both =
            r#"{"event":"result","result":{"status":"SUCCESS","response":"done","error":"boom"}}"#;
        assert_eq!(
            parse_line(both),
            vec![AgentEvent::Finished {
                ok: true,
                text: "done".into(),
            }]
        );
    }

    #[test]
    fn an_agy_error_message_without_text_shows_until_the_next_tool_call() {
        let silent = r#"{"event":"step_update","step_update":{"step_index":52,"state":"DONE","step_type":"error_message","duration_seconds":0}}"#;
        let tool = r#"{"event":"step_update","step_update":{"step_index":53,"state":"ACTIVE","step_type":"tool","tool_name":"read","tool_info":{"path":"a.rs"}}}"#;
        let mut state = StreamState::default();
        state.push_line(silent);
        assert_eq!(state.last_action(), Some("agy reported an error (no text)"));
        assert!(!state.tool_running());
        assert_eq!(state.main_progress(), 0);
        assert_eq!(state.usage_limit(), None);
        assert_eq!(state.last_retry(), None);
        state.push_line(tool);
        assert!(state.last_action().unwrap().starts_with("read"));
        let spoken = r#"{"event":"step_update","step_update":{"step_index":54,"state":"DONE","step_type":"error_message","message":"server overloaded"}}"#;
        assert_eq!(
            parse_line(spoken),
            vec![AgentEvent::Retry("server overloaded".into())]
        );
    }

    #[test]
    fn an_agy_error_step_and_an_error_object_are_retries() {
        let step = r#"{"event":"step_update","step_update":{"step_index":1,"state":"ERROR","step_type":"error","message":"quota exceeded, resets in 2 hours"}}"#;
        assert_eq!(
            parse_line(step),
            vec![AgentEvent::Retry(
                "quota exceeded, resets in 2 hours".into(),
            )]
        );
        let mut state = StreamState::default();
        state.push_line(step);
        assert!(state.saw_events());
        assert_eq!(state.final_text(), "quota exceeded, resets in 2 hours");
        assert_eq!(state.finished(), None);

        // A tool that ends ERROR is the tool finishing, not the agent's words.
        let tool_error = r#"{"event":"step_update","step_update":{"step_index":1,"state":"ERROR","step_type":"tool","tool_name":"run_command","message":"quota exceeded","tool_info":{"parameters":{"CommandLine":"false"}}}}"#;
        assert_eq!(
            parse_line(tool_error),
            vec![
                AgentEvent::ToolStarted {
                    id: "1".into(),
                    name: "run_command".into(),
                    detail: "false".into(),
                },
                AgentEvent::ToolFinished { id: "1".into() },
            ]
        );

        assert_eq!(
            parse_line(r#"{"type":"error","message":"quota exceeded"}"#),
            vec![AgentEvent::Retry("quota exceeded".into())]
        );
        assert_eq!(
            parse_line(r#"{"type":"error","error":{"message":"try again"}}"#),
            vec![AgentEvent::Retry("try again".into())]
        );
        assert_eq!(
            parse_line(r#"{"error":{"message":"rate limit reached"}}"#),
            vec![AgentEvent::Retry("rate limit reached".into())]
        );
        // A message that is not on an error is not the agent's words.
        assert_eq!(
            parse_line(r#"{"message":"quota exceeded"}"#),
            vec![AgentEvent::Other]
        );
    }

    #[test]
    fn agy_idless_tool_closes_or_counts_once() {
        let active = r#"{"event":"step_update","step_update":{"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"parameters":{"CommandLine":"ls"}}}}"#;
        let done = r#"{"event":"step_update","step_update":{"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{"parameters":{"CommandLine":"ls"}}}}"#;
        let error = r#"{"event":"step_update","step_update":{"state":"ERROR","step_type":"tool","tool_name":"run_command","tool_info":{"parameters":{"CommandLine":"false"}}}}"#;

        assert_eq!(
            parse_line(done),
            vec![AgentEvent::ToolFinished { id: String::new() }]
        );

        let mut state = StreamState::default();
        state.push_line(active);
        assert_eq!(state.tool_calls(), 1);
        assert!(state.tool_running());
        state.push_line(done);
        assert_eq!(state.tool_calls(), 1);
        assert!(!state.tool_running());

        let mut state = StreamState::default();
        state.push_line(active);
        state.push_line(error);
        assert_eq!(state.tool_calls(), 1);
        assert!(!state.tool_running());

        // Two open id-less tools finish newest first without adding calls.
        let mut state = StreamState::default();
        state.push_line(active);
        state.push_line(active);
        state.push_line(done);
        assert_eq!(state.tool_calls(), 2);
        assert!(state.tool_running());
        state.push_line(done);
        assert_eq!(state.tool_calls(), 2);
        assert!(!state.tool_running());

        // Finish without an open id-less tool counts one call and leaves nothing open.
        let mut state = StreamState::default();
        state.push_line(done);
        assert_eq!(state.tool_calls(), 1);
        assert!(!state.tool_running());
        assert_eq!(state.last_action(), Some("run_command: ls"));

        // With a real-id tool open, an unstarted id-less finish keeps `last_action` on it.
        let real = r#"{"event":"step_update","step_update":{"step_index":7,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"parameters":{"Path":"a.rs"}}}}"#;
        let mut state = StreamState::default();
        state.push_line(real);
        state.push_line(done);
        assert_eq!(state.tool_calls(), 2);
        assert!(state.tool_running());
        assert_eq!(state.last_action(), Some("read_file: a.rs"));
    }

    #[test]
    fn agy_tool_only_known_states_change_state() {
        for line in [
            r#"{"event":"step_update","step_update":{"step_index":1,"step_type":"tool","tool_name":"run_command"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"PENDING","step_type":"tool","tool_name":"run_command"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"QUEUED","step_type":"tool","tool_name":"run_command"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"RUNNING","step_type":"tool","tool_name":"run_command"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"","step_type":"tool","tool_name":"run_command"}}"#,
        ] {
            assert_eq!(parse_line(line), Vec::<AgentEvent>::new(), "{line}");
            let mut state = StreamState::default();
            state.push_line(line);
            assert_eq!(state.tool_calls(), 0, "{line}");
            assert!(!state.tool_running(), "{line}");
        }

        let active_lower = r#"{"event":"step_update","step_update":{"step_index":1,"state":"active","step_type":"tool","tool_name":"run_command"}}"#;
        for final_state in ["done", "Error", "FAILED", "cancelled", "Interrupted"] {
            let finish = format!(
                r#"{{"event":"step_update","step_update":{{"step_index":1,"state":"{final_state}","step_type":"tool","tool_name":"run_command"}}}}"#
            );
            let mut state = StreamState::default();
            state.push_line(active_lower);
            assert!(state.tool_running(), "{final_state}");
            state.push_line(&finish);
            assert!(!state.tool_running(), "{final_state}");
            assert_eq!(state.tool_calls(), 1, "{final_state}");

            let mut only_finish = StreamState::default();
            only_finish.push_line(&finish);
            assert!(!only_finish.tool_running(), "{final_state}");
            assert_eq!(only_finish.tool_calls(), 1, "{final_state}");
        }
    }

    #[test]
    fn seen_and_open_tools_are_capped() {
        let mut state = StreamState::default();
        for i in 0..=SEEN_CAP {
            let id = format!("id-{i}");
            state.on_tool_started(id.clone(), "t".into(), String::new(), false);
            state.on_tool_finished(&id);
        }
        assert_eq!(state.seen.len(), SEEN_CAP);
        assert_eq!(state.seen_order.len(), SEEN_CAP);
        assert_eq!(state.tool_calls(), SEEN_CAP + 1);
        // Oldest id was evicted; newest and second-oldest are still deduplicated.
        state.on_tool_started("id-1".into(), "t".into(), String::new(), false);
        state.on_tool_started(format!("id-{SEEN_CAP}"), "t".into(), String::new(), false);
        assert_eq!(state.tool_calls(), SEEN_CAP + 1);
        state.on_tool_started("id-0".into(), "t".into(), String::new(), false);
        assert_eq!(state.tool_calls(), SEEN_CAP + 2);

        let mut state = StreamState::default();
        for i in 0..=OPEN_CAP {
            state.on_tool_started(format!("open-{i}"), "t".into(), String::new(), false);
        }
        assert_eq!(state.open.len(), OPEN_CAP);
        // Oldest open tool was already dropped.
        state.on_tool_finished("open-0");
        assert_eq!(state.open.len(), OPEN_CAP);
        for i in 1..=OPEN_CAP {
            state.on_tool_finished(&format!("open-{i}"));
        }
        assert!(!state.tool_running());
    }

    #[test]
    fn assistant_text_trims_only_past_twice_cap_and_on_read() {
        let mut state = StreamState::default();
        state.add_text(&"a".repeat(TEXT_CAP));
        state.add_text(&"b".repeat(50));
        assert_eq!(state.assistant_chars, TEXT_CAP + 50);
        let read = state.final_text();
        assert_eq!(read.chars().count(), TEXT_CAP);
        assert!(read.ends_with(&"b".repeat(50)));

        state.add_text(&"a".repeat(TEXT_CAP - 50));
        assert_eq!(state.assistant_chars, TEXT_CAP * 2);
        state.add_text("c");
        assert_eq!(state.assistant_chars, TEXT_CAP);
        assert_eq!(state.assistant.chars().count(), TEXT_CAP);
        assert!(state.assistant.ends_with('c'));

        // Multibyte characters use char count, not byte length, so they do not trim early.
        let mut wide = StreamState::default();
        wide.add_text(&"你".repeat(TEXT_CAP));
        wide.add_text(&"你".repeat(5));
        assert_eq!(wide.assistant_chars, TEXT_CAP + 5);
        assert_eq!(wide.final_text().chars().count(), TEXT_CAP);
    }

    #[test]
    fn agy_result_uses_object_error_message() {
        let empty_resp = r#"{"event":"result","result":{"status":"ERROR","response":"","error":{"message":"rate limited"}}}"#;
        assert_eq!(
            parse_line(empty_resp),
            vec![AgentEvent::Finished {
                ok: false,
                text: "rate limited".into(),
            }]
        );
        let missing_resp = r#"{"event":"result","result":{"status":"ERROR","error":{"message":"boom","code":500}}}"#;
        assert_eq!(
            parse_line(missing_resp),
            vec![AgentEvent::Finished {
                ok: false,
                text: "boom".into(),
            }]
        );
        let no_message = r#"{"event":"result","result":{"status":"ERROR","error":{"code":500}}}"#;
        assert_eq!(
            parse_line(no_message),
            vec![AgentEvent::Finished {
                ok: false,
                text: String::new(),
            }]
        );
        let empty_message =
            r#"{"event":"result","result":{"status":"ERROR","error":{"message":""}}}"#;
        assert_eq!(
            parse_line(empty_message),
            vec![AgentEvent::Finished {
                ok: false,
                text: String::new(),
            }]
        );
        let resp_wins = r#"{"event":"result","result":{"status":"SUCCESS","response":"ok","error":{"message":"ignored"}}}"#;
        assert_eq!(
            parse_line(resp_wins),
            vec![AgentEvent::Finished {
                ok: true,
                text: "ok".into(),
            }]
        );
    }

    const CLAUDE: &str = include_str!("../testdata/claude_stream.jsonl");

    #[test]
    fn claude_stream_shows_actions_open_tools_and_the_answer() {
        let mut state = StreamState::default();
        let mut seen = Vec::new();
        for line in lines(CLAUDE) {
            state.push_line(line);
            seen.push((
                state.tool_running(),
                state.last_action().map(str::to_string),
            ));
        }
        let at = |i: usize| (seen[i].0, seen[i].1.as_deref());
        assert_eq!(at(3), (true, Some("Read: /work/a.txt")));
        assert_eq!(at(6), (false, Some("Read: /work/a.txt")));
        assert_eq!(at(7), (true, Some("Bash: sleep 2; echo done")));
        assert_eq!(at(8), (true, Some("Write: /work/b.txt")));
        // Bash is done, Write is still open.
        assert_eq!(at(9), (true, Some("Write: /work/b.txt")));
        assert_eq!(at(10), (false, Some("Write: /work/b.txt")));
        assert_eq!(state.tool_calls(), 3);
        assert_eq!(state.finished(), Some(true));
        assert_eq!(state.final_text(), "Done.");
        assert_eq!(state.usage_limit(), None);
        for line in lines(CLAUDE) {
            if line.contains(r#""type": "rate_limit_event""#)
                || line.contains("task_summary")
                || line.contains("hook_")
                || line.contains("post_turn_summary")
            {
                assert_eq!(parse_line(line), vec![AgentEvent::Other], "{line}");
            }
        }
    }

    #[test]
    fn claude_rate_limit_counts_only_when_rejected() {
        for status in ["allowed", "allowed_warning"] {
            let line = format!(
                r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"{status}","resetsAt":1797991200}}}}"#
            );
            assert_eq!(parse_line(&line), vec![AgentEvent::Other]);
        }
        let mut state = StreamState::default();
        state.push_line(
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1797991200,"rateLimitType":"five_hour"}}"#,
        );
        let limit = state.usage_limit().unwrap();
        assert!(
            limit.starts_with("usage limit reached (five_hour), resets at 20"),
            "{limit}"
        );
        assert_eq!(state.final_text(), limit);
        assert_eq!(state.usage_limit_resets_at(), Some(1_797_991_200));
        // A later rejected event without resetsAt keeps the earlier timestamp.
        state.push_line(r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}"#);
        assert_eq!(state.usage_limit_resets_at(), Some(1_797_991_200));
        assert_eq!(
            parse_line(r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}"#),
            vec![AgentEvent::UsageLimit("usage limit reached".into())]
        );
    }

    #[test]
    fn error_result_text_and_local_time_helpers() {
        let mut state = StreamState::default();
        state.push_line(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"usage limit"}]}}"#,
        );
        assert_eq!(state.error_result_text(), None);
        state.push_line(r#"{"type":"result","subtype":"success","is_error":false,"result":"ok"}"#);
        assert_eq!(state.error_result_text(), None);
        state.push_line(
            r#"{"type":"result","subtype":"error","is_error":true,"result":"hit your weekly limit"}"#,
        );
        assert_eq!(state.error_result_text(), Some("hit your weekly limit"));

        let now = 1_797_991_200;
        let next = next_local_time_unix(now, 21, 0).unwrap();
        assert!(next >= now - RESET_GRACE_SECS && next <= now + 3 * 86_400);
        let hhmm = format_local_hhmm(next).unwrap();
        assert_eq!(hhmm, "21:00");
        assert_eq!(next_local_time_unix(now, 25, 0), None);
    }

    #[test]
    fn last_retry_is_kept_apart_from_assistant_text() {
        let mut state = StreamState::default();
        state.push_line(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"rate limit mentioned"}]}}"#,
        );
        assert_eq!(state.last_retry(), None);
        assert_eq!(state.retry_seq(), 0);
        let progress_before = state.main_progress();
        state.push_line(
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"ERROR","step_type":"error","message":"Individual quota reached. Resets in 2h10m"}}"#,
        );
        assert_eq!(
            state.last_retry(),
            Some("Individual quota reached. Resets in 2h10m")
        );
        let seq_at_limit = state.retry_seq();
        assert_eq!(seq_at_limit, 1);
        // A generic error must not replace a message that named a limit (or bump its seq).
        state.push_line(
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"ERROR","step_type":"error","message":"Agent execution terminated due to error."}}"#,
        );
        assert_eq!(
            state.last_retry(),
            Some("Individual quota reached. Resets in 2h10m")
        );
        assert_eq!(state.retry_seq(), seq_at_limit);
        // A non-limit note ("not your usage limit") must not replace it either.
        state.push_line(
            r#"{"type":"retry","message":"Server is temporarily limiting requests (not your usage limit)"}"#,
        );
        assert_eq!(
            state.last_retry(),
            Some("Individual quota reached. Resets in 2h10m")
        );
        assert_eq!(state.retry_seq(), seq_at_limit);
        // A later message of the main agent means it went on past that error.
        state.push_line(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"still going"}]}}"#,
        );
        assert_eq!(state.last_retry(), None);
        assert!(state.main_progress() > progress_before);
        // A rejected rate_limit_event sets `usage_limit`, not `last_retry`.
        let mut rl_state = StreamState::default();
        rl_state.push_line(
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1797991200}}"#,
        );
        assert!(rl_state.usage_limit().is_some());
        assert_eq!(rl_state.last_retry(), None);
    }

    #[test]
    fn failed_agy_result_prefers_error_over_response_prose() {
        let mut with_error = StreamState::default();
        with_error.push_line(
            r#"{"event":"result","result":{"status":"ERROR","response":"I was writing about rate limit handling","error":{"message":"Individual quota reached"}}}"#,
        );
        assert_eq!(with_error.finished(), Some(false));
        assert_eq!(with_error.final_text(), "Individual quota reached");
        assert_eq!(
            with_error.error_result_text(),
            Some("Individual quota reached")
        );

        let mut prose_only = StreamState::default();
        prose_only.push_line(
            r#"{"event":"result","result":{"status":"ERROR","response":"I was writing about rate limit handling"}}"#,
        );
        assert_eq!(prose_only.finished(), Some(false));
        assert_eq!(
            prose_only.final_text(),
            "I was writing about rate limit handling"
        );
        assert_eq!(prose_only.error_result_text(), None);
    }

    #[test]
    fn usage_limit_clears_on_recovery_but_not_on_subagent_events() {
        let reject = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1797991200}}"#;

        // Allowed and overage rate_limit_event clear it.
        for clear_line in [
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning"}}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","isUsingOverage":true}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"continuing"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}"#,
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"parameters":{"CommandLine":"ls"}}}}"#,
        ] {
            let mut state = StreamState::default();
            state.push_line(reject);
            assert!(state.usage_limit().is_some(), "{clear_line}");
            assert_eq!(state.usage_limit_resets_at(), Some(1_797_991_200));
            state.push_line(clear_line);
            assert_eq!(state.usage_limit(), None, "{clear_line}");
            assert_eq!(state.usage_limit_resets_at(), None, "{clear_line}");
        }

        // Subagent events (Claude parent_tool_use_id and agy step_type: "subagent") do not clear it.
        let mut state = StreamState::default();
        state.push_line(reject);
        state.push_line(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"sub"},{"type":"tool_use","id":"s1","name":"Bash","input":{"command":"ls"}}]},"parent_tool_use_id":"t0"}"#,
        );
        state.push_line(
            r#"{"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"subagent","tool_info":{"parameters":{"CommandLine":"ls"}}}}"#,
        );
        // Nor does Claude Code's own notice about the rejection.
        state.push_line(
            r#"{"type":"assistant","message":{"model":"<synthetic>","content":[{"type":"text","text":"You've hit your limit"}]}}"#,
        );
        assert!(state.usage_limit().is_some());
        assert_eq!(state.usage_limit_resets_at(), Some(1_797_991_200));
    }

    #[test]
    fn next_local_time_respects_grace_window_and_fallback_repeat() {
        use chrono::{LocalResult, NaiveDate, NaiveTime};
        let day = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let target_ts = 1_000_000i64;
        let resolve_single = |ndt: chrono::NaiveDateTime| {
            let days = ndt.date().signed_duration_since(day).num_days();
            let secs = ndt
                .time()
                .signed_duration_since(NaiveTime::from_hms_opt(21, 0, 0).unwrap())
                .num_seconds();
            LocalResult::Single(target_ts + days * 86_400 + secs)
        };
        // 5s past and exactly 15m past stay on today.
        assert_eq!(
            next_local_time_with(target_ts + 5, day, 21, 0, resolve_single),
            Some(target_ts)
        );
        assert_eq!(
            next_local_time_with(target_ts + 900, day, 21, 0, resolve_single),
            Some(target_ts)
        );
        // 15m01s past moves to tomorrow.
        assert_eq!(
            next_local_time_with(target_ts + 901, day, 21, 0, resolve_single),
            Some(target_ts + 86_400)
        );
        // Fall-back night: 01:30 occurs at t1 and t1 + 3600.
        let t1 = 2_000_000i64;
        let t2 = t1 + 3_600;
        let repeat_time = NaiveTime::from_hms_opt(1, 30, 0).unwrap();
        let resolve_fallback = |ndt: chrono::NaiveDateTime| {
            let days = ndt.date().signed_duration_since(day).num_days();
            let secs = ndt.time().signed_duration_since(repeat_time).num_seconds();
            if days == 0 && secs == 0 {
                LocalResult::Ambiguous(t1, t2)
            } else {
                LocalResult::Single(t2 + days * 86_400 + secs)
            }
        };
        assert_eq!(
            next_local_time_with(t1 - 60, day, 1, 30, resolve_fallback),
            Some(t1)
        );
        assert_eq!(
            next_local_time_with(t1 + 60, day, 1, 30, resolve_fallback),
            Some(t1)
        );
        // 20m past the first occurrence picks the second occurrence, not tomorrow.
        assert_eq!(
            next_local_time_with(t1 + 1_200, day, 1, 30, resolve_fallback),
            Some(t2)
        );
        assert_eq!(
            next_local_time_with(t2 + 1_200, day, 1, 30, resolve_fallback),
            Some(t2 + 86_400)
        );
    }

    #[test]
    fn format_local_time_adds_date_only_on_other_days() {
        use chrono::{DateTime, Local};
        let now = 1_797_991_200i64;
        let now_dt = DateTime::from_timestamp(now, 0)
            .unwrap()
            .with_timezone(&Local);
        let same_day = format_local_time(now, now).unwrap();
        assert_eq!(same_day, now_dt.format("%H:%M").to_string());
        let later = now + 2 * 86_400;
        let later_dt = DateTime::from_timestamp(later, 0)
            .unwrap()
            .with_timezone(&Local);
        assert_eq!(
            format_local_time(later, now).unwrap(),
            later_dt.format("%a %m-%d %H:%M").to_string()
        );
        assert_eq!(
            format_local_datetime(now).unwrap(),
            now_dt.format("%a %m-%d %H:%M").to_string()
        );
    }

    #[test]
    fn claude_error_subtypes_and_subagent_text() {
        let mut state = StreamState::default();
        state.push_line(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"inner"},{"type":"tool_use","id":"s1","name":"Bash","input":{"command":"ls"}}]},"parent_tool_use_id":"t0"}"#,
        );
        assert!(state.tool_running());
        assert_eq!(state.final_text(), "");
        state.push_line(r#"{"type":"result","subtype":"error_max_turns","is_error":false}"#);
        assert_eq!(state.finished(), Some(false));
    }

    #[test]
    fn codex_stream_events_status_tools_and_failures() {
        let recorded = [
            r#"{"type":"thread.started","thread_id":"01a2a9f8-ac38-7822-b232-dd331c28e072"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.completed","item":{"id":"item_0","type":"reasoning","text":"**Looking at the repo**"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"I will write the file."}}"#,
            r#"{"type":"item.started","item":{"id":"item_2","type":"command_execution","command":"/bin/bash -lc 'echo good > f && cat f'","aggregated_output":"","exit_code":null,"status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_2","type":"command_execution","command":"/bin/bash -lc 'echo good > f && cat f'","aggregated_output":"good\n","exit_code":0,"status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_3","type":"command_execution","command":"/bin/bash -lc false","aggregated_output":"","exit_code":1,"status":"failed"}}"#,
            r#"{"type":"item.started","item":{"id":"item_0","type":"file_change","changes":[{"path":"/w/f","kind":"add"}],"status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_0","type":"file_change","changes":[{"path":"/w/f","kind":"add"}],"status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_6","type":"agent_message","text":"Wrote f.\n\nAll done."}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":500,"cached_input_tokens":0,"output_tokens":100,"reasoning_output_tokens":0}}"#,
        ];

        assert_eq!(
            parse_line(recorded[0]),
            vec![AgentEvent::Started { model: None }]
        );
        assert!(parse_line(recorded[1]).is_empty());
        assert!(parse_line(recorded[2]).is_empty());
        assert_eq!(
            parse_line(recorded[3]),
            vec![AgentEvent::Text("I will write the file.".into())]
        );
        assert_eq!(
            parse_line(r#"{"type":"mystery.event"}"#),
            vec![AgentEvent::Other]
        );

        let mut state = StreamState::default();
        state.in_worktree("/w");
        state.push_line(recorded[0]);
        state.push_line(recorded[1]);
        state.push_line(recorded[2]);
        assert!(state.saw_events());
        assert_eq!(state.final_text(), "");
        assert_eq!(state.tool_calls(), 0);
        state.push_line(recorded[3]);
        assert_eq!(state.final_text(), "I will write the file.");
        state.push_line(recorded[4]);
        assert!(state.tool_running());
        assert_eq!(state.tool_calls(), 1);
        assert_eq!(state.last_action(), Some("shell: echo good > f && cat f"));
        state.push_line(recorded[5]);
        assert!(!state.tool_running());
        assert_eq!(state.tool_calls(), 1);
        state.push_line(recorded[6]);
        assert!(!state.tool_running());
        assert_eq!(state.tool_calls(), 2);
        assert_eq!(state.last_action(), Some("shell: false"));
        state.push_line(recorded[7]);
        assert!(state.tool_running());
        assert_eq!(state.tool_calls(), 3);
        assert_eq!(state.last_action(), Some("edit: f"));
        state.push_line(recorded[8]);
        assert!(!state.tool_running());
        assert_eq!(state.tool_calls(), 3);
        state.push_line(recorded[9]);
        state.push_line(recorded[10]);
        assert_eq!(state.finished(), Some(true));
        assert!(!state.tool_running());
        assert_eq!(state.final_text(), "Wrote f.\n\nAll done.");

        // Multi-file edit, other/unknown item types, shell wrapper quoting, and open command.
        let mut s = StreamState::default();
        s.in_worktree("/w");
        s.push_line(r#"{"type":"item.completed","item":{"id":"fc","type":"file_change","changes":[{"path":"/w/a.rs","kind":"edit"},{"path":"/w/b.rs","kind":"edit"},{"path":"/w/c.rs","kind":"add"}]}}"#);
        assert_eq!(s.last_action(), Some("edit: a.rs +2 more"));
        s.push_line(r#"{"type":"item.completed","item":{"id":"m1","type":"mcp_tool_call","server":"fs","tool":"read"}}"#);
        assert_eq!(s.last_action(), Some("mcp_tool_call: fs.read"));
        s.push_line(r#"{"type":"item.completed","item":{"id":"w1","type":"web_search","query":"rust clap"}}"#);
        assert_eq!(s.last_action(), Some("web_search: rust clap"));
        assert!(!s.tool_running());
        // Codex keeps `todo_list` open for the whole turn, so it must not count as a running tool.
        s.push_line(r#"{"type":"item.started","item":{"id":"t1","type":"todo_list"}}"#);
        assert!(!s.tool_running());
        assert_eq!(s.last_action(), Some("web_search: rust clap"));
        s.push_line(r#"{"type":"item.completed","item":{"id":"t1","type":"todo_list"}}"#);
        assert!(!s.tool_running());
        assert_eq!(s.last_action(), Some("web_search: rust clap"));
        s.push_line(r#"{"type":"item.completed","item":{"id":"u1","type":"future_item"}}"#);
        assert_eq!(s.last_action(), Some("future_item"));
        assert_eq!(s.tool_calls(), 4);
        s.push_line(r#"{"type":"item.completed","item":{"id":"e1","type":"error","message":"ignored notice"}}"#);
        assert_eq!(s.tool_calls(), 4);
        s.push_line(r#"{"type":"item.started","item":{"id":"c1","type":"command_execution","command":"/bin/zsh -lc 'echo '\\''hi'\\'''"}}"#);
        assert_eq!(s.last_action(), Some("shell: echo 'hi'"));
        s.push_line(r#"{"type":"item.started","item":{"id":"c2","type":"command_execution","command":"/bin/bash -lc 'a' 'b'"}}"#);
        assert_eq!(s.last_action(), Some("shell: /bin/bash -lc 'a' 'b'"));
        // `c1` and `c2` are still open when `turn.completed` arrives.
        assert!(s.tool_running());
        s.push_line(recorded[10]);
        assert!(!s.tool_running());
        assert_eq!(s.finished(), Some(true));

        // Failure lines recorded from codex-cli 0.138.0.
        let err_401 = r#"{"type":"error","message":"Reconnecting... 2/5 (unexpected status 401 Unauthorized: Missing bearer or basic authentication in header, url: https://api.openai.com/v1/responses, cf-ray: a6f2-YUL, request id: req_b6)"}"#;
        let err_limit = r#"{"type":"error","message":"You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/codex/settings/usage to purchase more credits or try again at Dec 25th, 2026 12:53 AM."}"#;
        let fail_limit = r#"{"type":"turn.failed","error":{"message":"You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/codex/settings/usage to purchase more credits or try again at Dec 25th, 2026 12:53 AM."}}"#;
        let fail_429 = r#"{"type":"turn.failed","error":{"message":"exceeded retry limit, last status: 429 Too Many Requests"}}"#;
        let fail_json = r#"{"type":"turn.failed","error":{"message":"{\"error\": {\"type\": \"invalid_request_error\", \"code\": \"model_not_found\", \"message\": \"The 'nope' model is not supported when using Codex with a ChatGPT account.\"}}"}}"#;

        assert!(matches!(
            parse_line(err_401).as_slice(),
            [AgentEvent::Retry(m)] if m.contains("401 Unauthorized")
        ));
        assert!(matches!(
            parse_line(err_limit).as_slice(),
            [AgentEvent::Retry(m)] if m.contains("usage limit")
        ));

        let mut f = StreamState::default();
        f.push_line(fail_limit);
        assert_eq!(f.finished(), Some(false));
        assert!(usage_limit_line(f.error_result_text().unwrap()).is_some());

        let mut f429 = StreamState::default();
        f429.push_line(fail_429);
        assert_eq!(f429.finished(), Some(false));
        assert_eq!(
            f429.error_result_text(),
            Some("exceeded retry limit, last status: 429 Too Many Requests")
        );

        let mut fj = StreamState::default();
        fj.push_line(fail_json);
        assert_eq!(fj.finished(), Some(false));
        assert_eq!(
            fj.final_text(),
            "The 'nope' model is not supported when using Codex with a ChatGPT account."
        );
        assert_eq!(
            fj.error_result_text(),
            Some("The 'nope' model is not supported when using Codex with a ChatGPT account.")
        );
    }
}
