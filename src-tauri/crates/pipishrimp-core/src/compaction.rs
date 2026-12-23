//! Context compaction: token estimation, context-window table, the persisted
//! compaction marker, cut-point selection and the summarisation call.
//!
//! The store always keeps the original messages. A compaction is recorded as
//! one extra `system`-role message (see [`CompactionMarker`]) saying "the
//! first N stored messages are summarised by this text"; model requests are
//! built from [`SessionContext::view`], which swaps that prefix for a single
//! synthetic user message. See docs/design/core-protocol.md section 7.

use crate::orchestrator::prompts::{RESULTS_PREAMBLE, TOOL_CANCEL, TOOL_SPAWN, TOOL_WAIT};
use crate::traits::*;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

/// Prefix of the content of a persisted compaction marker message.
pub const MARKER_PREFIX: &str = "__PIPI_COMPACTION__:";
/// First line of the synthetic summary message sent to the model.
pub const SUMMARY_HEADER: &str =
    "[Conversation summary: earlier messages were compacted to save context]";
/// Replacement for a dropped tool-result body.
pub const TOOL_PLACEHOLDER: &str = "[tool output omitted to save context]";

/// Starts a message the user sent while a tool round ran (`turn.inject`), appended to the
/// round's last result. It is the user's, not tool output: masking and summaries keep it.
pub const INJECTED_MARKER: &str = "\n\n[pipishrimp: the user wrote while you were working:]\n";

/// A tool result's injected user message (with its marker), or "".
fn injected_part(content: &str) -> &str {
    content.find(INJECTED_MARKER).map_or("", |i| &content[i..])
}

/// The call the tool result at `msgs[i]` answers. Only the assistant message directly preceding
/// its result block counts: providers may reuse call ids across turns.
fn answered_call(msgs: &[ChatMessage], i: usize) -> Option<&pipishrimp_protocol::ToolCall> {
    let id = msgs[i].tool_call_id.as_deref()?;
    let owner = msgs[..i].iter().rev().find(|m| m.role != Role::Tool)?;
    owner.tool_calls.iter().find(|c| c.id == id)
}

/// Whether the tool result at `msgs[i]` may be replaced by a placeholder. A `spawn_agent` result
/// may not: it is short and holds the worker's id.
pub(crate) fn is_maskable(msgs: &[ChatMessage], i: usize) -> bool {
    let m = &msgs[i];
    m.role == Role::Tool
        && (m.content.len() > TOOL_PLACEHOLDER.len() || !m.images.is_empty())
        && answered_call(msgs, i).is_none_or(|c| c.name != TOOL_SPAWN)
}

/// Tools that change something: the placeholder must not ask for them to be run again.
const CHANGING_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "create_directory",
    "ssh_exec",
    "ssh_upload_file",
    TOOL_SPAWN,
    TOOL_CANCEL,
];

/// What replaces an old tool output in the request: which call it was, so the model can run it
/// again when it still needs the result (and running it again does no harm).
pub fn masked_placeholder(tool: &str, arguments: &str) -> String {
    if tool == TOOL_WAIT {
        // `wait_agents` hands each report out once.
        return "[worker reports omitted to save context; call agent_status to read them again]"
            .to_string();
    }
    let hint = serde_json::from_str::<serde_json::Value>(arguments)
        .ok()
        .and_then(|v| {
            ["path", "command", "pattern", "query", "url", "name"]
                .iter()
                .find_map(|k| v.get(*k).and_then(|x| x.as_str()).map(str::to_string))
        })
        .map(|h| {
            let one: String = h.split_whitespace().collect::<Vec<_>>().join(" ");
            if one.chars().count() > 80 {
                format!(" {}...", one.chars().take(77).collect::<String>())
            } else {
                format!(" {one}")
            }
        })
        .unwrap_or_default();
    let again = if CHANGING_TOOLS.contains(&tool) {
        ""
    } else {
        "; run it again if you still need it"
    };
    format!("[output of {tool}{hint} omitted to save context{again}]")
}
/// Images (tool screenshots) kept in a model request, newest first.
pub const MAX_IMAGES_IN_VIEW: usize = 4;
/// Appended to a tool result whose image was dropped by that limit.
pub const IMAGE_DROPPED_NOTE: &str = "[image no longer shown to save context]";
/// Rough cost of one image: a 1280x800 screenshot is ~1.4k tokens on most providers.
pub const IMAGE_TOKENS: u64 = 1_600;
/// Upper bound on the stored/sent summary text.
pub const MAX_SUMMARY_CHARS: usize = 24_000;
/// Ends a stored summary that ran into the output limit even when asked to be short.
pub const SUMMARY_CUT_NOTE: &str =
    "[summary was cut off at the output limit; its last sections may be incomplete]";
/// Added to the summary request after a reply that was cut.
const SHORTER_SUMMARY_PROMPT: &str = "\n\nAn earlier attempt at this summary was cut off at the \
output limit. Write a much shorter one, under 600 words, and put the sections \"User preferences \
and constraints\" and \"Open TODOs and next steps\" first.";
/// Fallback context window for models not in the table.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;

/// System prompt of the summarisation call.
pub const SUMMARY_SYSTEM_PROMPT: &str = "You compress the earlier part of a coding-agent \
conversation into a structured summary so the agent can continue the work without the original \
messages. Be factual and specific; never invent details. Do not call tools. Keep the whole \
summary under 1500 words.";

#[derive(Debug, Clone)]
pub struct CompactionConfig {
    pub enabled: bool,
    /// Compact when the estimate exceeds `window * threshold_ratio - reserve_tokens`.
    pub threshold_ratio: f64,
    /// Tokens kept free for the model's response.
    pub reserve_tokens: u64,
    /// Share of the window kept verbatim (most recent messages).
    pub keep_recent_ratio: f64,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_ratio: 0.8,
            reserve_tokens: 8192,
            keep_recent_ratio: 0.25,
        }
    }
}

impl CompactionConfig {
    pub fn threshold(&self, window: u64) -> u64 {
        ((window as f64 * self.threshold_ratio) as u64).saturating_sub(self.reserve_tokens)
    }
    /// The request must never exceed this (window minus the response reserve).
    pub fn hard_limit(&self, window: u64) -> u64 {
        window.saturating_sub(self.reserve_tokens)
    }
    pub fn keep_budget(&self, window: u64) -> u64 {
        (window as f64 * self.keep_recent_ratio) as u64
    }
}

// ---------------------------------------------------------------- estimation

/// One token each: CJK ideographs (with extensions), kana and hangul.
fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x11FF | 0x3000..=0x30FF | 0x3130..=0x318F | 0x31F0..=0x31FF
        | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xA960..=0xA97F | 0xAC00..=0xD7AF
        | 0xD7B0..=0xD7FF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF | 0x1AFF0..=0x1B16F
        | 0x20000..=0x3FFFF)
}

/// Joiner, variation selector or skin tone. The base emoji already costs two tokens.
fn is_emoji_joiner(cp: u32) -> bool {
    matches!(cp, 0x200D | 0x20E3 | 0xFE0E | 0xFE0F | 0x1F3FB..=0x1F3FF)
}

fn is_emoji(cp: u32) -> bool {
    matches!(cp, 0x2600..=0x27BF | 0x1F000..=0x1FAFF)
}

/// Rough token count for compaction budgets. ASCII stays about 4 characters per
/// token (ceiling). CJK, kana and hangul are about one each; other non-ASCII
/// letters (Cyrillic, Arabic, …) about one per two characters; an emoji about
/// two. A single chars/4 rule makes a Chinese session look far smaller than it
/// is, so compaction starts too late.
pub fn estimate_text_tokens(s: &str) -> u64 {
    let (mut cjk, mut letters, mut emoji, mut other) = (0u64, 0u64, 0u64, 0u64);
    for c in s.chars() {
        let cp = c as u32;
        // A joiner, variation selector or skin tone belongs to the emoji it modifies.
        if is_emoji_joiner(cp) {
            continue;
        }
        if is_cjk(c) {
            cjk += 1;
        } else if is_emoji(cp) {
            emoji += 1;
        } else if !c.is_ascii() && c.is_alphabetic() {
            letters += 1;
        } else {
            other += 1;
        }
    }
    cjk + emoji * 2 + letters.div_ceil(2) + other.div_ceil(4)
}

pub fn estimate_message_tokens(m: &ChatMessage) -> u64 {
    let mut n = 4 + estimate_text_tokens(&m.content) + IMAGE_TOKENS * m.images.len() as u64;
    for c in &m.tool_calls {
        n += 8 + estimate_text_tokens(&c.name) + estimate_text_tokens(&c.arguments);
    }
    n
}

pub fn estimate_messages_tokens(ms: &[ChatMessage]) -> u64 {
    ms.iter().map(estimate_message_tokens).sum()
}

/// Tokens of everything but the messages: system prompt and tool specs.
pub fn estimate_overhead_tokens(system: Option<&str>, tools: &[ToolSpec]) -> u64 {
    let mut n = system.map_or(0, estimate_text_tokens);
    for t in tools {
        n += 8
            + estimate_text_tokens(&t.name)
            + estimate_text_tokens(&t.description)
            + estimate_text_tokens(&t.input_schema.to_string());
    }
    n
}

/// Context window (tokens) of a model; conservative for unknown ones.
pub fn context_window_for_model(model: Option<&str>) -> u64 {
    let m = model.unwrap_or_default().to_ascii_lowercase();
    let has = |s: &str| m.contains(s);
    if has("claude") {
        200_000
    } else if has("gemini") || has("gpt-4.1") {
        1_000_000
    } else if has("gpt-5") {
        400_000
    } else if has("gpt-3.5") {
        16_000
    } else if [
        "gpt-4o",
        "gpt-4-turbo",
        "deepseek",
        "qwen",
        "llama",
        "kimi",
        "moonshot",
    ]
    .iter()
    .any(|k| has(k))
    {
        128_000
    } else {
        DEFAULT_CONTEXT_WINDOW
    }
}

// -------------------------------------------------------------------- marker

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CompactionMarker {
    /// Number of stored (non-marker) messages, counted from the start of the
    /// session, that `summary` covers.
    pub summarized_messages: usize,
    pub summary: String,
    pub before_tokens: u64,
    pub after_tokens: u64,
}

impl CompactionMarker {
    pub fn to_message(&self) -> ChatMessage {
        let json = serde_json::to_string(self).unwrap_or_default();
        ChatMessage {
            role: Role::System,
            ..ChatMessage::user(format!("{MARKER_PREFIX}{json}"))
        }
    }

    pub fn parse(m: &ChatMessage) -> Option<Self> {
        if m.role != Role::System {
            return None;
        }
        serde_json::from_str(m.content.strip_prefix(MARKER_PREFIX)?).ok()
    }

    pub fn summary_message(&self) -> ChatMessage {
        ChatMessage::user(format!("{SUMMARY_HEADER}\n\n{}", self.summary))
    }
}

pub fn is_marker_message(m: &ChatMessage) -> bool {
    m.role == Role::System && m.content.starts_with(MARKER_PREFIX)
}

/// How the note about an `/undo` starts (stored as a user-role message).
pub const UNDO_NOTE_PREFIX: &str = "[pipishrimp note] The user undid the file changes";

/// Stored after a turn the user cancelled, so that the next request does not take the stopped
/// message for one still open.
pub const STOPPED_NOTE: &str = "[pipishrimp note] The user stopped the turn above before it was \
finished. Do not go on with it unless a later message asks for it.";

/// Whether a user-role message with this text is a note of the application, not the user's words.
pub fn is_note_text(content: &str) -> bool {
    content == STOPPED_NOTE || content.starts_with(UNDO_NOTE_PREFIX)
}

fn is_note(m: &ChatMessage) -> bool {
    m.role == Role::User && is_note_text(&m.content)
}

/// Stored messages without compaction markers and application notes (what a UI should show).
pub fn visible_messages(stored: Vec<ChatMessage>) -> Vec<ChatMessage> {
    stored
        .into_iter()
        .filter(|m| !is_marker_message(m) && !is_note(m))
        .collect()
}

/// Stands in for an assistant message whose tool calls were all lost (it had no text of its own).
pub const INTERRUPTED_NOTE: &str =
    "[pipishrimp: this turn was interrupted while its tool calls ran; they have no results.]";

/// Stands in for an empty reply that was stored (an older version did).
pub const EMPTY_REPLY_NOTE: &str = "[pipishrimp: the model replied with nothing here.]";

/// A tool call without a stored result (a hard kill, a closed terminal, a power cut while the tool
/// ran) makes every provider refuse the whole history, for good. Drop such calls from their
/// assistant message when the history is loaded. Nothing is inserted, so the number of messages
/// and every index into them (the compaction marker's count among them) stay what was stored; the
/// stored rows are not touched. A call counts as answered only by the results that directly
/// follow its own assistant message: some providers reuse ids (`call_0`) from turn to turn.
fn repair_unanswered_calls(raw: &mut [ChatMessage]) {
    for i in 0..raw.len() {
        if raw[i].role != Role::Assistant {
            continue;
        }
        if raw[i].tool_calls.is_empty() {
            if raw[i].content.trim().is_empty() {
                raw[i].content = EMPTY_REPLY_NOTE.to_string();
            }
            continue;
        }
        let mut answered = std::collections::HashSet::new();
        let mut j = i + 1;
        while j < raw.len() && raw[j].role == Role::Tool {
            if let Some(id) = &raw[j].tool_call_id {
                answered.insert(id.clone());
            }
            j += 1;
        }
        if raw[i].tool_calls.iter().all(|c| answered.contains(&c.id)) {
            continue;
        }
        raw[i].tool_calls.retain(|c| answered.contains(&c.id));
        if raw[i].tool_calls.is_empty() && raw[i].content.trim().is_empty() {
            raw[i].content = INTERRUPTED_NOTE.to_string();
        }
    }
}

/// The session's messages plus the active compaction (last marker wins).
#[derive(Debug, Clone, Default)]
pub struct SessionContext {
    /// Every stored message except markers.
    pub raw: Vec<ChatMessage>,
    pub marker: Option<CompactionMarker>,
}

impl SessionContext {
    pub fn from_stored(stored: Vec<ChatMessage>) -> Self {
        let mut marker = None;
        let mut raw = Vec::with_capacity(stored.len());
        for m in stored {
            if is_marker_message(&m) {
                if let Some(mk) = CompactionMarker::parse(&m) {
                    marker = Some(mk);
                }
            } else {
                raw.push(m);
            }
        }
        repair_unanswered_calls(&mut raw);
        Self { raw, marker }
    }

    /// Index into `raw` where the un-summarised tail starts.
    pub fn live_start(&self) -> usize {
        self.marker
            .as_ref()
            .map_or(0, |m| m.summarized_messages.min(self.raw.len()))
    }

    pub fn live(&self) -> &[ChatMessage] {
        &self.raw[self.live_start()..]
    }

    /// The messages to send to the model. Tool results at raw index
    /// `< trunc_upto` are replaced by [`TOOL_PLACEHOLDER`]; only the newest
    /// [`MAX_IMAGES_IN_VIEW`] images stay.
    pub fn view(&self, trunc_upto: usize) -> Vec<ChatMessage> {
        let start = self.live_start();
        let mut out = Vec::with_capacity(self.raw.len() - start + 1);
        if let Some(m) = &self.marker {
            out.push(m.summary_message());
        }
        let mut images_kept = vec![0; self.raw.len()];
        let mut budget = MAX_IMAGES_IN_VIEW;
        for i in (start..self.raw.len()).rev() {
            images_kept[i] = self.raw[i].images.len().min(budget);
            budget -= images_kept[i];
        }
        for (i, m) in self.raw.iter().enumerate().skip(start) {
            if i < trunc_upto && is_maskable(&self.raw, i) {
                let mut t = m.clone();
                let placeholder = match answered_call(&self.raw, i) {
                    Some(c) => masked_placeholder(&c.name, &c.arguments),
                    None => TOOL_PLACEHOLDER.into(),
                };
                t.content = format!("{placeholder}{}", injected_part(&m.content));
                t.images.clear();
                out.push(t);
            } else if images_kept[i] < m.images.len() {
                let mut t = m.clone();
                t.images.truncate(images_kept[i]);
                t.content = format!("{}\n{IMAGE_DROPPED_NOTE}", t.content);
                out.push(t);
            } else {
                out.push(m.clone());
            }
        }
        out
    }
}

// ----------------------------------------------------------------- cut point

/// Choose where the kept tail starts inside `live` (messages `[cut..]` stay
/// verbatim, `[..cut]` get summarised). Never returns an index pointing at a
/// tool result, so an assistant `tool_calls` message and its results are never
/// separated. A round is normally kept whole when the budget ends inside it; one that makes
/// the tail more than twice the budget is summarised instead, if a later message can start
/// the tail. `None` when there is nothing to summarise.
pub fn choose_cut(live: &[ChatMessage], keep_budget: u64) -> Option<usize> {
    let cut = choose_cut_anywhere(live, keep_budget)?;
    if live[cut].content != STOPPED_NOTE {
        return Some(cut);
    }
    // The note speaks of the turn above it, so the tail cannot start with it: summarise it with
    // that turn, or, when nothing follows it, keep the turn's end too.
    if cut + 1 < live.len() {
        return Some(cut + 1);
    }
    let mut b = cut.checked_sub(1)?;
    while b > 0 && live[b].role == Role::Tool {
        b -= 1;
    }
    (b >= 1).then_some(b)
}

fn choose_cut_anywhere(live: &[ChatMessage], keep_budget: u64) -> Option<usize> {
    let len = live.len();
    if len < 2 {
        return None;
    }
    let mut acc = 0u64;
    let mut idx = len;
    while idx > 0 {
        let t = estimate_message_tokens(&live[idx - 1]);
        if acc + t > keep_budget && idx < len {
            break;
        }
        acc += t;
        idx -= 1;
    }
    // Move back (keep more) to the assistant message owning these tool results.
    let mut b = idx;
    while b > 0 && b < len && live[b].role == Role::Tool {
        b -= 1;
    }
    if b >= 1 && b < len {
        if b < idx && estimate_messages_tokens(&live[b..]) > keep_budget.saturating_mul(2) {
            if let Some(after) = (idx..len).find(|&i| live[i].role != Role::Tool) {
                return Some(after);
            }
        }
        return Some(b);
    }
    // Otherwise forward (keep less) to the first non-tool message.
    let mut f = idx.max(1);
    while f < len && live[f].role == Role::Tool {
        f += 1;
    }
    (f >= 1 && f < len).then_some(f)
}

// ------------------------------------------------------------ summarisation

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max).collect();
    format!("{head}...[truncated {} chars]", s.chars().count() - max)
}

/// Like [`truncate_chars`], but keeps the end too: that is where a long request or report puts
/// its last requirements or open questions.
fn truncate_middle(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let tail = max / 3;
    let head: String = s.chars().take(max - tail).collect();
    let end: String = s.chars().skip(n - tail).collect();
    format!("{head}...[truncated {} chars]...{end}", n - max)
}

/// Like [`truncate_middle`], but with two thirds of the room for the end.
fn truncate_keeping_end(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let head_len = max / 3;
    let head: String = s.chars().take(head_len).collect();
    let end: String = s.chars().skip(n - (max - head_len)).collect();
    format!("{head}...[truncated {} chars]...{end}", n - max)
}

/// An `execute_command` result cut to about `cap` characters: the status fields whole, stderr and
/// stdout each capped on their own (a failure is usually printed last in either). Notes that
/// follow the JSON are kept. `None` when `output` is not such a result.
fn render_command_result(output: &str, cap: usize) -> Option<String> {
    let mut values = serde_json::Deserializer::from_str(output).into_iter::<serde_json::Value>();
    let value = values.next()?.ok()?;
    let notes = output[values.byte_offset()..].trim();
    let o = value.as_object()?;
    o.get("exit_code")?;
    let text = |k: &str| o.get(k).and_then(|v| v.as_str()).unwrap_or_default();
    let mut out = ["status", "exit_code", "timed_out", "output_truncated"]
        .iter()
        .filter_map(|k| {
            let v = o.get(*k)?;
            let v = v.as_str().map_or_else(|| v.to_string(), str::to_string);
            Some(format!("{k}: {v}"))
        })
        .collect::<Vec<_>>()
        .join(", ");
    let (stderr, stdout) = (text("stderr"), text("stdout"));
    let notes = truncate_middle(notes, cap / 5);
    let room = cap.saturating_sub(out.chars().count() + notes.chars().count());
    // Half each; what a short stream does not need goes to the other.
    let err_room = (room / 2).max(room.saturating_sub(stdout.chars().count()));
    let err_used = stderr.chars().count().min(err_room);
    for (name, body, max) in [
        ("stderr", stderr, err_room),
        ("stdout", stdout, room.saturating_sub(err_used)),
    ] {
        if !body.is_empty() {
            out.push_str(&format!("\n{name}:\n{}", truncate_keeping_end(body, max)));
        }
    }
    if !notes.is_empty() {
        out.push('\n');
        out.push_str(&notes);
    }
    Some(out)
}

/// Cap each `<agent-result>` block on its own, so one long report does not crowd out the rest
/// (worker text cannot contain the tag: see `escape_result`).
fn cap_reports(s: &str, cap: usize) -> String {
    let mut starts: Vec<usize> = vec![0];
    starts.extend(s.match_indices("<agent-result ").map(|(i, _)| i));
    starts.push(s.len());
    starts
        .windows(2)
        .map(|w| s[w[0]..w[1]].trim_end())
        .filter(|part| !part.is_empty())
        .map(|part| truncate_middle(part, cap.min(3000)))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// A user message that starts with auto-delivered worker results: the results, then what the
/// user wrote.
fn split_results(content: &str) -> (&str, &str) {
    const CLOSE: &str = "</agent-result>";
    if !content.starts_with(RESULTS_PREAMBLE) {
        return ("", content);
    }
    let mut end = RESULTS_PREAMBLE.len();
    loop {
        let rest = content[end..].trim_start();
        match rest.find(CLOSE) {
            Some(i) if rest.starts_with("<agent-result ") => {
                end = content.len() - rest.len() + i + CLOSE.len();
            }
            _ => break,
        }
    }
    (&content[..end], content[end..].trim_start())
}

/// Plain-text rendering of messages for the summariser. `user_cap` limits the user's own words,
/// `per_msg_cap` everything else.
pub fn render_transcript(msgs: &[ChatMessage], user_cap: usize, per_msg_cap: usize) -> String {
    let mut out = String::new();
    for (i, m) in msgs.iter().enumerate() {
        match m.role {
            Role::User if is_note(m) => out.push_str(&format!("{}\n\n", m.content)),
            Role::User => {
                let (reports, words) = split_results(&m.content);
                if !reports.is_empty() {
                    out.push_str(&format!(
                        "[worker results]\n{}\n\n",
                        cap_reports(reports, per_msg_cap)
                    ));
                }
                if reports.is_empty() || !words.is_empty() {
                    out.push_str(&format!("[user]\n{}\n\n", truncate_middle(words, user_cap)));
                }
            }
            Role::System => {}
            Role::Assistant => {
                out.push_str("[assistant]\n");
                if !m.content.is_empty() {
                    out.push_str(&truncate_chars(&m.content, per_msg_cap));
                    out.push('\n');
                }
                for c in &m.tool_calls {
                    out.push_str(&format!(
                        "[tool_call {}] {}\n",
                        c.name,
                        truncate_chars(&c.arguments, per_msg_cap.min(600))
                    ));
                }
                out.push('\n');
            }
            Role::Tool => {
                let injected = injected_part(&m.content);
                let output = &m.content[..m.content.len() - injected.len()];
                let tool = answered_call(msgs, i).map(|c| c.name.as_str());
                let cap = per_msg_cap.min(1500);
                let body = if tool == Some(TOOL_WAIT) {
                    cap_reports(output, per_msg_cap)
                } else {
                    (tool == Some("execute_command"))
                        .then(|| render_command_result(output, cap))
                        .flatten()
                        .unwrap_or_else(|| truncate_middle(output, cap))
                };
                out.push_str(&format!(
                    "[tool_result{}]\n{body}\n\n",
                    if m.is_error { " (error)" } else { "" },
                ));
                if !injected.is_empty() {
                    // The user's words, whole.
                    out.push_str(&format!(
                        "[user, while the tools ran]\n{}\n\n",
                        injected[INJECTED_MARKER.len()..].trim()
                    ));
                }
            }
        }
    }
    out
}

/// Render so the transcript fits `max_chars`: shrink the other messages' caps, then the user's
/// own words, then drop the oldest part.
fn fit_transcript(msgs: &[ChatMessage], max_chars: usize) -> String {
    const WHOLE: usize = usize::MAX;
    for (user_cap, cap) in [
        (WHOLE, 4000),
        (WHOLE, 1000),
        (WHOLE, 300),
        (4000, 300),
        (1000, 300),
        (300, 300),
    ] {
        let t = render_transcript(msgs, user_cap, cap);
        if t.len() <= max_chars {
            return t;
        }
    }
    let t = render_transcript(msgs, 300, 300);
    let mut start = t.len() - max_chars;
    while !t.is_char_boundary(start) {
        start += 1;
    }
    format!(
        "[earlier part of the conversation omitted]\n{}",
        &t[start..]
    )
}

pub fn build_summary_prompt(
    previous: Option<&str>,
    to_summarize: &[ChatMessage],
    instructions: Option<&str>,
    window: u64,
) -> String {
    // Leave room for the instructions and the answer; ~3 chars per token to be safe.
    let max_chars = ((window as f64 * 0.6) as usize).saturating_mul(3).max(2000);
    let mut p = String::new();
    p.push_str(
        "Summarise the conversation below so work can continue without it. Use exactly these \
sections (write \"none\" when empty):\n\
## Goal and decisions\n## Files created or changed\n## Commands run and results\n\
## Important findings and errors\n## Open TODOs and next steps\n## User preferences and constraints\n\n",
    );
    if let Some(i) = instructions.map(str::trim).filter(|i| !i.is_empty()) {
        p.push_str(&format!("Extra focus requested by the user: {i}\n\n"));
    }
    if let Some(prev) = previous {
        p.push_str(&format!(
            "<previous-summary>\n{prev}\n</previous-summary>\n(Merge it with the new messages.)\n\n"
        ));
    }
    p.push_str("<conversation>\n");
    p.push_str(&fit_transcript(to_summarize, max_chars));
    p.push_str("</conversation>");
    p
}

#[derive(Debug)]
pub enum CompactError {
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for CompactError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompactError::Cancelled => write!(f, "cancelled"),
            CompactError::Failed(e) => write!(f, "{e}"),
        }
    }
}

pub struct CompactParams<'a> {
    pub llm: &'a dyn LlmClient,
    pub model: Option<String>,
    pub provider: Option<pipishrimp_protocol::ProviderConfig>,
    pub window: u64,
    pub config: &'a CompactionConfig,
    /// Tokens of system prompt + tool specs (for the before/after figures).
    pub overhead_tokens: u64,
    /// Raw index below which tool results are already masked by placeholders.
    pub trunc_upto: usize,
    /// Keep at most this share of the current live tokens verbatim (manual
    /// compaction summarises roughly the older half).
    pub keep_cap_ratio: Option<f64>,
    pub instructions: Option<String>,
    pub cancel: CancellationToken,
}

/// One summary call: the reply's text and why it ended early, if it did.
async fn request_summary(
    llm: &dyn LlmClient,
    request: ChatRequest,
    cancel: &CancellationToken,
) -> Result<(String, Option<StopReason>), CompactError> {
    let mut stream = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(CompactError::Cancelled),
        r = llm.stream_chat(request) => r.map_err(|e| CompactError::Failed(format!("summary request failed: {e}")))?,
    };
    let mut text = String::new();
    let mut stop = None;
    loop {
        let item = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(CompactError::Cancelled),
            i = stream.next() => i,
        };
        match item {
            None => break,
            Some(Err(e)) => {
                return Err(CompactError::Failed(format!("summary stream failed: {e}")))
            }
            Some(Ok(LlmChunk::Text(t))) => text.push_str(&t),
            // The provider layer retried the request: what came before is abandoned.
            Some(Ok(LlmChunk::Restart(_))) => {
                text.clear();
                stop = None;
            }
            Some(Ok(LlmChunk::Stop(reason))) => stop = Some(reason),
            // Its token usage stays out of the turn's total on purpose (that total also drives the
            // context-size figure; see the `compaction` integration tests).
            Some(Ok(_)) => {}
        }
    }
    Ok((text, stop))
}

/// Summarise the older part of `ctx`. `Ok(None)` = nothing old enough.
/// The returned marker replaces `ctx.marker` (the caller persists it).
pub async fn compact_context(
    ctx: &SessionContext,
    p: CompactParams<'_>,
) -> Result<Option<CompactionMarker>, CompactError> {
    let live = ctx.live();
    let masked = ctx.view(p.trunc_upto);
    let masked_live = if ctx.marker.is_some() {
        &masked[1..]
    } else {
        &masked[..]
    };
    debug_assert_eq!(masked_live.len(), live.len());
    let mut keep = p.config.keep_budget(p.window);
    if let Some(r) = p.keep_cap_ratio {
        keep = keep.min((estimate_messages_tokens(masked_live) as f64 * r) as u64);
    }
    let Some(cut) = choose_cut(masked_live, keep) else {
        return Ok(None);
    };
    let before = p.overhead_tokens + estimate_messages_tokens(&masked);
    let prompt = build_summary_prompt(
        ctx.marker.as_ref().map(|m| m.summary.as_str()),
        &live[..cut],
        p.instructions.as_deref(),
        p.window,
    );
    let mut request = ChatRequest {
        model: p.model,
        system: Some(SUMMARY_SYSTEM_PROMPT.to_string()),
        messages: vec![ChatMessage::user(prompt.clone())],
        tools: vec![],
        provider: p.provider,
        effort: None,
    };
    let (mut text, mut stop) = request_summary(p.llm, request.clone(), &p.cancel).await?;
    if matches!(stop, Some(StopReason::Cut | StopReason::CutToolCall)) {
        request.messages = vec![ChatMessage::user(format!(
            "{prompt}{SHORTER_SUMMARY_PROMPT}"
        ))];
        (text, stop) = request_summary(p.llm, request, &p.cancel).await?;
    }
    if stop == Some(StopReason::Blocked) {
        return Err(CompactError::Failed(
            "the provider refused or filtered the summary".into(),
        ));
    }
    let summary = text.trim();
    if summary.is_empty() {
        return Err(CompactError::Failed(
            "the model returned an empty summary".into(),
        ));
    }
    let mut summary = truncate_chars(summary, MAX_SUMMARY_CHARS);
    // Cut twice: a part is still better than a session that can never be compacted.
    if stop.is_some() {
        summary = format!("{summary}\n{SUMMARY_CUT_NOTE}");
    }
    let marker = CompactionMarker {
        summarized_messages: ctx.live_start() + cut,
        summary,
        before_tokens: before,
        after_tokens: 0,
    };
    let mut next = ctx.clone();
    next.marker = Some(marker.clone());
    let after = p.overhead_tokens + estimate_messages_tokens(&next.view(p.trunc_upto));
    Ok(Some(CompactionMarker {
        after_tokens: after,
        ..marker
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pipishrimp_protocol::ToolCall;

    fn tc(id: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: "t".into(),
            arguments: "{}".into(),
            extra_content: None,
        }
    }

    #[test]
    fn a_call_without_a_result_is_dropped_from_its_message_and_nothing_moves() {
        // the process died while `b` ran; the next turn's user message was stored after it
        let stored = vec![
            ChatMessage::user("go"),
            ChatMessage::assistant("", vec![tc("a"), tc("b")]),
            ChatMessage::tool_result("a", "ok", false),
            ChatMessage::user("are you there?"),
        ];
        let ctx = SessionContext::from_stored(stored);
        assert_eq!(ctx.raw.len(), 4, "same number of messages");
        let ids: Vec<&str> = ctx.raw[1]
            .tool_calls
            .iter()
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(ids, vec!["a"]);
        // a complete history is left alone
        let ok = SessionContext::from_stored(vec![
            ChatMessage::assistant("", vec![tc("a")]),
            ChatMessage::tool_result("a", "ok", false),
        ]);
        assert_eq!(ok.raw[0].tool_calls.len(), 1);
    }

    #[test]
    fn a_stored_empty_reply_gets_a_note() {
        let ctx = SessionContext::from_stored(vec![
            ChatMessage::user("go"),
            ChatMessage::assistant("", vec![]),
            ChatMessage::user("?"),
        ]);
        assert_eq!(ctx.raw.len(), 3);
        assert_eq!(ctx.raw[1].content, EMPTY_REPLY_NOTE);
    }

    #[test]
    fn a_message_that_lost_all_its_calls_says_so_and_ids_reused_across_turns_are_not_confused() {
        let stored = vec![
            ChatMessage::assistant("", vec![tc("call_0")]),
            ChatMessage::tool_result("call_0", "ok", false),
            ChatMessage::user("next"),
            // the same id again, and this turn died before its result
            ChatMessage::assistant("", vec![tc("call_0")]),
            ChatMessage::user("still there?"),
        ];
        let ctx = SessionContext::from_stored(stored);
        assert_eq!(ctx.raw[0].tool_calls.len(), 1, "the answered one stays");
        assert!(ctx.raw[3].tool_calls.is_empty());
        assert_eq!(ctx.raw[3].content, INTERRUPTED_NOTE);
        // an assistant message with text keeps its text
        let with_text = SessionContext::from_stored(vec![
            ChatMessage::assistant("I will run it", vec![tc("x")]),
            ChatMessage::user("?"),
        ]);
        assert_eq!(with_text.raw[0].content, "I will run it");
        assert!(with_text.raw[0].tool_calls.is_empty());
    }

    #[test]
    fn the_repair_does_not_move_the_compaction_marker() {
        let mk = CompactionMarker {
            summarized_messages: 3,
            summary: "S".into(),
            before_tokens: 1,
            after_tokens: 1,
        };
        let stored = vec![
            ChatMessage::user("a"),
            ChatMessage::assistant("", vec![tc("x")]),
            ChatMessage::user("b"),
            ChatMessage::user("live"),
            mk.to_message(),
        ];
        let ctx = SessionContext::from_stored(stored);
        assert_eq!(ctx.marker.as_ref().unwrap().summarized_messages, 3);
        assert_eq!(ctx.live().len(), 1);
        assert_eq!(ctx.live()[0].content, "live");
    }

    #[test]
    fn estimate_weights_scripts_and_keeps_ascii() {
        // ASCII stays ceil(chars / 4), including punctuation.
        assert_eq!(estimate_text_tokens(""), 0);
        assert_eq!(estimate_text_tokens("a"), 1);
        assert_eq!(estimate_text_tokens("abcd"), 1);
        assert_eq!(estimate_text_tokens("abcde"), 2);
        assert_eq!(estimate_text_tokens("abcdefgh"), 2);
        assert_eq!(estimate_text_tokens("!!!!!!!!"), 2);

        // CJK, kana and hangul: one token each, including jamo and extensions.
        assert_eq!(estimate_text_tokens("你好世界"), 4);
        assert_eq!(estimate_text_tokens("こんにちは"), 5);
        assert_eq!(estimate_text_tokens("カタカナ"), 4);
        assert_eq!(estimate_text_tokens("한글"), 2);
        assert_eq!(estimate_text_tokens("\u{1100}\u{1101}\u{1102}\u{1103}"), 4);
        assert_eq!(estimate_text_tokens("\u{3131}\u{3132}\u{3133}\u{3134}"), 4);
        assert_eq!(estimate_text_tokens("\u{31F0}\u{31F1}\u{31F2}\u{31F3}"), 4);
        assert_eq!(
            estimate_text_tokens("\u{1B000}\u{1B001}\u{1B002}\u{1B003}"),
            4
        );
        assert_eq!(
            estimate_text_tokens("\u{30000}\u{30001}\u{30002}\u{30003}"),
            4
        );
        // Fullwidth letters live in the halfwidth block, still one each.
        assert_eq!(estimate_text_tokens("ＡＢＣＤ"), 4);

        // Other non-ASCII letters: one token per two characters (ceiling).
        assert_eq!(estimate_text_tokens("Я"), 1);
        assert_eq!(estimate_text_tokens("Привет"), 3);
        assert_eq!(estimate_text_tokens("مرحبا"), 3);
        assert_eq!(estimate_text_tokens("abЯЯ"), 2);

        // Emoji about two. A skin tone or variation selector is not a second emoji.
        assert_eq!(estimate_text_tokens("😀"), 2);
        assert_eq!(estimate_text_tokens("😀😁"), 4);
        assert_eq!(estimate_text_tokens("👍🏻"), 2);
        assert_eq!(estimate_text_tokens("\u{2764}\u{FE0F}"), 2);

        // Neighbouring CJK does not pull ASCII into another bucket.
        assert_eq!(estimate_text_tokens("ab你好"), 3);
    }

    #[test]
    fn window_table() {
        assert_eq!(context_window_for_model(Some("claude-opus-4")), 200_000);
        assert_eq!(
            context_window_for_model(Some("mystery")),
            DEFAULT_CONTEXT_WINDOW
        );
        assert_eq!(context_window_for_model(None), DEFAULT_CONTEXT_WINDOW);
    }

    #[test]
    fn marker_roundtrip_and_view() {
        let mk = CompactionMarker {
            summarized_messages: 2,
            summary: "S".into(),
            before_tokens: 10,
            after_tokens: 5,
        };
        let stored = vec![
            ChatMessage::user("a"),
            ChatMessage::assistant("b", vec![]),
            mk.to_message(),
            ChatMessage::user("c"),
        ];
        assert!(CompactionMarker::parse(&stored[2]) == Some(mk));
        let ctx = SessionContext::from_stored(stored);
        assert_eq!(ctx.raw.len(), 3);
        let v = ctx.view(0);
        assert_eq!(v.len(), 2);
        assert!(v[0].content.contains(SUMMARY_HEADER) && v[0].content.ends_with('S'));
        assert_eq!(v[1].content, "c");
    }

    #[test]
    fn the_stop_note_never_starts_the_kept_tail() {
        let stopped = [
            ChatMessage::user("first"),
            ChatMessage::assistant("done", vec![]),
            ChatMessage::user("count"),
            ChatMessage::user(STOPPED_NOTE),
        ];
        // Nothing follows the note: the message it speaks of stays with it.
        assert_eq!(choose_cut(&stopped, 1), Some(2));
        let mut next = stopped.to_vec();
        next.push(ChatMessage::user("a table"));
        let keep = estimate_messages_tokens(&next[3..]);
        assert_eq!(choose_cut(&next, keep), Some(4));
    }

    #[test]
    fn cut_never_splits_tool_call_from_results() {
        let big = "x".repeat(400);
        let msgs = vec![
            ChatMessage::user(&big),
            ChatMessage::assistant("", vec![tc("1"), tc("2")]),
            ChatMessage::tool_result("1", &big, false),
            ChatMessage::tool_result("2", &big, false),
            ChatMessage::assistant("done", vec![]),
        ];
        for budget in 0..600 {
            if let Some(c) = choose_cut(&msgs, budget) {
                assert!(c >= 1 && c < msgs.len());
                assert_ne!(msgs[c].role, Role::Tool, "budget {budget} cut {c}");
            }
        }
        // Budget fitting only the tail results lands on the assistant call.
        assert_eq!(choose_cut(&msgs, 210), Some(1));
    }

    #[test]
    fn an_oversized_round_is_summarised_once_a_later_message_can_start_the_tail() {
        let result = |id: &str| ChatMessage::tool_result(id, "x".repeat(400), false);
        let mut msgs = vec![
            ChatMessage::user("go"),
            ChatMessage::assistant("", vec![tc("1"), tc("2"), tc("3")]),
            result("1"),
            result("2"),
            result("3"),
        ];
        // nothing after the round: it stays whole
        assert_eq!(choose_cut(&msgs, 120), Some(1));
        msgs.push(ChatMessage::user("continue"));
        assert_eq!(choose_cut(&msgs, 120), Some(5));
        // not much over the budget: kept
        assert_eq!(choose_cut(&msgs, 220), Some(1));
    }

    #[test]
    fn a_summary_sees_the_end_of_both_command_streams() {
        let output = serde_json::json!({
            "exit_code": 101,
            "status": "error",
            "stderr": format!("{}error[E0308]: mismatched types", "Compiling\n".repeat(600)),
            "stdout": format!("{}test the_failing_one ... FAILED", "test ok\n".repeat(600)),
        })
        .to_string();
        let msgs = [
            ChatMessage::assistant("", vec![call("c", "execute_command")]),
            ChatMessage::tool_result("c", format!("{output}\nA NOTE"), true),
        ];
        for cap in [4000, 300] {
            let t = render_transcript(&msgs, 300, cap);
            for part in [
                "status: error, exit_code: 101",
                "mismatched types",
                "the_failing_one ... FAILED",
                "A NOTE",
            ] {
                assert!(t.contains(part), "{cap} {part}: {t}");
            }
            assert!(t.len() < cap.min(1500) + 200, "{cap}: {}", t.len());
        }
        // other output keeps its end too
        let other = [ChatMessage::tool_result(
            "r",
            format!("{}THE END", "y".repeat(5000)),
            false,
        )];
        assert!(render_transcript(&other, 300, 300).contains("THE END"));
    }

    #[test]
    fn masking_and_summaries_keep_a_message_the_user_injected() {
        let ctx = SessionContext {
            raw: vec![
                ChatMessage::user("q"),
                ChatMessage::assistant("", vec![tc("1")]),
                ChatMessage::tool_result(
                    "1",
                    format!("{}{INJECTED_MARKER}use tabs", "y".repeat(5000)),
                    false,
                ),
            ],
            marker: None,
        };
        let masked = &ctx.view(3)[2].content;
        assert!(masked.starts_with("[output of t omitted"), "{masked}");
        assert!(
            masked.ends_with(&format!("{INJECTED_MARKER}use tabs")),
            "{masked}"
        );
        let t = render_transcript(&ctx.raw, 300, 300);
        assert!(t.contains("[user, while the tools ran]\nuse tabs"), "{t}");
    }

    #[test]
    fn the_placeholder_names_the_call() {
        assert_eq!(
            masked_placeholder("read_file", r#"{"path":"src/main.rs","offset":10}"#),
            "[output of read_file src/main.rs omitted to save context; run it again if you still need it]"
        );
        assert!(masked_placeholder(
            "execute_command",
            &format!(r#"{{"command":"{}"}}"#, "x".repeat(200))
        )
        .contains(&format!(" {}...", "x".repeat(77))));
        assert!(masked_placeholder("odd", "not json").starts_with("[output of odd omitted"));
    }

    #[test]
    fn tool_truncation_in_view() {
        let ctx = SessionContext {
            raw: vec![
                ChatMessage::user("q"),
                ChatMessage::assistant("", vec![tc("1")]),
                ChatMessage::tool_result("1", "y".repeat(500), false),
            ],
            marker: None,
        };
        assert_eq!(
            ctx.view(3)[2].content,
            "[output of t omitted to save context; run it again if you still need it]"
        );
        assert_eq!(ctx.view(0)[2].content.len(), 500);
    }

    #[test]
    fn masked_placeholder_uses_the_preceding_turns_call_when_ids_are_reused() {
        let ctx = SessionContext {
            raw: vec![
                ChatMessage::user("first"),
                ChatMessage::assistant(
                    "",
                    vec![ToolCall {
                        id: "call_0".into(),
                        name: "read_file".into(),
                        arguments: r#"{"path":"src/a.rs"}"#.into(),
                        extra_content: None,
                    }],
                ),
                ChatMessage::tool_result("call_0", "a".repeat(500), false),
                ChatMessage::user("second"),
                ChatMessage::assistant(
                    "",
                    vec![ToolCall {
                        id: "call_0".into(),
                        name: "execute_command".into(),
                        arguments: r#"{"command":"cargo test"}"#.into(),
                        extra_content: None,
                    }],
                ),
                ChatMessage::tool_result("call_0", "b".repeat(500), false),
            ],
            marker: None,
        };
        let v = ctx.view(4);
        assert_eq!(
            v[2].content,
            "[output of read_file src/a.rs omitted to save context; run it again if you still need it]"
        );
        assert_eq!(v[5].content.len(), 500);
        // When both are masked, each names its own turn's call.
        let v = ctx.view(6);
        assert_eq!(
            v[2].content,
            "[output of read_file src/a.rs omitted to save context; run it again if you still need it]"
        );
        assert_eq!(
            v[5].content,
            "[output of execute_command cargo test omitted to save context; run it again if you still need it]"
        );
    }

    #[test]
    fn view_keeps_only_the_newest_images() {
        let shot = |id: &str, n: usize| ChatMessage {
            images: vec![
                ToolImage {
                    mime_type: "image/png".into(),
                    data: "AAAA".into(),
                };
                n
            ],
            ..ChatMessage::tool_result(id, "took a screenshot", false)
        };
        let ctx = SessionContext {
            raw: vec![
                ChatMessage::user("q"),
                ChatMessage::assistant("", vec![tc("1"), tc("2"), tc("3")]),
                shot("1", 2),
                shot("2", 2),
                shot("3", 1),
            ],
            marker: None,
        };
        let v = ctx.view(0);
        let kept: Vec<usize> = v.iter().map(|m| m.images.len()).collect();
        assert_eq!(kept, [0, 0, 1, 2, 1]);
        assert!(v[2].content.ends_with(IMAGE_DROPPED_NOTE));
        assert!(!v[3].content.contains(IMAGE_DROPPED_NOTE));
        // A dropped tool body takes its images with it.
        let v = ctx.view(4);
        assert_eq!((v[2].images.len(), v[3].images.len()), (0, 0));
        assert!(v[3].content.starts_with("[output of t"), "{}", v[3].content);
        // Each image counts as a fixed cost, not as its base64 length.
        assert_eq!(
            estimate_message_tokens(&shot("4", 2)),
            estimate_message_tokens(&ChatMessage::tool_result("4", "took a screenshot", false))
                + 2 * IMAGE_TOKENS
        );
    }

    fn call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            name: name.into(),
            ..tc(id)
        }
    }

    fn report(id: &str) -> String {
        format!(
            "<agent-result id=\"{id}\" role=\"explore\" status=\"done\">\n{}\nend of {id}\n</agent-result>",
            "f".repeat(2700)
        )
    }

    #[test]
    fn every_worker_report_reaches_the_summary() {
        let reports = [report("a1"), report("a2"), report("a3")];
        let waited = [
            ChatMessage::assistant("", vec![call("w", "wait_agents")]),
            ChatMessage::tool_result(
                "w",
                crate::orchestrator::prompts::results_message(&reports),
                false,
            ),
        ];
        // delivered automatically, ahead of what the user wrote
        let words = format!("{} LAST REQUIREMENT", "u".repeat(5000));
        let delivered = [ChatMessage::user(format!(
            "{}\n\n{words}",
            crate::orchestrator::prompts::results_message(&reports)
        ))];
        for msgs in [&waited[..], &delivered[..]] {
            let p = build_summary_prompt(None, msgs, None, 200_000);
            for id in ["a1", "a2", "a3"] {
                assert!(p.contains(&format!("end of {id}")), "{id}");
            }
            assert!(!p.contains("[truncated"));
        }
        assert!(build_summary_prompt(None, &delivered, None, 200_000).contains(&words));
        // other output that merely mentions the tag is still capped as a whole
        let file = [
            ChatMessage::assistant("", vec![call("r", "read_file")]),
            ChatMessage::tool_result("r", reports.join("\n"), false),
        ];
        assert!(!build_summary_prompt(None, &file, None, 200_000).contains("end of a2"));
    }

    #[test]
    fn a_long_user_message_is_cut_last_and_keeps_both_ends() {
        let spec = format!("FIRST {} LAST", "s".repeat(9000));
        let msgs = [
            ChatMessage::user(&spec),
            ChatMessage::assistant("a".repeat(5000), vec![]),
        ];
        assert!(fit_transcript(&msgs, 100_000).contains(&spec));
        // the other messages shrink first
        let t = fit_transcript(&msgs, 10_000);
        assert!(t.contains(&spec) && t.contains("[truncated"), "{t}");
        let t = fit_transcript(&msgs, 2_000);
        assert!(t.contains("FIRST") && t.contains("LAST"), "{t}");
        assert!(
            !t.contains("earlier part of the conversation omitted"),
            "{t}"
        );
    }

    #[test]
    fn masked_orchestrator_results_keep_ids_and_do_not_ask_for_a_rerun() {
        let spawned = r#"{"agentId":"a1","status":"running","note":"Running in the background."}"#;
        let ctx = SessionContext {
            raw: vec![
                ChatMessage::user("q"),
                ChatMessage::assistant(
                    "",
                    vec![
                        call("s", "spawn_agent"),
                        call("w", "wait_agents"),
                        call("e", "edit_file"),
                    ],
                ),
                ChatMessage::tool_result("s", spawned, false),
                ChatMessage::tool_result("w", "r".repeat(500), false),
                ChatMessage::tool_result("e", "d".repeat(500), false),
            ],
            marker: None,
        };
        let v = ctx.view(5);
        assert_eq!(v[2].content, spawned);
        assert_eq!(
            v[3].content,
            "[worker reports omitted to save context; call agent_status to read them again]"
        );
        assert_eq!(
            v[4].content,
            "[output of edit_file omitted to save context]"
        );
    }
}
