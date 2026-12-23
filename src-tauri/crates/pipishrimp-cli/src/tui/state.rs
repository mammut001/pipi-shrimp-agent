//! Chat TUI state: events and keys in, state out. No I/O.

use pipishrimp_protocol::{
    AgentStatus, CompletionState, Event, EventEnvelope, PermissionDecision, RiskLevel, TokenUsage,
    ToolCall,
};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use std::cell::Cell;
use std::time::{Duration, Instant};

/// A permission prompt ignores keys for this long after it appears: what the user was typing
/// into the input box (a `y`, an `a`, an `n`) must not answer a question they have not seen.
pub const PROMPT_GRACE: Duration = Duration::from_millis(350);

/// While a prompt is up, `y` / `a` / `n` are text for the input box for this long after the last
/// printable key: someone in the middle of a message is not answering the prompt.
pub const TYPING_HOLD: Duration = Duration::from_millis(1000);

/// A lone `y` / `a` / `n` answers a prompt only after no other key followed it for this long:
/// "actually wait" starts with the same key as "allow for session".
pub const ANSWER_HOLD: Duration = Duration::from_millis(500);

/// A `y` / `a` / `n` pressed while a prompt is up that has not (yet) become anything: an answer
/// once `answer_hold` passes in silence, or the first letter of a message if a key follows.
#[derive(Debug, Clone)]
pub struct HeldKey {
    c: char,
    at: Instant,
    request_id: String,
    /// False for a key that cannot answer (pressed in the grace window, `a` on a deleting call).
    answerable: bool,
}

use super::agents::{role_name, Agents, Hit};
use super::input::{History, InputBuffer};
use super::slots::{Item, Slot};

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    User(String),
    Assistant(String),
    Reasoning(String),
    Tool {
        id: String,
        name: String,
        args: String,
        result: Option<(String, bool)>,
        collapsed: bool,
    },
    Notice(String),
    Error(String),
    /// Orchestrator notice: `None` = a worker was spawned, `Some(status)` = it ended.
    Agent {
        status: Option<AgentStatus>,
        text: String,
    },
    /// `/usage` report: numbers only, rendered with colours and a bar.
    Usage(UsageReport),
    /// `/diff <path>`: a unified diff, rendered with colours.
    Diff(String),
    /// The agent's checklist (`update_plan`): (step, status) with status pending,
    /// in_progress or completed.
    Plan(Vec<(String, String)>),
}

fn push_message(out: &mut String, who: &str, text: &str) {
    out.push_str(&format!("\n## {who}\n\n{}\n", text.trim_end()));
}

fn push_tool(out: &mut String, name: &str, args: &str, failed: Option<bool>) {
    let mark = match failed {
        Some(true) => "failed",
        Some(false) => "ok",
        None => "no result",
    };
    let summary = super::tools::summarize_tool(name, args).replace('`', "'");
    out.push_str(&format!("\n- `{summary}` ({mark})\n"));
}

fn push_blocks(out: &mut String, blocks: &[Block]) {
    for b in blocks {
        match b {
            Block::User(t) => push_message(out, "You", t),
            Block::Assistant(t) => push_message(out, "Agent", t),
            Block::Reasoning(_) | Block::Usage(_) => {}
            Block::Tool {
                name, args, result, ..
            } => push_tool(out, name, args, result.as_ref().map(|r| r.1)),
            Block::Notice(t) => out.push_str(&format!("\n> {}\n", t.replace('\n', "\n> "))),
            Block::Error(t) => {
                out.push_str(&format!("\n> **error:** {}\n", t.replace('\n', "\n> ")))
            }
            Block::Agent { text, .. } => out.push_str(&format!("\n> {text}\n")),
            Block::Diff(p) => out.push_str(&format!("\n```diff\n{}\n```\n", p.trim_end())),
            Block::Plan(steps) => {
                out.push('\n');
                for (step, status) in steps {
                    let mark = if status == "completed" { "x" } else { " " };
                    out.push_str(&format!("- [{mark}] {step}\n"));
                }
            }
        }
    }
}

fn push_history(out: &mut String, messages: &[pipishrimp_protocol::HistoryMessage]) {
    for (i, m) in messages.iter().enumerate() {
        // Tool results only mark their call.
        if m.role == "tool" {
            continue;
        }
        if !m.content.trim().is_empty() {
            let who = if m.role == "user" { "You" } else { "Agent" };
            push_message(out, who, &m.content);
        }
        for call in &m.tool_calls {
            // Some providers reuse ids from turn to turn: only the results right after count.
            let failed = messages[i + 1..]
                .iter()
                .take_while(|r| r.role == "tool")
                .find(|r| r.tool_call_id.as_deref() == Some(call.id.as_str()))
                .map(|r| r.is_error);
            push_tool(out, &call.name, &call.arguments, failed);
        }
    }
}

/// Where a resumed conversation stood.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Resumed {
    /// Messages the core had stored.
    pub stored: usize,
    /// Leading blocks that only preview them.
    pub preloaded: usize,
}

/// The steps of an `update_plan` call.
pub fn plan_steps(arguments: &str) -> Option<Vec<(String, String)>> {
    let v: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let steps = v.get("steps")?.as_array()?;
    let out: Vec<(String, String)> = steps
        .iter()
        .filter_map(|s| {
            Some((
                s.get("step")?.as_str()?.to_string(),
                s.get("status")
                    .and_then(|x| x.as_str())
                    .unwrap_or("pending")
                    .to_string(),
            ))
        })
        .collect();
    (!out.is_empty()).then_some(out)
}

/// Snapshot behind `/usage` (no free text from the model besides the model name).
#[derive(Debug, Clone, PartialEq)]
pub struct UsageReport {
    pub input: u64,
    /// Part of `input` that was read from the prompt cache.
    pub cached: u64,
    pub output: u64,
    pub model: Option<String>,
    pub cost: Option<f64>,
    pub price: Option<(f64, f64)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingPermission {
    pub request_id: String,
    pub tool: ToolCall,
    pub risk: RiskLevel,
    /// The worker (agent id) that asks, when it is not the main agent.
    pub worker: Option<String>,
}

impl PendingPermission {
    /// Why this call deletes data (such calls are confirmed every time and never granted for the session).
    pub fn destructive_reason(&self) -> Option<String> {
        pipishrimp_core::destructive::reason(&self.tool)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// `/sessions` = this folder's, `/sessions all` = every folder.
    Sessions,
    SessionsAll,
    Resume(String),
    /// `/rename <title>` renames the current session.
    Rename(String),
    /// `/delete <id>` deletes a saved session (asks to repeat the command to confirm).
    Delete(String),
    New,
    Provider,
    /// `/retry` re-reads the saved provider/key and connects (e.g. after approving the keychain dialog).
    Retry,
    /// `/model` opens the model picker (Enter in the chat), `/model <id>` switches (and saves) it.
    Model(Option<String>),
    /// `/effort` shows the thinking effort, `/effort <level>` sets (and saves) it,
    /// `/effort default` clears it.
    Effort(Option<String>),
    /// `/compact [instructions]` summarises older context now.
    Compact(Option<String>),
    Help,
    /// `/orchestrate [on|off]` (no argument toggles).
    Orchestrate(Option<bool>),
    /// `/orchestrate status` prints the main / worker model choices.
    OrchestrateStatus,
    /// `/orchestrate main|worker [id]`: pick that role's model (no id opens the model list).
    OrchestrateModel {
        worker: bool,
        model: Option<String>,
    },
    /// `/orchestrate profile ...`: named workers.
    OrchestrateProfile(crate::orchestrator::ProfileCmd),
    /// `/agents` toggles the panel; `/agents list` prints the workers.
    Agents {
        list: bool,
    },
    /// `/context` lists the loaded AGENTS.md / CLAUDE.md files.
    Context,
    /// `/plugins` lists installed plugins with their state.
    Plugins,
    /// `/research` shapes a brief with the agent; `/research run|status|stop` drives the loop.
    Research(Option<String>),
    /// `/goal <condition>` works until the condition holds; `/goal` shows it.
    Goal(Option<String>),
    /// `/goal clear` drops the goal.
    GoalClear,
    /// `/usage` shows what this session has used so far.
    Usage,
    /// `/cd <path>` / `/cd --new <name>`: work in another folder (a new session there).
    Cd(super::cwd::CdRequest),
    /// `/mouse [on|off]`: click and wheel support (`None` = report the state).
    Mouse(Option<bool>),
    /// `/mode [turbo|plan|ask|read-only]`: no argument shows the current mode.
    Mode(Option<String>),
    /// `/diff [path|all]`: what changed in the working folder.
    Diff(Option<String>),
    /// `/export [file]`: the conversation as Markdown.
    Export(Option<String>),
    /// `/undo`: put back the files the last turn wrote.
    Undo,
    /// `/init`: have the agent write an AGENTS.md for this project.
    Init,
    Quit,
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    None,
    Submit(String),
    Command(Command),
    Cancel,
    Quit,
    Redraw,
    Permission(String, PermissionDecision),
    /// Cancel one worker (`agent.cancel`).
    CancelAgent(String),
    /// Plugin offer: something for the app loop to do (fetch, install, persist a dismissal).
    Offer(super::offer::OfferEffect),
    /// The orchestrator panel saved new settings: tell the core.
    OrchSync(crate::onboarding::config::OrchestratorSettings),
    /// `!command`: run it in the working folder now (the user's own command, not the agent's).
    Shell(String),
    /// A message typed while the agent works: hand it to the running turn (`turn.inject`).
    Steer(String),
}

/// What a cache read costs relative to a normal input token (Anthropic: 10%).
const CACHE_READ_PRICE_RATIO: f64 = 0.1;
const CACHE_WRITE_PRICE_RATIO: f64 = 1.25;

#[derive(Debug, Clone, PartialEq)]
pub struct GoalState {
    pub text: String,
    pub turns: u32,
}

#[derive(Default)]
pub struct ChatState {
    pub blocks: Vec<Block>,
    /// Set when the session on screen was resumed with earlier messages.
    pub resumed: Option<Resumed>,
    /// Tool calls shown elsewhere (orchestrator `spawn_agent` has its own `↳ spawned` notice).
    pub hidden_tool_ids: std::collections::HashMap<String, String>,
    pub input: InputBuffer,
    pub history: History,
    pub pending: Option<PendingPermission>,
    /// Session id of a `/delete` waiting for its confirming repeat.
    pub pending_delete: Option<String>,
    /// The session this chat created on its own and nothing was sent to yet. It is removed when the
    /// chat moves on (resume, /new) or quits, so opening and closing the chat leaves no empty sessions.
    pub empty_new_session: Option<String>,
    /// Startup notices (loaded context files, update notice), shown again once after the first
    /// session start: starting a session clears the transcript they were first pushed to.
    pub startup_notices: Vec<String>,
    /// Empty sessions waiting to be deleted by the async side.
    pub discard: Vec<String>,
    pub busy: bool,
    /// `/compact` is running (`busy` is set too).
    pub compacting: bool,
    /// `/goal` in progress: the condition and how many turns it has taken.
    pub goal: Option<GoalState>,
    /// Set by `turn_complete`, taken by the app loop to decide on the next goal turn.
    pub finished_turn: bool,
    /// The next turn is sent by the goal loop, not typed: keep it out of the input history.
    pub auto_turn: bool,
    pub cancel_requested: bool,
    pub completion: Option<CompletionState>,
    pub model: Option<String>,
    /// Thinking effort sent with every turn (`/effort`); `None` = the model's default.
    pub effort: Option<String>,
    pub usage: TokenUsage,
    /// Price of the current model in USD per million tokens `(input, output)`, when known.
    pub price: Option<(f64, f64)>,
    /// Prices of cache reads and cache writes of the current model, when the table has them.
    pub cache_price: (Option<f64>, Option<f64>),
    /// The session's usage when the price last changed (`/model`): turns before it are priced
    /// at the model they ran on (`cost_before`), not the current one.
    pub usage_at_price: TokenUsage,
    pub cost_before: f64,
    /// A model before the last switch had no known price: the session total is unknown.
    pub cost_before_unknown: bool,
    pub status: Option<String>,
    pub session_id: Option<String>,
    /// Lines scrolled up from the bottom (0 = follow the newest output).
    /// A `Cell` because the renderer anchors/clamps it as content grows.
    pub scroll: Cell<usize>,
    /// Renderer feedback: total transcript lines / width / viewport height last frame.
    pub last_total: Cell<usize>,
    pub last_width: Cell<usize>,
    pub view_h: Cell<usize>,
    pub turn_id: Option<String>,
    /// Animation frame counter, bumped by the app's timer.
    pub tick: u64,
    pub turn_started: Option<Instant>,
    pub context: crate::session::ContextLoader,
    /// The working folder (what the footer shows and `/cd` changes); `None` until the TUI starts.
    pub cwd: Option<std::path::PathBuf>,
    /// Orchestrator mode: workers, cost split, panel focus and transcript view.
    pub agents: Agents,
    /// Mouse support is on (`/mouse on`): clicks and the wheel are handled, nothing else.
    pub mouse: bool,
    /// Slash commands (built-ins plus whatever plugins add through `catalog.extend`).
    pub catalog: super::commands::CommandCatalog,
    pub menu_ui: super::menu::MenuUi,
    /// The `/orchestrate` model panel; while open it owns the keyboard.
    pub orch_panel: Option<super::orch_panel::OrchPanel>,
    /// Data for argument completion (model ids, session ids).
    pub arg_data: super::commands::ArgData,
    pub models_fetch: super::menu::Fetch,
    pub sessions_fetch: super::menu::Fetch,
    /// Where to fetch the model list; set on connect, never printed.
    pub model_source: Option<super::menu::ModelSource>,
    /// A plugin offer in progress (`/review comes from the "docs-skills" plugin ...`).
    pub offer: Option<super::offer::Offer>,
    /// Plugins already offered in this session (offered at most once).
    pub offered: std::collections::HashSet<String>,
    /// Messages typed while a turn was running: sent together when it ends normally.
    pub queued: Vec<String>,
    /// Set by `turn_complete`, taken by [`Self::queued_after_turn`].
    pub queue_due: bool,
    /// A first Ctrl-C on an empty, idle input: a second one within [`QUIT_WINDOW`] quits.
    pub quit_armed: Option<Instant>,
    /// What tools may run without asking (`/mode`, Shift-Tab). Session only, turbo at start.
    pub mode: ChatMode,
    /// Permission prompts waiting behind `pending` (several workers can ask at once).
    pub pending_more: std::collections::VecDeque<PendingPermission>,
    /// How long a newly shown prompt ignores keys (`PROMPT_GRACE` in the app; zero by default so
    /// state-level tests can answer at once).
    pub prompt_grace: Duration,
    /// When the prompt now showing appeared.
    pub pending_since: Option<Instant>,
    /// Output of `!command`s run since the last message: sent with the next one as context.
    pub shell_context: Vec<String>,
    /// Ring the terminal bell at the next draw (a long turn ended, or a prompt waits).
    pub bell: bool,
    /// A `!command` running in the background, and the flag that stops it.
    pub shell_running: Option<(String, std::sync::Arc<std::sync::atomic::AtomicBool>)>,
    /// Steered messages shown in the transcript that the agent has not confirmed yet.
    pub steered_shown: Vec<String>,
    /// When a printable key last went into the input box.
    pub last_typed: Option<Instant>,
    /// How long after `last_typed` a prompt cannot be answered (`TYPING_HOLD` in the app; zero by
    /// default, like `prompt_grace`).
    pub typing_hold: Duration,
    /// How long a lone `y` / `a` / `n` waits for a following key before it answers
    /// (`ANSWER_HOLD` in the app; zero by default: it answers at once).
    pub answer_hold: Duration,
    pub held: Option<HeldKey>,
    /// Tool calls of the running turn that have no result yet: (call id, short tool name).
    pub tools_running: Vec<(String, String)>,
}

/// A turn at least this long rings the bell when it ends (you may have switched windows).
pub const BELL_AFTER: std::time::Duration = std::time::Duration::from_secs(15);

/// The chat's permission mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChatMode {
    #[default]
    Turbo,
    Plan,
    Ask,
    ReadOnly,
}

/// Added to the system prompt in plan mode.
pub const PLAN_MODE_PROMPT: &str = "PLAN MODE: tools that write files or run commands are refused in this mode. \
Look around with the read-only tools as much as the task needs, then reply with a concise plan: the files to change, \
the steps in order, and how the result will be checked. Do not write code into files and do not claim anything was \
changed. End with any question the user must answer before the plan can be carried out.";

impl ChatMode {
    pub const ALL: [ChatMode; 4] = [
        ChatMode::Turbo,
        ChatMode::Plan,
        ChatMode::Ask,
        ChatMode::ReadOnly,
    ];

    pub fn name(self) -> &'static str {
        match self {
            ChatMode::Turbo => "turbo",
            ChatMode::Plan => "plan",
            ChatMode::Ask => "ask",
            ChatMode::ReadOnly => "read-only",
        }
    }

    pub fn parse(s: &str) -> Option<ChatMode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "turbo" | "auto" | "allow-all" | "yolo" => Some(ChatMode::Turbo),
            "plan" => Some(ChatMode::Plan),
            "ask" | "default" => Some(ChatMode::Ask),
            "read-only" | "readonly" | "ro" | "allow-read-only" => Some(ChatMode::ReadOnly),
            _ => None,
        }
    }

    pub fn next(self) -> ChatMode {
        let i = Self::ALL.iter().position(|m| *m == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    pub fn permission(self) -> pipishrimp_protocol::PermissionMode {
        match self {
            ChatMode::Turbo => pipishrimp_protocol::PermissionMode::AllowAll,
            ChatMode::Ask => pipishrimp_protocol::PermissionMode::Ask,
            ChatMode::Plan | ChatMode::ReadOnly => {
                pipishrimp_protocol::PermissionMode::AllowReadOnly
            }
        }
    }

    pub fn prompt_suffix(self) -> Option<&'static str> {
        (self == ChatMode::Plan).then_some(PLAN_MODE_PROMPT)
    }

    pub fn describe(self) -> &'static str {
        match self {
            ChatMode::Turbo => "turbo: every tool runs without asking (deleting commands are still confirmed)",
            ChatMode::Plan => "plan: the agent looks around with read-only tools and answers with a plan; nothing is changed. /mode turbo (or Shift-Tab) to carry it out",
            ChatMode::Ask => "ask: file writes and commands ask first (y once, a for the session, n deny)",
            ChatMode::ReadOnly => "read-only: only read-only tools run; writes and commands are refused",
        }
    }
}

/// What `/init` asks the agent to do.
pub const INIT_PROMPT: &str = "Write an AGENTS.md at the root of this project: the instructions a coding agent reads \
before working here (pipishrimp, Claude Code, Codex and others load it). Look at the project first (README, \
manifests such as package.json / Cargo.toml / pyproject.toml, CI config, Makefile, existing docs) and include only \
what you verified there:
- how to build, run the tests (also a single test) and lint or format, as exact commands;
- the layout: the main folders and what lives where;
- conventions an agent would otherwise get wrong (style, naming, error handling, commit messages);
- gotchas: generated files not to edit, required environment, slow or flaky steps.
Keep it short (well under 100 lines), concrete, and in Markdown. If an AGENTS.md (or CLAUDE.md) already exists, \
improve it and keep what is still right instead of replacing it. Finish by saying what you wrote.";

/// Most characters of one `!command` output sent to the model (the end is kept).
pub const SHELL_CONTEXT_CHARS: usize = 8000;

/// How long a first Ctrl-C waits for the second one that quits.
pub const QUIT_WINDOW: std::time::Duration = std::time::Duration::from_millis(2000);

const KEYS_TEXT: &str = "\
Keys
  Enter            send            Shift-Enter / Ctrl-J / \\+Enter   newline
  Left/Right       move cursor     Home/End, Ctrl-A/Ctrl-E            line start/end
  Ctrl-U / Ctrl-K  kill to line start / end      Ctrl-W  delete word
  Up/Down          move between lines; at the first/last line recall history
  Esc              clear input (cancels the turn when the input is empty)
  Ctrl-L           redraw          Ctrl-T  expand/collapse tool output
  Shift-Tab        cycle the mode: turbo, plan, ask, read-only (also /mode)
  !command         run a shell command here; its output goes with your next message
  PageUp/PageDown  scroll
  Ctrl-G           focus the agents panel (orchestrator): Up/Down select, Enter opens the
                   worker's live transcript (Esc back), x cancels it, Space folds, Esc/Tab leaves
  /mouse on        click agents-panel rows, wheel scrolls (Shift/Option-drag then selects text)
  Enter while busy the agent gets the message at its next step (queued when the turn has ended)
  Ctrl-C           cancel the turn; when idle clear the input, twice on an empty input quits
  Ctrl-D           quit (when the input is empty)
Command menu (type /)
  Tab              complete (common prefix first)      Up/Down, Ctrl-P/Ctrl-N   select
  Enter            run the selection (or fill in its argument)      Esc   close the menu
Commands";

/// `/help` text: the key list plus the command list generated from the catalog.
pub fn help_text(catalog: &super::commands::CommandCatalog) -> String {
    format!("{KEYS_TEXT}\n{}", catalog.help_lines())
}

pub fn parse_command(text: &str) -> Option<Command> {
    let t = text.trim();
    let rest = t.strip_prefix('/')?;
    let mut it = rest.split_whitespace();
    let word = it.next()?;
    // Everything after the command word, spaces included.
    let tail = rest.trim_start().strip_prefix(word).unwrap_or("").trim();
    let path = || Some(super::cwd::unquote(tail).to_string()).filter(|p| !p.is_empty());
    // `/Users/me/notes.md explain this` is a message about a path, not a command.
    if word.contains('/') {
        return None;
    }
    let name = super::commands::canonical_builtin(word).unwrap_or("");
    Some(match (name, it.next()) {
        ("sessions", Some("all")) => Command::SessionsAll,
        ("sessions", _) => Command::Sessions,
        ("resume", Some(id)) => Command::Resume(id.to_string()),
        ("rename", Some(_)) => Command::Rename(
            rest.trim_start()
                .strip_prefix(word)
                .unwrap_or("")
                .trim()
                .to_string(),
        ),
        ("delete", Some(id)) => Command::Delete(id.to_string()),
        ("new", _) => Command::New,
        ("provider", _) => Command::Provider,
        ("retry", _) => Command::Retry,
        ("model", id) => Command::Model(id.map(str::to_string)),
        ("effort", level) => Command::Effort(level.map(str::to_ascii_lowercase)),
        ("context", _) => Command::Context,
        ("plugins", _) => Command::Plugins,
        ("research", arg) => Command::Research(arg.map(str::to_string)),
        ("orchestrate", None) => Command::Orchestrate(None),
        ("orchestrate", Some("on" | "true" | "enable")) => Command::Orchestrate(Some(true)),
        ("orchestrate", Some("off" | "false" | "disable")) => Command::Orchestrate(Some(false)),
        ("orchestrate", Some("status")) => Command::OrchestrateStatus,
        ("orchestrate", Some(role @ ("main" | "worker"))) => Command::OrchestrateModel {
            worker: role == "worker",
            model: it.next().map(str::to_string),
        },
        ("orchestrate", Some("profile")) => {
            let args = rest
                .trim_start()
                .strip_prefix(word)
                .unwrap_or("")
                .trim_start();
            let args = args.strip_prefix("profile").unwrap_or("");
            Command::OrchestrateProfile(crate::orchestrator::parse_profile(args))
        }
        ("agents", None) => Command::Agents { list: false },
        ("agents", Some("list" | "ls")) => Command::Agents { list: true },
        ("compact", _) => {
            let focus = rest.trim_start().strip_prefix(word).unwrap_or("").trim();
            Command::Compact((!focus.is_empty()).then(|| focus.to_string()))
        }
        ("goal", None) => Command::Goal(None),
        // Only the word on its own: `/goal stop the flaky test` is a goal.
        ("goal", Some(_)) if matches!(tail, "clear" | "off" | "stop" | "cancel") => {
            Command::GoalClear
        }
        ("goal", Some(_)) => Command::Goal(Some(tail.to_string())),
        ("usage", _) => Command::Usage,
        ("cd", Some(_)) => {
            let args = rest.trim_start().strip_prefix(word).unwrap_or("");
            match super::cwd::parse_cd_args(args) {
                Some(r) => Command::Cd(r),
                None => Command::Unknown(t.to_string()),
            }
        }
        ("mode", arg) => Command::Mode(arg.map(str::to_string)),
        ("diff", _) => Command::Diff(path()),
        ("export", _) => Command::Export(path()),
        ("undo", _) => Command::Undo,
        ("init", _) => Command::Init,
        ("mouse", None) => Command::Mouse(None),
        ("mouse", Some("on" | "true" | "enable")) => Command::Mouse(Some(true)),
        ("mouse", Some("off" | "false" | "disable")) => Command::Mouse(Some(false)),
        // anything else: just report the state
        ("mouse", Some(_)) => Command::Mouse(None),
        ("help", _) => Command::Help,
        ("quit", _) => Command::Quit,
        _ => Command::Unknown(t.to_string()),
    })
}

impl ChatState {
    /// What to tell the user when there is no core to talk to. Before any provider is set up (the
    /// first-run onboarding was skipped) "not connected to a core" means nothing to a new user.
    pub fn not_connected_text(&self) -> String {
        if self.model.is_none() {
            "no provider is set up yet: type /provider (or run `pipishrimp login`) to add your API key, then send your message again"
                .to_string()
        } else {
            "not connected to a core: type /retry to reconnect".to_string()
        }
    }

    pub fn notice(&mut self, s: impl Into<String>) {
        self.blocks.push(Block::Notice(s.into()));
    }

    /// Rough session cost: turns since the last model switch at the current model's list price,
    /// earlier ones at the price of the model they ran on. Each class at its own price: plain
    /// input, cache reads, cache writes (when the table has no price for a cache class, the usual
    /// ratios: a tenth for reads, one and a quarter for writes) and output.
    pub fn estimated_cost(&self) -> Option<f64> {
        let u = &self.usage;
        if u.input_tokens + u.output_tokens == 0 || self.cost_before_unknown {
            return None;
        }
        Some(self.cost_before + self.cost_since_price()?)
    }

    /// The cost of the usage since the price last changed, at the current price (0 without any).
    fn cost_since_price(&self) -> Option<f64> {
        let (u, b) = (&self.usage, &self.usage_at_price);
        let input = u.input_tokens.saturating_sub(b.input_tokens);
        let out = u.output_tokens.saturating_sub(b.output_tokens);
        if input + out == 0 {
            return Some(0.0);
        }
        let (in_price, out_price) = self.price?;
        let read = u
            .cache_read_tokens
            .saturating_sub(b.cache_read_tokens)
            .min(input);
        let write = u
            .cache_write_tokens
            .saturating_sub(b.cache_write_tokens)
            .min(input - read);
        let plain = input - read - write;
        // One-hour writes cost twice the input price; the rest is the five-minute price.
        let write_1h = u
            .cache_write_1h_tokens
            .saturating_sub(b.cache_write_1h_tokens)
            .min(write);
        let write = write - write_1h;
        let read_price = self
            .cache_price
            .0
            .unwrap_or(in_price * CACHE_READ_PRICE_RATIO);
        let write_price = self
            .cache_price
            .1
            .unwrap_or(in_price * CACHE_WRITE_PRICE_RATIO);
        Some(
            (plain as f64 * in_price
                + read as f64 * read_price
                + write as f64 * write_price
                + write_1h as f64 * in_price * 2.0
                + out as f64 * out_price)
                / 1e6,
        )
    }

    /// A new model (and price) from now on: what was used so far keeps the old price.
    pub fn set_price(
        &mut self,
        price: Option<(f64, f64)>,
        cache_price: (Option<f64>, Option<f64>),
    ) {
        match self.cost_since_price() {
            Some(c) => self.cost_before += c,
            None => self.cost_before_unknown = true,
        }
        self.usage_at_price = self.usage.clone();
        self.price = price;
        self.cache_price = cache_price;
    }

    /// What became of a message typed while the agent worked: in the running turn (shown in the
    /// transcript now), or queued for when the turn ends.
    pub fn steered(&mut self, text: String, accepted: bool) {
        if accepted {
            self.steered_shown.push(text.clone());
            self.blocks.push(Block::User(text));
            if let Some((_, tool)) = self.tools_running.first() {
                let tool = tool.clone();
                self.notice(format!(
                    "(queued: the agent sees it when {tool} finishes; Ctrl-C to stop it now)"
                ));
            }
        } else {
            self.queued.push(text);
        }
    }

    /// After a turn ended normally (and no goal turn follows): the queued messages as one
    /// prompt, to send now.
    pub fn queued_after_turn(&mut self) -> Option<String> {
        if !std::mem::take(&mut self.queue_due) || self.busy || self.queued.is_empty() {
            return None;
        }
        Some(std::mem::take(&mut self.queued).join("\n\n"))
    }

    /// A queued message could not be sent (the core is running a turn it started itself, such as
    /// an orchestrator continuation): drop the failed attempt from the transcript and keep the
    /// message queued for the end of that turn.
    pub fn requeue_after_failed_send(&mut self, text: String) {
        let shown = text.clone();
        self.requeue_after_failed_send_shown(text, &shown);
    }

    /// Like [`Self::requeue_after_failed_send`], when the pushed `Block::User` text differs from
    /// the queued user message (for example, a `/goal` continuation banner).
    pub fn requeue_after_failed_send_shown(&mut self, text: String, shown: &str) {
        self.auto_turn = false;
        let busy_core = matches!(self.blocks.last(),
            Some(Block::Error(e)) if e.contains("already has a running turn"));
        if !busy_core {
            // Any other failure (no connection, core gone): the message goes back to the input.
            self.queued.insert(0, text);
            self.restore_queued("the queued message could not be sent");
            return;
        }
        self.blocks.pop();
        if let Some(i) = self
            .blocks
            .iter()
            .rposition(|b| matches!(b, Block::User(u) if u == shown))
        {
            self.blocks.remove(i);
        }
        self.queued.insert(0, text);
        // That turn is under way: its events flow and its turn_complete sends the queue.
        self.busy = true;
    }

    /// The turn did not end normally: queued messages go back to the input instead of being sent.
    pub(crate) fn restore_queued(&mut self, why: &str) {
        if self.queued.is_empty() {
            return;
        }
        let mut parts = std::mem::take(&mut self.queued);
        if !self.input.is_empty() {
            parts.push(self.input.text().to_string());
        }
        self.input.set(&parts.join("\n\n"));
        self.notice(format!(
            "{why}: your queued message is back in the input (Enter sends it)"
        ));
    }

    /// Record a finished `!command`: shown as a tool block, and kept for the next message.
    pub fn shell_done(&mut self, cmd: &str, output: &str, code: Option<i32>) {
        let failed = code != Some(0);
        let status = match code {
            Some(0) => String::new(),
            Some(c) => format!("exit {c}\n"),
            None => "did not finish (timed out or killed)\n".into(),
        };
        self.blocks.push(Block::Tool {
            id: format!("shell-{}", self.blocks.len()),
            name: "!".into(),
            args: cmd.to_string(),
            result: Some((format!("{status}{output}"), failed)),
            collapsed: true,
        });
        let tail: String = {
            let n = output.chars().count();
            output
                .chars()
                .skip(n.saturating_sub(SHELL_CONTEXT_CHARS))
                .collect()
        };
        let exit = code.map_or("none".to_string(), |c| c.to_string());
        self.shell_context.push(format!(
            "<shell command=\"{}\" exit=\"{exit}\">\n{}\n</shell>",
            cmd.replace('"', "'"),
            tail.trim_end()
        ));
    }

    /// The prompt with the `!command` outputs since the last message in front (and forgets them).
    pub fn with_shell_context(&mut self, prompt: &str) -> String {
        if self.shell_context.is_empty() {
            return prompt.to_string();
        }
        let ctx = std::mem::take(&mut self.shell_context).join("\n");
        format!("I ran these commands myself:\n{ctx}\n\n{prompt}")
    }

    /// The conversation shown in the transcript as Markdown (`/export`).
    pub fn transcript_markdown(&self) -> String {
        let mut out = self.markdown_header();
        push_blocks(&mut out, &self.blocks);
        out
    }

    /// `/export` of a resumed session: the stored messages up to the resume, then what has
    /// happened on screen since.
    pub fn markdown_after_resume(&self, stored: &[pipishrimp_protocol::HistoryMessage]) -> String {
        let mut out = self.markdown_header();
        push_history(&mut out, stored);
        let skip = self.resumed.map_or(0, |r| r.preloaded);
        push_blocks(&mut out, self.blocks.get(skip..).unwrap_or_default());
        out
    }

    fn markdown_header(&self) -> String {
        let mut out = String::from("# pipishrimp conversation\n");
        if let Some(sid) = &self.session_id {
            out.push_str(&format!("\nSession `{sid}`"));
            if let Some(m) = self.usage.model.as_ref().or(self.model.as_ref()) {
                out.push_str(&format!(", model `{m}`"));
            }
            out.push('\n');
        }
        out
    }

    /// Report a `/undo` and tell the model with the next message (the conversation still shows
    /// the undone changes).
    pub fn undone(&mut self, r: &pipishrimp_protocol::SessionUndoResult) {
        if !r.undone {
            self.notice("/undo: no file changes to undo in this session (changes made by shell commands are not tracked)");
            return;
        }
        let home = super::cwd::home_dir();
        let only_changed = !r.changed.is_empty()
            && r.restored.is_empty()
            && r.removed.is_empty()
            && r.failed.is_empty();
        let short = |p: &String| {
            let cwd = self.cwd.as_deref().and_then(|c| c.to_str());
            match cwd.and_then(|c| p.strip_prefix(&format!("{c}/"))) {
                Some(rel) => rel.to_string(),
                None => super::cwd::display_path(std::path::Path::new(p), home.as_deref()),
            }
        };
        if only_changed {
            let files = r.changed.iter().map(short).collect::<Vec<_>>().join(", ");
            self.notice(format!(
                "nothing undone: {files} changed since that turn. The saved copy is kept: put it back as the agent left it and /undo again (until then /undo goes to older turns, if there are any)"
            ));
            return;
        }
        let mut parts = Vec::new();
        if !r.restored.is_empty() {
            parts.push(format!(
                "restored {}",
                r.restored.iter().map(short).collect::<Vec<_>>().join(", ")
            ));
        }
        if !r.removed.is_empty() {
            parts.push(format!(
                "deleted {} (created by that turn)",
                r.removed.iter().map(short).collect::<Vec<_>>().join(", ")
            ));
        }
        if parts.is_empty() {
            parts.push("nothing put back".to_string());
        }
        let mut text = format!("undid the last turn's file changes: {}", parts.join("; "));
        if !r.changed.is_empty() {
            text.push_str(&format!(
                "; left alone because they changed since: {}",
                r.changed.iter().map(short).collect::<Vec<_>>().join(", ")
            ));
        }
        if !r.failed.is_empty() {
            text.push_str(&format!("; could not undo: {}", r.failed.join("; ")));
        }
        for saved in &r.saved {
            text.push_str(&format!(
                "; {} was also changed by something else during the turn; its last version is saved at {}",
                short(&saved.path),
                short(&saved.copy)
            ));
        }
        text.push_str(" (changes made by shell commands are not undone; /undo again goes one turn further back)");
        self.notice(text);
    }

    /// The next queued prompt becomes the one showing (its grace period starts now).
    fn next_prompt(&mut self) {
        // A key held for the prompt that goes away answers nothing.
        self.held = None;
        self.pending = self.pending_more.pop_front();
        self.pending_since = self.pending.as_ref().map(|_| Instant::now());
    }

    /// The main agent's prompts end with its turn; a worker's waits for an answer.
    fn drop_main_prompts(&mut self) {
        self.pending_more.retain(|p| p.worker.is_some());
        if self.pending.as_ref().is_some_and(|p| p.worker.is_none()) {
            self.next_prompt();
        }
    }

    /// A worker that ended (cancelled, timed out) no longer waits for an answer.
    fn drop_worker_prompts(&mut self, agent_id: &str) {
        self.pending_more
            .retain(|p| p.worker.as_deref() != Some(agent_id));
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.worker.as_deref() == Some(agent_id))
        {
            self.next_prompt();
        }
    }

    /// Show a permission prompt now, or after the one already showing.
    fn ask_permission(&mut self, p: PendingPermission) {
        self.bell = true;
        if self.pending.is_none() {
            self.pending = Some(p);
            self.pending_since = Some(Instant::now());
            // The prompt is drawn over the chat, not over a worker's transcript or the
            // orchestrator panel: close both so the question cannot wait unseen.
            self.agents.view = None;
            self.orch_panel = None;
        } else {
            self.pending_more.push_back(p);
        }
    }

    /// Switch mode; it applies from the next message on.
    pub fn set_mode(&mut self, m: ChatMode) {
        self.mode = m;
        let when = if self.busy {
            " (from the next message)"
        } else {
            ""
        };
        self.notice(format!("mode {}{when}", m.describe()));
    }

    pub fn mode_command(&mut self, arg: Option<&str>) {
        match arg.map(ChatMode::parse) {
            None => {
                let all: Vec<&str> = ChatMode::ALL.iter().map(|m| m.name()).collect();
                self.notice(format!(
                    "mode {} (Shift-Tab cycles; /mode {})",
                    self.mode.describe(),
                    all.join("|")
                ));
            }
            Some(Some(m)) => self.set_mode(m),
            Some(None) => self.notice("unknown mode: use turbo, plan, ask or read-only"),
        }
    }

    /// Title of the input box: what Ctrl-C / Enter do right now.
    pub fn input_title(&self) -> String {
        if let Some((cmd, _)) = &self.shell_running {
            let cmd: String = cmd.chars().take(40).collect();
            return format!(" running !{cmd} (Ctrl-C stops it) ");
        }
        let q = self.queued.len();
        if self.compacting {
            " compacting (Enter queues your message · Esc/Ctrl-C stops it) ".into()
        } else if self.busy && q > 0 {
            format!(" message ({q} queued, sent when this turn ends · Up edits · Ctrl-C cancels) ")
        } else if let Some((_, tool)) = self.tools_running.first().filter(|_| self.busy) {
            format!(" message (Enter queues it until {tool} finishes · Esc/Ctrl-C stops it) ")
        } else if self.busy {
            " message (Enter sends it to the agent now · Esc/Ctrl-C cancels) ".into()
        } else if self.quit_armed.is_some_and(|t| t.elapsed() < QUIT_WINDOW) {
            " press Ctrl-C again to quit ".into()
        } else {
            " message (/help for commands) ".into()
        }
    }

    /// `/compact` was sent. Not a turn: nothing about the session's turns changes.
    pub fn compaction_started(&mut self) {
        self.busy = true;
        self.compacting = true;
        self.cancel_requested = false;
        self.completion = None;
        self.status = None;
        self.turn_started = Some(Instant::now());
    }

    pub fn compaction_ended(&mut self) {
        self.busy = false;
        self.compacting = false;
        self.cancel_requested = false;
        self.status = None;
        self.turn_started = None;
    }

    pub fn begin_turn(&mut self, text: &str) {
        self.empty_new_session = None;
        self.blocks.push(Block::User(text.to_string()));
        self.busy = true;
        // Not the last turn's: until this one is named, a cancel means "the running turn".
        self.turn_id = None;
        self.cancel_requested = false;
        self.completion = None;
        self.status = None;
        self.tools_running.clear();
        self.scroll.set(0);
        self.turn_started = Some(Instant::now());
        if !std::mem::take(&mut self.auto_turn) {
            self.history.push(text);
        }
    }

    /// After a finished turn: decide whether the goal needs another one. Returns the prompt to
    /// send, or `None` (goal met, blocked, out of turns, or no goal).
    pub fn goal_after_turn(&mut self) -> Option<String> {
        if !std::mem::take(&mut self.finished_turn) {
            return None;
        }
        let goal = self.goal.clone()?;
        let reply = self
            .blocks
            .iter()
            .rev()
            .take_while(|b| !matches!(b, Block::User(_)))
            .find_map(|b| match b {
                Block::Assistant(t) => Some(t.clone()),
                _ => None,
            })
            .unwrap_or_default();
        use crate::goal::{next_step, Step, MAX_TURNS};
        match next_step(&goal.text, &reply, goal.turns) {
            Step::Done => {
                self.notice(format!(
                    "\u{2713} goal met after {} turn(s): {}",
                    goal.turns, goal.text
                ));
                self.goal = None;
                None
            }
            Step::Blocked(why) => {
                self.notice(format!(
                    "goal blocked: {why}  (answer it, then /goal again)"
                ));
                self.goal = None;
                None
            }
            Step::OutOfTurns => {
                self.notice(format!("goal not met after {MAX_TURNS} turns; stopped (/goal <condition> to try again)"));
                self.goal = None;
                None
            }
            Step::Continue(prompt) => {
                let turns = goal.turns + 1;
                self.goal = Some(GoalState {
                    text: goal.text,
                    turns,
                });
                self.auto_turn = true;
                Some(prompt)
            }
        }
    }

    pub fn usage_report(&self) -> UsageReport {
        let u = &self.usage;
        UsageReport {
            input: u.input_tokens,
            cached: u.cache_read_tokens.min(u.input_tokens),
            output: u.output_tokens,
            model: u.model.clone().or(self.model.clone()),
            cost: self.estimated_cost(),
            price: self.price,
        }
    }

    /// The turn is over: take what was only about it out of the status line. A stopped turn is
    /// said in the chat instead, unless the chat shows it already.
    fn end_turn_status(&mut self) {
        // Still true afterwards: a plugin in trouble, usage that was not saved.
        let lasting = |m: &str| {
            m.starts_with(pipishrimp_plugins::NOTICE_PREFIX)
                || m.starts_with("token usage not saved")
        };
        if self.status.as_deref().is_some_and(lasting) {
            return;
        }
        if self.status.take().as_deref() != Some(pipishrimp_core::runtime::TURN_CANCELLED_MESSAGE) {
            return;
        }
        let shown = self
            .blocks
            .iter()
            .rev()
            .take_while(|b| !matches!(b, Block::User(_)))
            .any(|b| matches!(b, Block::Notice(n) if n.starts_with("tools cancelled: ")));
        if !shown {
            self.notice(pipishrimp_core::runtime::TURN_CANCELLED_MESSAGE);
        }
    }

    pub fn elapsed_secs(&self) -> u64 {
        self.turn_started.map_or(0, |t| t.elapsed().as_secs())
    }

    /// Whether the periodic timer needs to redraw the screen: spinners, elapsed time,
    /// or clearing the expired "press Ctrl-C again to quit" title.
    pub fn needs_tick_redraw(&mut self) -> bool {
        let quit_expired = self.quit_armed.is_some_and(|t| t.elapsed() >= QUIT_WINDOW);
        if quit_expired {
            self.quit_armed = None;
        }
        // The model list of an agent arrives from a thread that only fills a shared cache.
        let loading = self
            .orch_panel
            .as_ref()
            .is_some_and(|p| p.agent_menu.is_some());
        self.busy || self.agents.running_count() > 0 || quit_expired || loading
    }

    pub fn reset_session(&mut self, id: String) {
        self.blocks.clear();
        self.resumed = None;
        self.session_id = Some(id);
        self.restore_queued("switched session");
        self.queue_due = false;
        self.shell_context.clear();
        self.busy = false;
        self.compacting = false;
        self.tools_running.clear();
        self.pending = None;
        self.pending_more.clear();
        self.usage = TokenUsage::default();
        self.usage_at_price = TokenUsage::default();
        self.cost_before = 0.0;
        self.cost_before_unknown = false;
        self.agents.reset();
        self.orch_panel = None;
        self.goal = None;
        self.completion = None;
        self.status = None;
        self.turn_id = None;
        self.cancel_requested = false;
        self.finished_turn = false;
        self.auto_turn = false;
        self.steered_shown.clear();
        self.hidden_tool_ids.clear();
        self.held = None;
        self.pending_since = None;
        self.scroll.set(0);
        self.last_total.set(0);
        self.turn_started = None;
        self.sessions_fetch = super::menu::Fetch::Idle;
    }

    /// Add a turn's token usage to the session totals (context fill is the latest, not a sum).
    fn add_usage(&mut self, u: pipishrimp_protocol::TokenUsage) {
        self.usage.input_tokens += u.input_tokens;
        self.usage.output_tokens += u.output_tokens;
        self.usage.cache_read_tokens += u.cache_read_tokens;
        self.usage.cache_write_tokens += u.cache_write_tokens;
        self.usage.cache_write_1h_tokens += u.cache_write_1h_tokens;
        if u.context_window > 0 {
            self.usage.context_tokens = u.context_tokens;
            self.usage.context_window = u.context_window;
        }
        if u.model.is_some() {
            self.usage.model = u.model;
        }
    }
    pub fn apply_event(&mut self, env: EventEnvelope) {
        // A worker that asks for permission (ask mode) is answered here, in the main prompt:
        // its transcript is not interactive, and unanswered it would wait until its timeout.
        if let Event::PermissionRequest {
            request_id,
            tool,
            risk,
            ..
        } = &env.event
        {
            if let Some(w) = self.agents.worker_by_session(&env.session_id) {
                let worker = Some(w.id.clone());
                self.agents.route_worker_event(
                    &env.session_id,
                    &Event::StatusUpdate {
                        message: format!("waiting for your answer: {}", tool.name),
                    },
                );
                self.ask_permission(PendingPermission {
                    request_id: request_id.clone(),
                    tool: tool.clone(),
                    risk: *risk,
                    worker,
                });
                return;
            }
        }
        // A worker's own events flow under its own session id: they only feed its transcript.
        if self.agents.route_worker_event(&env.session_id, &env.event) {
            return;
        }
        if self
            .session_id
            .as_deref()
            .is_some_and(|s| s != env.session_id)
        {
            return;
        }
        if env.turn_id.is_some() {
            self.turn_id = env.turn_id.clone();
        }
        match &env.event {
            Event::ToolCall { tool } => self.tools_running.push((
                tool.id.clone(),
                super::tools::short_tool_name(&tool.name).to_string(),
            )),
            Event::ToolResult { id, .. } => self.tools_running.retain(|(i, _)| i != id),
            Event::ToolsCancelled { .. } | Event::TurnComplete { .. } | Event::Error { .. } => {
                self.tools_running.clear()
            }
            _ => {}
        }
        match env.event {
            Event::TextDelta { content } => match self.blocks.last_mut() {
                Some(Block::Assistant(s)) => s.push_str(&content),
                _ => self.blocks.push(Block::Assistant(content)),
            },
            Event::ReasoningDelta { content } => match self.blocks.last_mut() {
                Some(Block::Reasoning(s)) => s.push_str(&content),
                _ => self.blocks.push(Block::Reasoning(content)),
            },
            Event::ToolCall { tool } if tool.name == "spawn_agent" => {
                self.hidden_tool_ids.insert(tool.id, tool.name);
            }
            Event::ToolCall { tool } if tool.name == "update_plan" => {
                if let Some(steps) = plan_steps(&tool.arguments) {
                    self.hidden_tool_ids.insert(tool.id, tool.name);
                    self.blocks.push(Block::Plan(steps));
                } else {
                    self.blocks.push(Block::Tool {
                        id: tool.id,
                        name: tool.name,
                        args: tool.arguments,
                        result: None,
                        collapsed: true,
                    });
                }
            }
            Event::ToolCall { tool } => self.blocks.push(Block::Tool {
                id: tool.id,
                name: tool.name,
                args: tool.arguments,
                result: None,
                collapsed: true,
            }),
            Event::ToolResult { id, content, is_error, .. }
                if self.hidden_tool_ids.contains_key(&id) =>
            {
                let name = self.hidden_tool_ids.remove(&id).unwrap_or_default();
                // The `↳ spawned ...` notice or the plan block covers success; a failure stays visible.
                if is_error {
                    self.notice(format!(
                        "{name} failed: {}",
                        content.lines().next().unwrap_or("")
                    ));
                }
            }
            Event::ToolResult { id, content, is_error, .. } => {
                let slot = self.blocks.iter_mut().rev().find_map(|b| match b {
                    Block::Tool { id: i, result, .. } if *i == id => Some(result),
                    _ => None,
                });
                match slot {
                    Some(r) => *r = Some((content, is_error)),
                    None => self.notice(format!("tool result {id}: {content}")),
                }
            }
            Event::ToolsCancelled { tools, .. } => {
                let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
                self.notice(format!("tools cancelled: {}", names.join(", ")));
            }
            // The permission prompt already says why a deleting call needs confirmation.
            Event::StatusUpdate { message } if message.starts_with("⚠ destructive:") => {}
            Event::StatusUpdate { message }
                if message.starts_with(pipishrimp_core::NOT_INJECTED_PREFIX) =>
            {
                // The turn ended before it read the message: take it out of the transcript and
                // back to the input to send again.
                for t in std::mem::take(&mut self.steered_shown) {
                    if let Some(i) = self
                        .blocks
                        .iter()
                        .rposition(|b| matches!(b, Block::User(u) if *u == t))
                    {
                        self.blocks.remove(i);
                    }
                }
                let text = message[pipishrimp_core::NOT_INJECTED_PREFIX.len()..].to_string();
                self.queued.insert(0, text);
                self.restore_queued("the turn ended before your message reached it");
            }
            // The finish check asked for one more step: what follows is a new answer, not a
            // continuation of the last one (and the goal check reads the new one).
            Event::StatusUpdate { message }
                if message == pipishrimp_core::FINISH_CHECK_STATUS
                    || message == pipishrimp_core::REPLY_CUT_STATUS
                    || message == pipishrimp_core::REPLY_BLOCKED_STATUS
                    || message == pipishrimp_core::CUT_TOOL_CALL_STATUS
                    || message.starts_with(pipishrimp_core::runtime::MODEL_RETRY_PREFIX) =>
            {
                self.notice(message);
            }
            Event::StatusUpdate { message } if message == pipishrimp_core::INJECTED_STATUS => {
                self.steered_shown.clear();
                self.status = Some(message);
            }
            Event::StatusUpdate { message } => self.status = Some(message),
            Event::Compaction { before_tokens, after_tokens, summarized_messages } => self.notice(format!(
                "context compacted: ~{before_tokens} -> ~{after_tokens} tokens ({summarized_messages} messages summarised)"
            )),
            Event::PermissionRequest { request_id, tool, risk, .. } => {
                self.ask_permission(PendingPermission {
                    request_id,
                    tool,
                    risk,
                    worker: None,
                });
            }
            Event::CompletionUpdate { state, detail } => {
                self.completion = Some(state);
                if let Some(d) = detail {
                    // A rejection's detail goes on with command output; the status is one line.
                    self.status = Some(d.lines().next().unwrap_or("").to_string());
                }
            }
            Event::TurnComplete { token_usage } => {
                self.end_turn_status();
                if !self.cancel_requested
                    && self.turn_started.is_some_and(|t| t.elapsed() >= BELL_AFTER)
                {
                    self.bell = true;
                }
                if self.cancel_requested {
                    self.restore_queued("the turn was cancelled");
                }
                self.busy = false;
                self.finished_turn = true;
                self.queue_due = true;
                self.turn_started = None;
                self.cancel_requested = false;
                self.drop_main_prompts();
                if let Some(u) = token_usage {
                    self.add_usage(u);
                }
            }
            Event::Error { error, token_usage } => {
                self.end_turn_status();
                // A failed turn was paid for too.
                if let Some(u) = token_usage {
                    self.add_usage(u);
                }
                let hint = crate::model_hint::error_hint(
                    &error,
                    self.model.as_deref().unwrap_or_default(),
                );
                self.blocks.push(Block::Error(error));
                if let Some(h) = hint {
                    self.blocks.push(Block::Notice(h));
                }
                if self.goal.take().is_some() {
                    self.notice("goal stopped by the error (/goal <condition> to resume)");
                }
                self.restore_queued("the turn failed");
                self.drop_main_prompts();
                self.busy = false;
                self.turn_started = None;
                self.cancel_requested = false;
            }
            Event::AgentStarted { agent_id, agent_session_id, role, model, task, profile, .. } => {
                let text = self.agents.started_as(&agent_id, &agent_session_id, role, profile.as_deref(), &model, &task);
                self.blocks.push(Block::Agent { status: None, text });
                // Once per session: the owner should know the live view exists.
                if !std::mem::replace(&mut self.agents.watch_hint_shown, true) {
                    let name = self.agents.find(&agent_id).map_or_else(|| role_name(role).to_string(), |w| w.label().to_string());
                    self.notice(format!("worker {name} started: Ctrl-G then Enter watches it live"));
                }
            }
            Event::AgentActivity { agent_id, kind, summary } => self.agents.activity(&agent_id, kind, &summary),
            Event::AgentFinished { agent_id, status, summary, usage, cost_usd, elapsed_ms } => {
                self.drop_worker_prompts(&agent_id);
                let text = self.agents.finished(&agent_id, status, &summary, usage, cost_usd, elapsed_ms);
                self.blocks.push(Block::Agent { status: Some(status), text });
            }
            Event::CostUpdate { orchestrator_usd, workers_usd, saved_estimate_usd } => {
                self.agents.cost_update(orchestrator_usd, workers_usd, saved_estimate_usd)
            }
        }
    }

    pub fn toggle_tools(&mut self) {
        let any_collapsed = self.blocks.iter().any(|b| {
            matches!(
                b,
                Block::Tool {
                    collapsed: true,
                    ..
                }
            )
        });
        for b in &mut self.blocks {
            if let Block::Tool { collapsed, .. } = b {
                *collapsed = !any_collapsed;
            }
        }
    }

    pub fn on_paste(&mut self, text: &str) {
        if self.pending.is_some() {
            // Dropped, but it is not the silence that lets a held key answer.
            self.held = None;
            self.last_typed = Some(Instant::now());
        }
        if self.pending.is_none()
            && self.orch_panel.is_none()
            && !self.offer_awaiting()
            && self.agents.view.is_none()
            && !self.agents.focused
        {
            if self.history.browsing() && !text.is_empty() {
                self.history.keep_draft();
            }
            // Expand tabs and drop control chars so layout_input matches rendered cell widths.
            let mut clean = String::with_capacity(text.len());
            let mut chars = text.chars().peekable();
            while let Some(c) = chars.next() {
                match c {
                    '\r' => {
                        if chars.peek() == Some(&'\n') {
                            chars.next();
                        }
                        clean.push('\n');
                    }
                    '\n' => clean.push('\n'),
                    '\t' => clean.push_str("    "),
                    c if c.is_control() => {}
                    c => clean.push(c),
                }
            }
            self.input.insert_str(&clean);
            self.sync_menu();
        }
    }

    /// Ctrl-G: move the keyboard into / out of the agents panel.
    fn toggle_focus(&mut self) -> Action {
        if self.agents.focused {
            self.agents.focused = false;
            self.agents.clamp_selection();
        } else if self.agents.workers.is_empty() && !self.agents.enabled() {
            self.notice("no worker agents yet (/orchestrate on, then ask for something parallel)");
        } else {
            self.agents.focused = true;
            self.agents.hidden = false;
            self.agents.collapsed = false;
            self.agents.clamp_selection();
        }
        Action::None
    }

    /// Keys while the panel is focused. `None` = not ours, handle as usual.
    fn focus_key(&mut self, key: KeyEvent) -> Option<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') if !ctrl => self.agents.select_prev(),
            KeyCode::Down | KeyCode::Char('j') if !ctrl => self.agents.select_next(),
            KeyCode::Esc | KeyCode::Tab => {
                self.agents.focused = false;
                self.agents.clamp_selection();
            }
            KeyCode::Char(' ') => self.agents.collapsed = !self.agents.collapsed,
            KeyCode::Char('v') if !ctrl => self.agents.list_view = !self.agents.list_view,
            KeyCode::Enter => {
                self.open_selected();
            }
            KeyCode::Char('x') if !ctrl => return Some(self.cancel_agent(None)),
            // Typing must not leak into the input behind the panel.
            KeyCode::Char(_) if !ctrl => {}
            _ => return None,
        }
        Some(Action::None)
    }

    /// What Enter (or a click) does on the selected node: a live worker opens its transcript,
    /// `main` or a standby slot opens the orchestrator model panel on its tab.
    fn open_selected(&mut self) {
        if let Some(w) = self.agents.selected_worker() {
            self.agents.view = Some(w.id.clone());
            self.agents.view_scroll.set(0);
            self.agents.focused = false;
        } else if self.agents.enabled() {
            let tab = match self.agents.selected_item() {
                Some(Item::Ghost(i)) => Slot::tab(i),
                _ => 0,
            };
            if self.busy {
                self.notice("a turn is in progress (Ctrl-C to cancel)");
            } else {
                self.agents.focused = false;
                self.orch_open_at(tab);
            }
        }
    }

    /// Lines per wheel notch.
    const WHEEL_LINES: usize = 3;

    /// Mouse input (only while `/mouse on`): a left click and the wheel; everything else is
    /// ignored, and nothing ever reaches the input box or the history.
    pub fn on_mouse(&mut self, m: MouseEvent) {
        if !self.mouse
            || self.orch_panel.is_some()
            || self.pending.is_some()
            || self.offer_awaiting()
        {
            return;
        }
        let up = match m.kind {
            MouseEventKind::ScrollUp => true,
            MouseEventKind::ScrollDown => false,
            MouseEventKind::Down(MouseButton::Left) => return self.click(m.column, m.row),
            _ => return,
        };
        let n = Self::WHEEL_LINES;
        let a = &self.agents;
        if a.view.is_some() {
            let max = a.view_total.get().saturating_sub(a.view_h.get());
            let cur = a.view_scroll.get();
            a.view_scroll.set(if up {
                (cur + n).min(max)
            } else {
                cur.saturating_sub(n)
            });
        } else {
            let max = self.last_total.get().saturating_sub(self.view_h.get());
            let cur = self.scroll.get();
            self.scroll.set(if up {
                (cur + n).min(max)
            } else {
                cur.saturating_sub(n)
            });
        }
    }

    fn click(&mut self, x: u16, y: u16) {
        match self.agents.hit_at(x, y) {
            Some(Hit::Back) if self.agents.view.is_some() => self.agents.view = None,
            Some(Hit::Row(sel)) if self.agents.view.is_none() => {
                self.agents.sel = sel;
                self.agents.clamp_selection();
                self.open_selected();
            }
            _ => {}
        }
    }

    /// `/mouse on|off`: switch the setting (the caller toggles terminal capture) and save it.
    /// Returns the notice text.
    pub fn set_mouse(&mut self, on: bool) -> String {
        self.mouse = on;
        let saved = crate::onboarding::config::save_mouse(on);
        format!(
            "{}{}",
            self.mouse_text(),
            if saved { "" } else { " (this session only)" }
        )
    }

    /// `/mouse` with no argument, and the text after switching.
    pub fn mouse_text(&self) -> String {
        if self.mouse {
            "mouse: on. Click a row of the agents panel to open it; the wheel scrolls. While it is on, hold Shift (Option in Terminal.app/iTerm2) and drag to select text. /mouse off turns it off".into()
        } else {
            "mouse: off. Text selection works as usual. /mouse on enables clicking rows of the agents panel and wheel scrolling (then Shift/Option-drag selects text)".into()
        }
    }

    fn cancel_agent(&mut self, id: Option<String>) -> Action {
        let id = id.or_else(|| self.agents.selected_worker().map(|w| w.id.clone()));
        let Some(id) = id else { return Action::None };
        match self.agents.find_mut(&id) {
            Some(w) if w.running() && !w.cancelling => {
                w.cancelling = true;
                w.last_activity = Some((
                    pipishrimp_protocol::AgentActivityKind::Status,
                    "cancelling…".into(),
                ));
                Action::CancelAgent(id)
            }
            _ => Action::None,
        }
    }

    /// Keys in the full-screen worker transcript (read-only).
    fn view_key(&mut self, key: KeyEvent) -> Action {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let a = &mut self.agents;
        let page = a.view_h.get().saturating_sub(1).max(1);
        let max = a.view_total.get().saturating_sub(a.view_h.get());
        let up = |a: &Agents, n: usize| a.view_scroll.set((a.view_scroll.get() + n).min(max));
        let down = |a: &Agents, n: usize| a.view_scroll.set(a.view_scroll.get().saturating_sub(n));
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => a.view = None,
            KeyCode::Char('g') if ctrl => a.view = None,
            KeyCode::Up | KeyCode::Char('k') => up(a, 1),
            KeyCode::Down | KeyCode::Char('j') => down(a, 1),
            KeyCode::PageUp => up(a, page),
            KeyCode::PageDown => down(a, page),
            KeyCode::Home | KeyCode::Char('g') => up(a, usize::MAX / 2),
            KeyCode::End | KeyCode::Char('G') => a.view_scroll.set(0),
            KeyCode::Char('t') => {
                if let Some(id) = a.view.clone() {
                    if let Some(w) = a.find_mut(&id) {
                        w.transcript.toggle_tools();
                    }
                }
            }
            KeyCode::Left | KeyCode::Right => {
                let cur = a
                    .view
                    .as_deref()
                    .and_then(|id| a.workers.iter().position(|w| w.id == id));
                if let Some(i) = cur {
                    let n = a.workers.len();
                    let j = if key.code == KeyCode::Left {
                        (i + n - 1) % n
                    } else {
                        (i + 1) % n
                    };
                    let id = a.workers[j].id.clone();
                    a.select_worker(&id);
                    a.view = Some(id);
                    a.view_scroll.set(0);
                }
            }
            KeyCode::Char('x') => {
                let id = a.view.clone();
                return self.cancel_agent(id);
            }
            _ => {}
        }
        Action::None
    }

    /// Answer the prompt that is showing with `y`, `a` or `n`.
    fn answer_prompt(&mut self, c: char) -> Action {
        let Some(p) = self.pending.as_ref() else {
            return Action::None;
        };
        let d = match c {
            'y' => PermissionDecision::AllowOnce,
            'a' if p.destructive_reason().is_none() => PermissionDecision::AllowSession,
            'n' => PermissionDecision::Deny,
            _ => return Action::None,
        };
        let id = p.request_id.clone();
        let tool = super::tools::short_tool_name(&p.tool.name).to_string();
        if d == PermissionDecision::AllowSession {
            self.notice(format!("{tool} allowed for the rest of this session"));
        }
        self.next_prompt();
        Action::Permission(id, d)
    }

    /// When a held `y` / `a` / `n` becomes an answer; `None` when no key is waiting to.
    pub fn held_deadline(&self) -> Option<Instant> {
        self.held
            .as_ref()
            .filter(|h| h.answerable)
            .map(|h| h.at + self.answer_hold)
    }

    /// The timer side of [`Self::held_deadline`]: answer with the held key if its time has come.
    pub fn fire_held(&mut self, now: Instant) -> Action {
        if self.held_deadline().is_none_or(|t| now < t) {
            return Action::None;
        }
        let Some(h) = self.held.take() else {
            return Action::None;
        };
        let hidden = self.orch_panel.is_some()
            || (self.agents.view.is_some() && self.agents.viewed().is_some());
        let same = self
            .pending
            .as_ref()
            .is_some_and(|p| p.request_id == h.request_id);
        if hidden || !same || !self.input.is_empty() {
            return Action::None;
        }
        self.answer_prompt(h.c)
    }

    fn page(&self) -> usize {
        self.view_h.get().saturating_sub(1).max(1)
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        // An edit of a recalled entry ends history browsing; moving around in it does not.
        let recalled = self
            .history
            .browsing()
            .then(|| self.input.text().to_string());
        let a = self.on_key_inner(key);
        if !matches!(key.code, KeyCode::Up | KeyCode::Down)
            && recalled.is_some_and(|t| t != self.input.text())
        {
            self.history.keep_draft();
        }
        self.sync_menu();
        a
    }

    fn on_key_inner(&mut self, key: KeyEvent) -> Action {
        // The orchestrator panel owns the keyboard: nothing reaches the input box or history.
        if self.orch_panel.is_some() {
            return self.orch_key(key);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        // Whatever this key turns out to be, a key held from before it is no longer "lone".
        let held = self.held.take();
        if ctrl && key.code == KeyCode::Char('c') {
            if let Some((_, stop)) = &self.shell_running {
                stop.store(true, std::sync::atomic::Ordering::SeqCst);
                return Action::None;
            }
            if self.busy && !self.cancel_requested {
                self.cancel_requested = true;
                return Action::Cancel;
            }
            if self.busy {
                return Action::Quit; // the cancel did not take: a way out
            }
            if !self.input.is_empty() {
                // Clear, but keep it reachable with Up.
                let t = self.input.text().to_string();
                self.history.push(&t);
                self.input.clear();
                self.quit_armed = None;
                return Action::None;
            }
            if self.quit_armed.is_some_and(|t| t.elapsed() < QUIT_WINDOW) {
                return Action::Quit;
            }
            self.quit_armed = Some(Instant::now());
            return Action::None;
        }
        self.quit_armed = None;
        if ctrl && key.code == KeyCode::Char('l') {
            return Action::Redraw;
        }
        // Not drawn while a worker's transcript is open: keys then belong to that view.
        let prompt_hidden = self.agents.view.is_some() && self.agents.viewed().is_some();
        let plain = match key.code {
            KeyCode::Char(c) if !ctrl && !alt => Some(c),
            _ => None,
        };
        if let Some(h) = held {
            let same = !prompt_hidden
                && self
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.request_id == h.request_id);
            if same && (h.answerable || h.at.elapsed() < self.typing_hold) {
                let bare = key.modifiers.is_empty() && key.kind != KeyEventKind::Repeat;
                if key.kind == KeyEventKind::Repeat {
                    // held down: not an answer
                    self.last_typed = Some(Instant::now());
                    return Action::None;
                } else if plain.is_some() {
                    // Another character right behind it: this is a message.
                    self.input.insert_char(h.c);
                    self.last_typed = Some(Instant::now());
                } else if h.answerable && bare && key.code == KeyCode::Enter {
                    return self.answer_prompt(h.c);
                } else if matches!(key.code, KeyCode::Backspace | KeyCode::Delete) {
                    // taken back
                    self.last_typed = Some(Instant::now());
                    return Action::None;
                }
            }
        }
        if self.pending.is_some() && !prompt_hidden {
            if matches!(key.code, KeyCode::Backspace | KeyCode::Delete) {
                self.last_typed = Some(Instant::now());
            }
            // Someone writing a message is not answering the prompt: a draft, or a key a moment
            // ago, keeps `y` / `a` / `n` out of it. Any other printable key starts a draft, in the
            // grace window too (dropping it would make the next letter look like the first).
            let typing = !self.input.is_empty()
                || self
                    .last_typed
                    .is_some_and(|t| t.elapsed() < self.typing_hold);
            let starts_draft = key.kind != KeyEventKind::Repeat
                && plain.is_some_and(|c| !matches!(c, 'y' | 'a' | 'n'));
            if typing || starts_draft {
                if let Some(a) = self.prompt_draft_key(key) {
                    return a;
                }
            }
        }
        if let Some(p) = self.pending.as_ref().filter(|_| !prompt_hidden) {
            let in_grace = self
                .pending_since
                .is_some_and(|t| t.elapsed() < self.prompt_grace);
            let answer = plain.filter(|c| matches!(c, 'y' | 'a' | 'n'));
            // A held key repeats, and keys typed before the prompt was on screen are in flight:
            // neither answers it (one `y` held down would approve every queued call).
            let early = key.kind == KeyEventKind::Repeat || in_grace;
            if let Some(c) = answer {
                // A deleting call is confirmed every single time: there is no session grant.
                let valid = c != 'a' || p.destructive_reason().is_none();
                let answerable = valid && !early;
                if answerable && self.answer_hold.is_zero() {
                    return self.answer_prompt(c);
                }
                if key.kind != KeyEventKind::Repeat {
                    self.held = Some(HeldKey {
                        c,
                        at: Instant::now(),
                        request_id: p.request_id.clone(),
                        answerable,
                    });
                }
                if !answerable {
                    self.last_typed = Some(Instant::now());
                }
            } else if key.code == KeyCode::Esc && !early {
                return self.answer_prompt('n');
            }
            return Action::None;
        }
        if self.offer_awaiting() {
            return self.offer_key(key);
        }
        if self.agents.view.is_some() {
            return self.view_key(key);
        }
        if ctrl && key.code == KeyCode::Char('g') {
            return self.toggle_focus();
        }
        if self.agents.focused {
            if let Some(a) = self.focus_key(key) {
                return a;
            }
        }
        if let Some(a) = self.menu_key(key) {
            return a;
        }
        match key.code {
            KeyCode::Char('d') if ctrl && self.input.is_empty() => Action::Quit,
            KeyCode::Char('d') if ctrl => {
                self.input.delete();
                Action::None
            }
            KeyCode::Char('t') if ctrl => {
                self.toggle_tools();
                Action::None
            }
            KeyCode::Char('j') if ctrl => {
                self.input.insert_char('\n');
                Action::None
            }
            KeyCode::Char('a') if ctrl => {
                self.input.home();
                Action::None
            }
            KeyCode::Char('e') if ctrl => {
                self.input.end();
                Action::None
            }
            KeyCode::Char('u') if ctrl => {
                self.input.kill_to_start();
                self.last_typed = Some(Instant::now());
                Action::None
            }
            KeyCode::Char('k') if ctrl => {
                self.input.kill_to_end();
                self.last_typed = Some(Instant::now());
                Action::None
            }
            KeyCode::Char('w') if ctrl => {
                self.input.delete_word();
                self.last_typed = Some(Instant::now());
                Action::None
            }
            KeyCode::Char('b') if alt => {
                self.input.word_left();
                Action::None
            }
            KeyCode::Char('f') if alt => {
                self.input.word_right();
                Action::None
            }
            KeyCode::BackTab => {
                self.set_mode(self.mode.next());
                Action::None
            }
            // The draft stays: interrupting the turn must not cost what was typed.
            KeyCode::Esc if self.busy && !self.cancel_requested => {
                self.cancel_requested = true;
                Action::Cancel
            }
            KeyCode::Esc => {
                // Cleared, but reachable with Up.
                if !self.input.is_empty() {
                    let t = self.input.text().to_string();
                    self.history.push(&t);
                    self.input.clear();
                }
                Action::None
            }
            KeyCode::Enter => {
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
                {
                    self.input.insert_char('\n');
                    return Action::None;
                }
                if self.input.at_end() && self.input.text().ends_with('\\') {
                    self.input.backspace();
                    self.input.insert_char('\n');
                    return Action::None;
                }
                let text = self.input.text().trim().to_string();
                if text.is_empty() {
                    return Action::None;
                }
                // What a command answers is at the bottom.
                self.scroll.set(0);
                if let Some(cmd) = text.strip_prefix('!').map(str::trim) {
                    if cmd.is_empty() {
                        return Action::None;
                    }
                    if self.busy || self.shell_running.is_some() {
                        self.notice("something is running: run ! commands when it is done");
                        return Action::None;
                    }
                    let cmd = cmd.to_string();
                    self.history.push(&text);
                    self.input.clear();
                    return Action::Shell(cmd);
                }
                if let Some(cmd) = parse_command(&text) {
                    self.input.clear();
                    if let Command::Mode(arg) = &cmd {
                        self.mode_command(arg.as_deref());
                        return Action::None;
                    }
                    if cmd == Command::Help {
                        let t = help_text(&self.catalog);
                        self.notice(t);
                        return Action::None;
                    }
                    // Bare `/model` opens the model picker (the `/model ` argument menu), when
                    // there is anything to pick from: a model, built-in suggestions or a provider
                    // to ask. Otherwise the app explains (no provider set up yet).
                    let can_pick = self.model_source.is_some()
                        || !super::commands::model_candidates(&self.arg_data()).is_empty();
                    if cmd == Command::Model(None) && can_pick {
                        self.input.set("/model ");
                        self.menu_ui.dismissed = None;
                        return Action::None;
                    }
                    return Action::Command(cmd);
                }
                if self.busy {
                    self.history.push(&text);
                    self.input.clear();
                    return Action::Steer(text);
                }
                self.input.clear();
                Action::Submit(text)
            }
            KeyCode::Backspace if alt || ctrl => {
                self.input.delete_word();
                self.last_typed = Some(Instant::now());
                Action::None
            }
            KeyCode::Backspace => {
                self.input.backspace();
                self.last_typed = Some(Instant::now());
                Action::None
            }
            KeyCode::Delete => {
                self.input.delete();
                self.last_typed = Some(Instant::now());
                Action::None
            }
            KeyCode::Left if ctrl || alt => {
                self.input.word_left();
                Action::None
            }
            KeyCode::Right if ctrl || alt => {
                self.input.word_right();
                Action::None
            }
            KeyCode::Left => {
                self.input.left();
                Action::None
            }
            KeyCode::Right => {
                self.input.right();
                Action::None
            }
            KeyCode::Home => {
                self.input.home();
                Action::None
            }
            KeyCode::End => {
                self.input.end();
                Action::None
            }
            KeyCode::Up if self.input.is_empty() && !self.queued.is_empty() => {
                // Take the last queued message back to edit it.
                let t = self.queued.pop().unwrap_or_default();
                self.input.set(&t);
                Action::None
            }
            KeyCode::Up => {
                if !self.input.up() {
                    let cur = self.input.text().to_string();
                    if let Some(h) = self.history.prev(&cur) {
                        let h = h.to_string();
                        self.input.set(&h);
                    }
                }
                Action::None
            }
            KeyCode::Down => {
                if !self.input.down() && self.history.browsing() {
                    if let Some(h) = self.history.newer() {
                        let h = h.to_string();
                        self.input.set(&h);
                    }
                }
                Action::None
            }
            KeyCode::PageUp => {
                let max = self.last_total.get().saturating_sub(self.view_h.get());
                self.scroll.set((self.scroll.get() + self.page()).min(max));
                Action::None
            }
            KeyCode::PageDown => {
                self.scroll
                    .set(self.scroll.get().saturating_sub(self.page()));
                Action::None
            }
            KeyCode::Char(c) if !ctrl => {
                self.input.insert_char(c);
                self.last_typed = Some(Instant::now());
                Action::None
            }
            _ => Action::None,
        }
    }

    /// A key that belongs to the message being written while a permission prompt is up.
    /// `None`: not an input key (Esc and the like), the prompt decides.
    fn prompt_draft_key(&mut self, key: KeyEvent) -> Option<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            // The whole draft, not the current line: the prompt's hint says Ctrl-U and then y / a / n.
            KeyCode::Char('u') if ctrl => {
                if !self.input.is_empty() {
                    let t = self.input.text().to_string();
                    self.history.push(&t);
                    self.input.clear();
                }
            }
            KeyCode::Char('k') if ctrl => self.input.kill_to_end(),
            KeyCode::Char('w') if ctrl => {
                self.input.delete_word();
            }
            KeyCode::Char('a') if ctrl => self.input.home(),
            KeyCode::Char('e') if ctrl => self.input.end(),
            KeyCode::Char('j') if ctrl => self.input.insert_char('\n'),
            KeyCode::Char(c) if !ctrl => self.input.insert_char(c),
            KeyCode::Backspace if alt || ctrl => {
                self.input.delete_word();
            }
            KeyCode::Backspace => {
                self.input.backspace();
            }
            KeyCode::Delete => {
                self.input.delete();
            }
            KeyCode::Left => {
                self.input.left();
            }
            KeyCode::Right => {
                self.input.right();
            }
            KeyCode::Home => self.input.home(),
            KeyCode::End => self.input.end(),
            KeyCode::Enter => {
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
                {
                    self.input.insert_char('\n');
                    self.last_typed = Some(Instant::now());
                    return Some(Action::None);
                }
                self.last_typed = Some(Instant::now());
                let text = self.input.text().trim().to_string();
                // Commands wait until the prompt is answered; a message goes to the agent.
                if text.is_empty() || text.starts_with(['/', '!']) || !self.busy {
                    return Some(Action::None);
                }
                self.history.push(&text);
                self.input.clear();
                return Some(Action::Steer(text));
            }
            _ => return None,
        }
        // Editing a draft is typing as much as adding to it: erasing one and starting over must
        // not leave the next `a` free to grant the tool.
        self.last_typed = Some(Instant::now());
        Some(Action::None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::agents::Sel;
    use crate::tui::commands::CommandCatalog;

    fn env(e: Event) -> EventEnvelope {
        EventEnvelope {
            session_id: "s1".into(),
            turn_id: Some("t1".into()),
            seq: 1,
            event: e,
        }
    }
    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }
    fn asking() -> ChatState {
        let mut s = ChatState {
            session_id: Some("s1".into()),
            typing_hold: Duration::from_secs(60),
            ..Default::default()
        };
        s.begin_turn("go");
        s.apply_event(env(Event::PermissionRequest {
            request_id: "p1".into(),
            tool: ToolCall {
                id: "c1".into(),
                name: "write_file".into(),
                arguments: "{}".into(),
                extra_content: None,
            },
            risk: RiskLevel::Medium,
            suggested_scope: None,
        }));
        assert!(s.pending.is_some());
        s
    }

    /// A prompt with the app's real timings.
    fn asking_live(shown_ago: Duration) -> ChatState {
        let mut s = asking();
        s.prompt_grace = PROMPT_GRACE;
        s.typing_hold = TYPING_HOLD;
        s.answer_hold = ANSWER_HOLD;
        s.pending_since = Some(Instant::now() - shown_ago);
        s
    }
    fn type_burst(s: &mut ChatState, text: &str) {
        for c in text.chars() {
            assert_eq!(s.on_key(key(KeyCode::Char(c))), Action::None, "{c}");
        }
    }
    fn later() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[test]
    fn a_message_started_in_the_grace_window_grants_nothing() {
        let mut s = asking_live(Duration::from_millis(220));
        assert_eq!(s.on_key(key(KeyCode::Char('w'))), Action::None);
        // the grace is over by the second letter
        s.pending_since = Some(Instant::now() - Duration::from_millis(390));
        type_burst(&mut s, "ait, I wanted to look");
        assert_eq!(s.input.text(), "wait, I wanted to look");
        assert_eq!(s.fire_held(later()), Action::None);
        assert!(s.pending.is_some());
    }

    #[test]
    fn a_message_whose_first_letter_is_in_the_grace_window_keeps_it() {
        let mut s = asking_live(Duration::from_millis(300));
        assert_eq!(s.on_key(key(KeyCode::Char('a'))), Action::None);
        assert!(s.held_deadline().is_none(), "cannot answer from the grace");
        s.pending_since = Some(Instant::now() - Duration::from_millis(470));
        type_burst(&mut s, "ctually wait");
        assert_eq!(s.input.text(), "actually wait");
        assert_eq!(s.fire_held(later()), Action::None);
        assert!(s.pending.is_some());
    }

    #[test]
    fn a_burst_that_starts_with_an_answer_key_is_a_message() {
        for text in ["actually wait", "yes but first", "no, use sed", "aa"] {
            let mut s = asking_live(Duration::from_secs(5));
            type_burst(&mut s, text);
            assert_eq!(s.input.text(), text);
            assert_eq!(s.fire_held(later()), Action::None);
            assert!(s.pending.is_some());
        }
    }

    #[test]
    fn a_deliberate_single_press_answers_after_the_hold() {
        for (c, d) in [
            ('a', PermissionDecision::AllowSession),
            ('y', PermissionDecision::AllowOnce),
            ('n', PermissionDecision::Deny),
        ] {
            let mut s = asking_live(Duration::from_secs(5));
            assert_eq!(s.on_key(key(KeyCode::Char(c))), Action::None);
            let due = s.held_deadline().expect("armed");
            assert_eq!(s.fire_held(due - Duration::from_millis(1)), Action::None);
            assert_eq!(s.fire_held(due), Action::Permission("p1".into(), d));
            assert!(s.pending.is_none());
        }
        // Enter confirms at once
        let mut s = asking_live(Duration::from_secs(5));
        s.on_key(key(KeyCode::Char('y')));
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            Action::Permission("p1".into(), PermissionDecision::AllowOnce)
        );
    }

    #[test]
    fn a_held_answer_is_dropped_by_backspace_paste_and_other_keys() {
        for k in [key(KeyCode::Backspace), key(KeyCode::Left)] {
            let mut s = asking_live(Duration::from_secs(5));
            s.on_key(key(KeyCode::Char('a')));
            s.on_key(k);
            assert_eq!(s.fire_held(later()), Action::None);
            assert!(s.pending.is_some());
        }
        let mut s = asking_live(Duration::from_secs(5));
        s.on_key(key(KeyCode::Char('a')));
        s.on_paste("ctually wait");
        assert_eq!(s.fire_held(later()), Action::None);
    }

    #[test]
    fn modified_a_is_not_a_grant() {
        for m in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            let mut s = asking();
            assert_eq!(s.on_key(KeyEvent::new(KeyCode::Char('a'), m)), Action::None);
            assert!(s.pending.is_some());
        }
    }

    #[test]
    fn erasing_a_draft_counts_as_typing() {
        for k in [
            key(KeyCode::Backspace),
            key(KeyCode::Delete),
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        ] {
            let mut s = asking();
            s.input.set("x");
            if k.code == KeyCode::Delete || k.code == KeyCode::Char('k') {
                s.input.home();
            }
            s.last_typed = Instant::now().checked_sub(Duration::from_secs(120));
            s.on_key(k);
            assert!(s.input.is_empty(), "{k:?}");
            assert_eq!(s.on_key(key(KeyCode::Char('a'))), Action::None);
            assert!(s.pending.is_some(), "{k:?}");
            assert_eq!(s.input.text(), "a");
        }
    }

    #[test]
    fn erasing_before_the_prompt_appears_counts_as_typing() {
        for k in [
            key(KeyCode::Backspace),
            key(KeyCode::Delete),
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        ] {
            let mut s = ChatState {
                typing_hold: Duration::from_secs(60),
                ..Default::default()
            };
            s.input.set("x");
            if k.code == KeyCode::Delete || k.code == KeyCode::Char('k') {
                s.input.home();
            }
            s.on_key(k);
            assert!(s.last_typed.is_some(), "{k:?}");
        }
    }

    #[test]
    fn ctrl_u_clears_a_multi_line_draft_while_a_prompt_waits() {
        for home in [false, true] {
            let mut s = asking();
            s.input.set("x\nz");
            if home {
                s.input.home();
            }
            s.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
            assert!(s.input.is_empty());
            s.last_typed = None;
            assert_eq!(
                s.on_key(key(KeyCode::Char('y'))),
                Action::Permission("p1".into(), PermissionDecision::AllowOnce)
            );
        }
    }

    #[test]
    fn typing_a_message_never_answers_the_prompt() {
        // was typing when the prompt appeared
        let mut s = asking();
        s.last_typed = Some(Instant::now());
        for c in "ally yes no".chars() {
            assert_eq!(s.on_key(key(KeyCode::Char(c))), Action::None);
        }
        assert!(s.pending.is_some());
        assert_eq!(s.input.text(), "ally yes no");
        // a draft blocks the answer however old it is
        s.last_typed = None;
        assert_eq!(s.on_key(key(KeyCode::Char('y'))), Action::None);
        assert!(s.pending.is_some());
        // Enter sends the draft, the prompt stays
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            Action::Steer("ally yes noy".into())
        );
        assert!(s.pending.is_some());
        // a word that starts with another letter becomes a draft, its `a` grants nothing
        let mut s = asking();
        for c in "wait".chars() {
            assert_eq!(s.on_key(key(KeyCode::Char(c))), Action::None);
        }
        assert!(s.pending.is_some());
        assert_eq!(s.input.text(), "wait");
    }

    #[test]
    fn a_session_grant_is_announced() {
        let mut s = asking();
        assert_eq!(
            s.on_key(key(KeyCode::Char('a'))),
            Action::Permission("p1".into(), PermissionDecision::AllowSession)
        );
        assert!(s.blocks.iter().any(|b| matches!(b, Block::Notice(t)
            if t == "write_file allowed for the rest of this session")));
    }

    #[test]
    fn esc_interrupts_a_running_turn_and_keeps_the_draft() {
        let mut s = ChatState::default();
        s.begin_turn("go");
        s.input.set("half a thought");
        assert_eq!(s.on_key(key(KeyCode::Esc)), Action::Cancel);
        assert_eq!(s.input.text(), "half a thought");
        // idle: cleared, and Up brings it back
        let mut s = ChatState::default();
        s.input.set("never mind");
        assert_eq!(s.on_key(key(KeyCode::Esc)), Action::None);
        assert!(s.input.is_empty());
        s.on_key(key(KeyCode::Up));
        assert_eq!(s.input.text(), "never mind");
    }

    #[test]
    fn a_finished_turn_takes_its_status_along() {
        let complete = || Event::TurnComplete { token_usage: None };
        let status = |m: &str| Event::StatusUpdate { message: m.into() };
        let cancelled = pipishrimp_core::runtime::TURN_CANCELLED_MESSAGE;
        let said = |s: &ChatState| {
            s.blocks
                .iter()
                .filter(|b| matches!(b, Block::Notice(n) if n == cancelled))
                .count()
        };
        let mut s = ChatState::default();
        let run = |s: &mut ChatState, events: Vec<Event>| {
            s.begin_turn("go");
            for event in events {
                s.apply_event(env(event));
            }
        };
        let injected = status(pipishrimp_core::INJECTED_STATUS);
        run(&mut s, vec![injected, complete()]);
        assert_eq!((s.status.as_deref(), said(&s)), (None, 0));
        run(&mut s, vec![status(cancelled), complete()]);
        assert_eq!((s.status.as_deref(), said(&s)), (None, 1));
        // The cancelled tools are listed: the chat shows the stop already.
        let tools = Event::ToolsCancelled {
            tools: vec![],
            reason: pipishrimp_protocol::CancelReason::UserCancel,
        };
        run(&mut s, vec![tools, status(cancelled), complete()]);
        assert_eq!((s.status.as_deref(), said(&s)), (None, 1));
        run(&mut s, vec![status("plugin: x failed"), complete()]);
        assert_eq!(s.status.as_deref(), Some("plugin: x failed"));
    }

    #[test]
    fn a_new_turn_clears_the_old_status() {
        let mut s = ChatState {
            status: Some("turn cancelled".into()),
            ..Default::default()
        };
        s.begin_turn("again");
        assert_eq!(s.status, None);
    }

    #[test]
    fn a_message_sent_during_a_tool_call_is_called_queued() {
        let mut s = ChatState {
            session_id: Some("s1".into()),
            ..Default::default()
        };
        s.begin_turn("go");
        assert!(s.input_title().contains("to the agent now"));
        s.apply_event(env(Event::ToolCall {
            tool: ToolCall {
                id: "c1".into(),
                name: "execute_command".into(),
                arguments: "{}".into(),
                extra_content: None,
            },
        }));
        assert!(s
            .input_title()
            .contains("queues it until execute_command finishes"));
        s.steered("stop that".into(), true);
        assert!(matches!(s.blocks.last(), Some(Block::Notice(t))
            if t.contains("sees it when execute_command finishes")));
        s.tools_running.clear();
        assert!(s.input_title().contains("to the agent now"));
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }
    fn st() -> ChatState {
        ChatState {
            session_id: Some("s1".into()),
            ..Default::default()
        }
    }

    #[test]
    fn deltas_coalesce() {
        let mut s = st();
        for t in ["he", "llo"] {
            s.apply_event(env(Event::TextDelta { content: t.into() }));
        }
        s.apply_event(env(Event::ReasoningDelta {
            content: "hmm".into(),
        }));
        s.apply_event(env(Event::TextDelta {
            content: "!".into(),
        }));
        assert_eq!(
            s.blocks,
            vec![
                Block::Assistant("hello".into()),
                Block::Reasoning("hmm".into()),
                Block::Assistant("!".into())
            ]
        );
    }

    #[test]
    fn tool_result_pairs_and_toggle() {
        let mut s = st();
        s.apply_event(env(Event::ToolCall {
            tool: ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                extra_content: None,
            },
        }));
        s.apply_event(env(Event::ToolResult {
            id: "c1".into(),
            content: "ok".into(),
            is_error: false,
            images: vec![],
        }));
        assert!(
            matches!(&s.blocks[0], Block::Tool { result: Some((r, false)), collapsed: true, .. } if r == "ok")
        );
        s.toggle_tools();
        assert!(matches!(
            &s.blocks[0],
            Block::Tool {
                collapsed: false,
                ..
            }
        ));
        s.toggle_tools();
        assert!(matches!(
            &s.blocks[0],
            Block::Tool {
                collapsed: true,
                ..
            }
        ));
    }

    #[test]
    fn spawn_agent_tool_block_is_hidden_but_failures_show() {
        let mut s = st();
        let call = |id: &str| Event::ToolCall {
            tool: ToolCall {
                id: id.into(),
                name: "spawn_agent".into(),
                arguments: "{}".into(),
                extra_content: None,
            },
        };
        s.apply_event(env(call("c1")));
        s.apply_event(env(Event::ToolResult {
            id: "c1".into(),
            content: "{\"agentId\":\"a1\"}".into(),
            is_error: false,
            images: vec![],
        }));
        assert!(
            s.blocks.is_empty(),
            "no tool block, no stray notice: {:?}",
            s.blocks.len()
        );
        s.apply_event(env(call("c2")));
        s.apply_event(env(Event::ToolResult {
            id: "c2".into(),
            content: "too many agents".into(),
            is_error: true,
            images: vec![],
        }));
        assert!(
            matches!(s.blocks.last(), Some(Block::Notice(n)) if n.contains("spawn_agent failed") && n.contains("too many"))
        );
        assert!(s.hidden_tool_ids.is_empty());
    }

    #[test]
    fn ctrl_c_cancels_then_quits() {
        let mut s = st();
        s.begin_turn("hi");
        assert_eq!(s.on_key(ctrl('c')), Action::Cancel);
        assert_eq!(s.on_key(ctrl('c')), Action::Quit);
        let mut idle = st();
        assert_eq!(idle.on_key(ctrl('c')), Action::None);
        assert!(idle.input_title().contains("again to quit"));
        assert_eq!(idle.on_key(ctrl('c')), Action::Quit);
    }

    #[test]
    fn shift_tab_and_slash_mode_switch_the_permission_mode() {
        use pipishrimp_protocol::PermissionMode as P;
        let mut s = st();
        assert_eq!(s.mode, ChatMode::Turbo);
        assert_eq!(s.mode.permission(), P::AllowAll);
        assert_eq!(s.mode.prompt_suffix(), None);
        s.on_key(key(KeyCode::BackTab));
        assert_eq!(s.mode, ChatMode::Plan);
        assert_eq!(s.mode.permission(), P::AllowReadOnly);
        assert!(s.mode.prompt_suffix().unwrap().contains("PLAN MODE"));
        s.on_key(key(KeyCode::BackTab));
        assert_eq!((s.mode, s.mode.permission()), (ChatMode::Ask, P::Ask));
        s.on_key(key(KeyCode::BackTab));
        assert_eq!(
            (s.mode, s.mode.permission()),
            (ChatMode::ReadOnly, P::AllowReadOnly)
        );
        s.on_key(key(KeyCode::BackTab));
        assert_eq!(s.mode, ChatMode::Turbo);

        type_str(&mut s, "/mode plan");
        assert_eq!(s.on_key(key(KeyCode::Enter)), Action::None);
        assert_eq!(s.mode, ChatMode::Plan);
        assert!(matches!(s.blocks.last(), Some(Block::Notice(n)) if n.starts_with("mode plan:")));
        type_str(&mut s, "/mode sideways");
        s.on_key(key(KeyCode::Enter));
        assert_eq!(s.mode, ChatMode::Plan, "an unknown mode changes nothing");
        assert!(matches!(s.blocks.last(), Some(Block::Notice(n)) if n.contains("unknown mode")));
        type_str(&mut s, "/mode");
        s.on_key(key(KeyCode::Enter));
        assert!(
            matches!(s.blocks.last(), Some(Block::Notice(n)) if n.contains("Shift-Tab cycles"))
        );
        // Typing is unaffected: Shift-Tab never inserts anything.
        assert!(s.input.is_empty());
    }

    #[test]
    fn bang_runs_a_shell_command_and_its_output_rides_with_the_next_message() {
        let mut s = st();
        type_str(&mut s, "!git status");
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            Action::Shell("git status".into())
        );
        assert!(s.input.is_empty());
        s.shell_done("git status", "On branch main\nnothing to commit\n", Some(0));
        assert!(
            matches!(s.blocks.last(), Some(Block::Tool { name, result: Some((_, false)), .. }) if name == "!")
        );
        let p = s.with_shell_context("why is it clean?");
        assert!(p.starts_with("I ran these commands myself:\n<shell command=\"git status\" exit=\"0\">\nOn branch main"), "{p}");
        assert!(p.ends_with("</shell>\n\nwhy is it clean?"), "{p}");
        assert_eq!(s.with_shell_context("again"), "again", "sent once");
        // while a turn runs: not run
        s.begin_turn("x");
        type_str(&mut s, "!ls");
        assert_eq!(s.on_key(key(KeyCode::Enter)), Action::None);
        // a lone ! is nothing
        s.busy = false;
        s.input.clear();
        type_str(&mut s, "!");
        assert_eq!(s.on_key(key(KeyCode::Enter)), Action::None);
    }

    #[test]
    fn a_long_turn_or_a_prompt_rings_the_bell_a_short_or_cancelled_one_does_not() {
        let mut s = st();
        s.begin_turn("quick");
        s.apply_event(env(Event::TurnComplete { token_usage: None }));
        assert!(!s.bell);
        s.begin_turn("slow");
        s.turn_started = Some(Instant::now() - BELL_AFTER);
        s.apply_event(env(Event::TurnComplete { token_usage: None }));
        assert!(std::mem::take(&mut s.bell));
        s.begin_turn("slow, cancelled");
        s.turn_started = Some(Instant::now() - BELL_AFTER);
        s.on_key(ctrl('c'));
        s.apply_event(env(Event::TurnComplete { token_usage: None }));
        assert!(!s.bell);
        s.apply_event(env(Event::PermissionRequest {
            request_id: "r".into(),
            tool: ToolCall {
                id: "c".into(),
                name: "write_file".into(),
                arguments: "{}".into(),
                extra_content: None,
            },
            risk: RiskLevel::Medium,
            suggested_scope: None,
        }));
        assert!(s.bell);
    }

    #[test]
    fn the_transcript_exports_as_markdown() {
        let mut s = st();
        s.session_id = Some("abc".into());
        s.blocks = vec![
            Block::User("fix the bug".into()),
            Block::Reasoning("thinking".into()),
            Block::Tool {
                id: "1".into(),
                name: "execute_command".into(),
                args: r#"{"command":"cargo test"}"#.into(),
                result: Some(("...".into(), true)),
                collapsed: true,
            },
            Block::Assistant("Fixed it.".into()),
            Block::Diff("-a\n+b".into()),
        ];
        let md = s.transcript_markdown();
        assert!(
            md.starts_with("# pipishrimp conversation\n\nSession `abc`"),
            "{md}"
        );
        assert!(md.contains("\n## You\n\nfix the bug\n"), "{md}");
        assert!(
            md.contains("- `execute_command: cargo test` (failed)"),
            "{md}"
        );
        assert!(md.contains("\n## Agent\n\nFixed it.\n"), "{md}");
        assert!(md.contains("```diff\n-a\n+b\n```"), "{md}");
        assert!(!md.contains("thinking"));
    }

    #[test]
    fn a_steered_message_shows_at_once_and_one_the_turn_missed_comes_back() {
        let mut s = st();
        s.begin_turn("work");
        type_str(&mut s, "use tabs");
        let Action::Steer(t) = s.on_key(key(KeyCode::Enter)) else {
            panic!("not steered")
        };
        s.steered(t, true);
        assert!(matches!(s.blocks.last(), Some(Block::User(u)) if u == "use tabs"));
        assert!(s.queued.is_empty());
        s.apply_event(env(Event::StatusUpdate {
            message: format!("{}use tabs", pipishrimp_core::NOT_INJECTED_PREFIX),
        }));
        assert_eq!(s.input.text(), "use tabs");
        assert!(
            !s.blocks
                .iter()
                .any(|b| matches!(b, Block::User(u) if u == "use tabs")),
            "an undelivered message leaves the transcript"
        );
    }

    #[test]
    fn a_plan_call_shows_as_a_checklist_and_its_result_is_hidden() {
        let mut s = st();
        s.apply_event(env(Event::ToolCall {
            tool: ToolCall {
                id: "p1".into(),
                name: "update_plan".into(),
                arguments: r#"{"steps":[{"step":"read the code","status":"completed"},{"step":"fix it","status":"in_progress"}]}"#.into(),
                extra_content: None,
            },
        }));
        assert_eq!(
            s.blocks.last(),
            Some(&Block::Plan(vec![
                ("read the code".into(), "completed".into()),
                ("fix it".into(), "in_progress".into())
            ]))
        );
        s.apply_event(env(Event::ToolResult {
            id: "p1".into(),
            content: "plan updated".into(),
            is_error: false,
            images: vec![],
        }));
        assert!(matches!(s.blocks.last(), Some(Block::Plan(_))));
        assert!(s
            .transcript_markdown()
            .contains("- [x] read the code\n- [ ] fix it"));
    }

    #[test]
    fn ctrl_c_clears_typed_text_first_and_up_brings_it_back() {
        let mut s = st();
        type_str(&mut s, "half a thought");
        assert_eq!(s.on_key(ctrl('c')), Action::None);
        assert!(s.input.is_empty());
        // Clearing does not arm the quit: one more press only arms it.
        assert_eq!(s.on_key(ctrl('c')), Action::None);
        s.on_key(key(KeyCode::Up));
        assert_eq!(s.input.text(), "half a thought");
    }

    #[test]
    fn a_key_between_two_ctrl_c_disarms_the_quit() {
        let mut s = st();
        assert_eq!(s.on_key(ctrl('c')), Action::None);
        s.on_key(key(KeyCode::Left));
        assert_eq!(s.on_key(ctrl('c')), Action::None);
        s.quit_armed = Some(Instant::now() - QUIT_WINDOW);
        assert_eq!(s.on_key(ctrl('c')), Action::None, "too late: arms again");
    }

    #[test]
    fn enter_while_busy_queues_and_the_queue_is_sent_after_the_turn() {
        let mut s = st();
        s.begin_turn("first");
        type_str(&mut s, "also do b");
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            Action::Steer("also do b".into())
        );
        // the core had no running turn to take it: queued
        s.steered("also do b".into(), false);
        type_str(&mut s, "and c");
        assert_eq!(s.on_key(key(KeyCode::Enter)), Action::Steer("and c".into()));
        s.steered("and c".into(), false);
        assert!(s.input.is_empty());
        assert!(s.input_title().contains("2 queued"));
        assert_eq!(s.queued_after_turn(), None, "not while the turn runs");
        s.apply_event(env(Event::TurnComplete { token_usage: None }));
        assert_eq!(s.queued_after_turn().as_deref(), Some("also do b\n\nand c"));
        assert_eq!(s.queued_after_turn(), None);
    }

    #[test]
    fn up_on_an_empty_input_takes_the_queued_message_back() {
        let mut s = st();
        s.begin_turn("first");
        type_str(&mut s, "oops, typo");
        if let Action::Steer(t) = s.on_key(key(KeyCode::Enter)) {
            s.steered(t, false);
        }
        s.on_key(key(KeyCode::Up));
        assert_eq!(s.input.text(), "oops, typo");
        assert!(s.queued.is_empty());
    }

    #[test]
    fn a_cancelled_or_failed_turn_puts_the_queue_back_in_the_input() {
        let mut s = st();
        s.begin_turn("first");
        type_str(&mut s, "next");
        if let Action::Steer(t) = s.on_key(key(KeyCode::Enter)) {
            s.steered(t, false);
        }
        assert_eq!(s.on_key(ctrl('c')), Action::Cancel);
        s.apply_event(env(Event::TurnComplete { token_usage: None }));
        assert_eq!(s.queued_after_turn(), None);
        assert_eq!(s.input.text(), "next");

        let mut s = st();
        s.begin_turn("first");
        type_str(&mut s, "next");
        if let Action::Steer(t) = s.on_key(key(KeyCode::Enter)) {
            s.steered(t, false);
        }
        s.apply_event(env(Event::Error {
            error: "boom".into(),
            token_usage: None,
        }));
        assert_eq!(s.input.text(), "next");
        assert!(s.queued.is_empty());
    }

    #[test]
    fn a_queue_that_meets_a_core_started_turn_waits_for_its_end() {
        let mut s = st();
        s.queued.push("next".into());
        // what try_send_user_turn leaves behind when the core is busy with its own turn
        s.begin_turn("next");
        s.queued.clear();
        s.busy = false;
        s.blocks
            .push(Block::Error("session x already has a running turn".into()));
        s.requeue_after_failed_send("next".into());
        assert_eq!(s.queued, vec!["next".to_string()]);
        assert!(s.busy);
        assert!(!s
            .blocks
            .iter()
            .any(|b| matches!(b, Block::Error(_) | Block::User(_))));
        s.apply_event(env(Event::TurnComplete { token_usage: None }));
        assert_eq!(s.queued_after_turn().as_deref(), Some("next"));
    }

    #[test]
    fn a_queue_that_cannot_be_sent_for_another_reason_goes_back_to_the_input() {
        let mut s = st();
        s.blocks.push(Block::Error("not connected".into()));
        s.requeue_after_failed_send("next".into());
        assert!(s.queued.is_empty() && !s.busy);
        assert_eq!(s.input.text(), "next");
    }

    #[test]
    fn switching_session_puts_the_queue_back_in_the_input() {
        let mut s = st();
        s.begin_turn("first");
        type_str(&mut s, "do it in this session");
        if let Action::Steer(t) = s.on_key(key(KeyCode::Enter)) {
            s.steered(t, false);
        }
        s.reset_session("other".into());
        assert!(s.queued.is_empty());
        assert_eq!(s.input.text(), "do it in this session");
        s.apply_event(EventEnvelope {
            session_id: "other".into(),
            ..env(Event::TurnComplete { token_usage: None })
        });
        assert_eq!(s.queued_after_turn(), None);
    }

    #[test]
    fn a_workers_permission_request_is_asked_in_the_main_prompt_and_queued_behind_others() {
        let mut s = st();
        s.session_id = Some("main".into());
        s.agents.started_as(
            "a1",
            "w1",
            pipishrimp_protocol::AgentRole::Code,
            None,
            "m",
            "task one",
        );
        s.agents.started_as(
            "a2",
            "w2",
            pipishrimp_protocol::AgentRole::Code,
            None,
            "m",
            "task two",
        );
        let ask = |sid: &str, rid: &str| EventEnvelope {
            session_id: sid.into(),
            ..env(Event::PermissionRequest {
                request_id: rid.into(),
                tool: ToolCall {
                    id: "c".into(),
                    name: "write_file".into(),
                    arguments: "{}".into(),
                    extra_content: None,
                },
                risk: RiskLevel::Medium,
                suggested_scope: None,
            })
        };
        s.apply_event(ask("w1", "r1"));
        s.apply_event(ask("w2", "r2"));
        assert_eq!(s.pending.as_ref().unwrap().worker.as_deref(), Some("a1"));
        // the main turn ending does not drop a worker's question
        s.apply_event(EventEnvelope {
            session_id: "main".into(),
            ..env(Event::TurnComplete { token_usage: None })
        });
        assert_eq!(s.pending.as_ref().unwrap().request_id, "r1");
        assert_eq!(
            s.on_key(key(KeyCode::Char('y'))),
            Action::Permission("r1".into(), PermissionDecision::AllowOnce)
        );
        assert_eq!(s.pending.as_ref().unwrap().request_id, "r2");
        assert_eq!(
            s.on_key(key(KeyCode::Char('n'))),
            Action::Permission("r2".into(), PermissionDecision::Deny)
        );
        assert!(s.pending.is_none());
    }

    #[test]
    fn esc_cancels_a_running_turn_once_and_then_clears_the_draft() {
        let mut s = st();
        s.begin_turn("first");
        type_str(&mut s, "draft");
        assert_eq!(s.on_key(key(KeyCode::Esc)), Action::Cancel);
        assert_eq!(s.input.text(), "draft");
        assert_eq!(s.on_key(key(KeyCode::Esc)), Action::None, "only once");
        assert!(s.input.is_empty());
    }

    #[test]
    fn a_new_prompt_ignores_keys_for_a_moment_and_a_held_key_answers_nothing() {
        let ask = |s: &mut ChatState, rid: &str| {
            s.apply_event(env(Event::PermissionRequest {
                request_id: rid.into(),
                tool: ToolCall {
                    id: "c".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                    extra_content: None,
                },
                risk: RiskLevel::High,
                suggested_scope: None,
            }))
        };
        let mut s = st();
        s.prompt_grace = Duration::from_secs(60);
        ask(&mut s, "p1");
        // typed text that arrives right after the prompt does not answer it
        assert_eq!(s.on_key(key(KeyCode::Char('y'))), Action::None);
        assert!(s.pending.is_some());
        // once it has been on screen a while, a key answers it ...
        s.pending_since = Some(Instant::now() - Duration::from_secs(61));
        let repeat =
            KeyEvent::new_with_kind(KeyCode::Char('y'), KeyModifiers::NONE, KeyEventKind::Repeat);
        // ... but a repeat of a held key does not
        assert_eq!(s.on_key(repeat), Action::None);
        assert!(s.pending.is_some());
        assert_eq!(
            s.on_key(key(KeyCode::Char('y'))),
            Action::Permission("p1".into(), PermissionDecision::AllowOnce)
        );
    }

    #[test]
    fn a_prompt_leaves_a_worker_view_so_it_is_seen_before_it_can_be_answered() {
        let mut s = st();
        s.agents.started_as(
            "a1",
            "w1",
            pipishrimp_protocol::AgentRole::Code,
            None,
            "m",
            "task",
        );
        s.agents.view = Some("a1".into());
        s.apply_event(env(Event::PermissionRequest {
            request_id: "p1".into(),
            tool: ToolCall {
                id: "c".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                extra_content: None,
            },
            risk: RiskLevel::High,
            suggested_scope: None,
        }));
        assert!(s.agents.view.is_none());
        assert!(s.pending.is_some());
    }

    #[test]
    fn a_message_that_starts_with_a_path_is_sent_not_taken_for_a_command() {
        assert_eq!(parse_command("/Users/me/notes.md explain this"), None);
        assert_eq!(parse_command("/tmp/x"), None);
        assert!(matches!(
            parse_command("/nosuchcommand"),
            Some(Command::Unknown(_))
        ));
        let mut s = st();
        type_str(&mut s, "/tmp/x.log why did it fail");
        assert!(
            matches!(s.on_key(key(KeyCode::Enter)), Action::Submit(t) if t.starts_with("/tmp/x.log"))
        );
    }

    #[test]
    fn permission_keys() {
        for (c, d) in [
            ('y', PermissionDecision::AllowOnce),
            ('a', PermissionDecision::AllowSession),
            ('n', PermissionDecision::Deny),
        ] {
            let mut s = st();
            s.apply_event(env(Event::PermissionRequest {
                request_id: "p1".into(),
                tool: ToolCall {
                    id: "c".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                    extra_content: None,
                },
                risk: RiskLevel::High,
                suggested_scope: None,
            }));
            assert_eq!(s.on_key(key(KeyCode::Char('x'))), Action::None);
            assert!(s.pending.is_some());
            // the `x` started a draft: nothing answers until it is gone
            assert_eq!(s.on_key(key(KeyCode::Char(c))), Action::None);
            assert!(s.pending.is_some());
            s.input.clear();
            assert_eq!(
                s.on_key(key(KeyCode::Char(c))),
                Action::Permission("p1".into(), d)
            );
            assert!(s.pending.is_none());
        }
    }

    #[test]
    fn deleting_calls_have_no_session_grant_key() {
        let mut s = st();
        s.apply_event(env(Event::PermissionRequest {
            request_id: "p1".into(),
            tool: ToolCall {
                id: "c".into(),
                name: "execute_command".into(),
                arguments: r#"{"command":"rm -rf build"}"#.into(),
                extra_content: None,
            },
            risk: RiskLevel::High,
            suggested_scope: None,
        }));
        assert!(s.pending.as_ref().unwrap().destructive_reason().is_some());
        // `a` does nothing for a deleting call; the prompt stays.
        assert_eq!(s.on_key(key(KeyCode::Char('a'))), Action::None);
        assert!(s.pending.is_some());
        assert_eq!(
            s.on_key(key(KeyCode::Char('y'))),
            Action::Permission("p1".into(), PermissionDecision::AllowOnce)
        );
    }

    #[test]
    fn input_submit_and_multiline() {
        let mut s = st();
        for c in "a\\".chars() {
            s.on_key(key(KeyCode::Char(c)));
        }
        s.on_key(key(KeyCode::Enter));
        s.on_key(key(KeyCode::Char('b')));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        s.on_key(key(KeyCode::Char('c')));
        assert_eq!(s.input.text(), "a\nb\nc");
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            Action::Submit("a\nb\nc".into())
        );
        assert!(s.input.is_empty());
    }

    #[test]
    fn commands() {
        assert_eq!(parse_command("/sessions"), Some(Command::Sessions));
        assert_eq!(parse_command("/sessions all"), Some(Command::SessionsAll));
        assert_eq!(parse_command("/clear"), Some(Command::New));
        assert_eq!(
            parse_command("/rename  auth   refactor "),
            Some(Command::Rename("auth   refactor".into()))
        );
        assert_eq!(
            parse_command("/delete abc-123"),
            Some(Command::Delete("abc-123".into()))
        );
        // without their argument they are unknown (the menu fills the argument in first)
        assert!(matches!(
            parse_command("/rename"),
            Some(Command::Unknown(_))
        ));
        assert_eq!(
            parse_command("/resume abc"),
            Some(Command::Resume("abc".into()))
        );
        assert_eq!(parse_command("/new"), Some(Command::New));
        assert_eq!(parse_command("/provider"), Some(Command::Provider));
        assert_eq!(parse_command("/retry"), Some(Command::Retry));
        assert_eq!(parse_command("/model"), Some(Command::Model(None)));
        assert_eq!(parse_command("/effort"), Some(Command::Effort(None)));
        assert_eq!(
            parse_command("/effort LOW"),
            Some(Command::Effort(Some("low".into())))
        );
        assert_eq!(
            parse_command("/effort default"),
            Some(Command::Effort(Some("default".into())))
        );
        assert_eq!(
            parse_command("/model x-1"),
            Some(Command::Model(Some("x-1".into())))
        );
        assert_eq!(parse_command("/context"), Some(Command::Context));
        assert_eq!(parse_command("/research"), Some(Command::Research(None)));
        assert_eq!(
            parse_command("/research run"),
            Some(Command::Research(Some("run".into())))
        );
        assert_eq!(parse_command("/quit"), Some(Command::Quit));
        assert_eq!(parse_command("/compact"), Some(Command::Compact(None)));
        assert_eq!(
            parse_command("/compact keep the API notes"),
            Some(Command::Compact(Some("keep the API notes".into())))
        );
        assert!(matches!(
            parse_command("/resume"),
            Some(Command::Unknown(_))
        ));
        assert_eq!(parse_command("hello"), None);
        let mut s = st();
        for c in "/new".chars() {
            s.on_key(key(KeyCode::Char(c)));
        }
        assert_eq!(s.on_key(key(KeyCode::Enter)), Action::Command(Command::New));
    }

    #[test]
    fn usage_and_completion() {
        let mut s = st();
        s.begin_turn("x");
        s.apply_event(env(Event::CompletionUpdate {
            state: CompletionState::Verifying,
            detail: None,
        }));
        s.apply_event(env(Event::TurnComplete {
            token_usage: Some(TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                model: Some("m".into()),
                ..Default::default()
            }),
        }));
        assert!(!s.busy);
        assert_eq!((s.usage.input_tokens, s.usage.output_tokens), (10, 5));
        assert_eq!(s.completion, Some(CompletionState::Verifying));
    }

    #[test]
    fn other_session_events_ignored() {
        let mut s = st();
        let mut e = env(Event::TextDelta {
            content: "x".into(),
        });
        e.session_id = "other".into();
        s.apply_event(e);
        assert!(s.blocks.is_empty());
    }

    fn type_str(s: &mut ChatState, t: &str) {
        for c in t.chars() {
            s.on_key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn line_editing_keys() {
        let mut s = st();
        type_str(&mut s, "hello world");
        s.on_key(key(KeyCode::Left));
        s.on_key(key(KeyCode::Backspace));
        assert_eq!(s.input.text(), "hello word");
        s.on_key(ctrl('a'));
        s.on_key(key(KeyCode::Delete));
        assert_eq!(s.input.text(), "ello word");
        s.on_key(ctrl('e'));
        s.on_key(ctrl('w'));
        assert_eq!(s.input.text(), "ello ");
        s.on_key(ctrl('u'));
        assert_eq!(s.input.text(), "");
        type_str(&mut s, "ab");
        s.on_key(key(KeyCode::Home));
        s.on_key(ctrl('k'));
        assert_eq!(s.input.text(), "");
        type_str(&mut s, "junk");
        s.on_key(key(KeyCode::Esc));
        assert!(s.input.is_empty());
        assert_eq!(s.on_key(ctrl('l')), Action::Redraw);
    }

    #[test]
    fn history_up_down_and_draft() {
        let mut s = st();
        for m in ["first", "second"] {
            type_str(&mut s, m);
            assert_eq!(s.on_key(key(KeyCode::Enter)), Action::Submit(m.into()));
            s.begin_turn(m);
            s.busy = false;
        }
        type_str(&mut s, "draft");
        s.on_key(key(KeyCode::Up));
        assert_eq!(s.input.text(), "second");
        s.on_key(key(KeyCode::Up));
        assert_eq!(s.input.text(), "first");
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.input.text(), "draft");
    }

    #[test]
    fn up_in_multiline_moves_cursor_first() {
        let mut s = st();
        s.history.push("old");
        type_str(&mut s, "a");
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        type_str(&mut s, "b");
        s.on_key(key(KeyCode::Up));
        assert_eq!(s.input.text(), "a\nb");
        s.on_key(key(KeyCode::Up));
        assert_eq!(s.input.text(), "old");
    }

    #[test]
    fn help_command_adds_notice_and_is_not_recorded() {
        let mut s = st();
        type_str(&mut s, "/help");
        assert_eq!(s.on_key(key(KeyCode::Enter)), Action::None);
        assert!(
            matches!(s.blocks.last(), Some(Block::Notice(t)) if t.contains("Ctrl-K") && t.contains("/resume"))
        );
        assert!(s.history.entries().is_empty());
    }

    #[test]
    fn paste_inserts_at_cursor() {
        let mut s = st();
        type_str(&mut s, "ad");
        s.on_key(key(KeyCode::Left));
        s.on_paste("b\r\nc");
        assert_eq!(s.input.text(), "ab\ncd");
    }
    #[test]
    fn retired_model_error_gets_a_hint_notice() {
        let mut s = st();
        s.model = Some("claude-old".into());
        s.apply_event(env(Event::Error {
            error: "model: claude-old was not found. It was retired on 2026-11-30".into(),
            token_usage: None,
        }));
        assert!(
            matches!(s.blocks.last(), Some(Block::Notice(n)) if n.contains("claude-old") && n.contains("config set model"))
        );
        // An unrelated error gets no hint.
        let mut s = st();
        s.apply_event(env(Event::Error {
            error: "network down".into(),
            token_usage: None,
        }));
        assert!(matches!(s.blocks.last(), Some(Block::Error(_))));
    }

    // ---- orchestrator mode

    fn started(id: &str, sid: &str, role: pipishrimp_protocol::AgentRole) -> Event {
        Event::AgentStarted {
            agent_id: id.into(),
            parent_session_id: "s1".into(),
            agent_session_id: sid.into(),
            role,
            model: "claude-haiku-5-5".into(),
            task: format!("task {id}"),
            profile: None,
        }
    }

    fn two_workers() -> ChatState {
        use pipishrimp_protocol::AgentRole::*;
        let mut s = st();
        s.apply_event(env(started("a1", "w1", Explore)));
        s.apply_event(env(started("a2", "w2", Code)));
        s
    }

    #[test]
    fn orchestrator_event_sequence_updates_workers_and_cost() {
        use pipishrimp_protocol::{AgentActivityKind, AgentStatus};
        let mut s = two_workers();
        assert_eq!(s.agents.workers.len(), 2);
        assert!(
            matches!(&s.blocks[0], Block::Agent { status: None, text } if text == "spawned explore agent a1: task a1")
        );
        s.apply_event(env(Event::AgentActivity {
            agent_id: "a2".into(),
            kind: AgentActivityKind::Tool,
            summary: "edit_file x".into(),
        }));
        assert_eq!(
            s.agents
                .find("a2")
                .unwrap()
                .last_activity
                .as_ref()
                .unwrap()
                .1,
            "edit_file x"
        );
        s.apply_event(env(Event::CostUpdate {
            orchestrator_usd: 0.4,
            workers_usd: 0.1,
            saved_estimate_usd: Some(0.2),
        }));
        assert_eq!(s.agents.cost.unwrap().workers_usd, 0.1);
        s.apply_event(env(Event::AgentFinished {
            agent_id: "a1".into(),
            status: AgentStatus::Failed,
            summary: "boom".into(),
            usage: None,
            cost_usd: None,
            elapsed_ms: 1500,
        }));
        assert_eq!(s.agents.running_count(), 1);
        assert!(
            matches!(s.blocks.last(), Some(Block::Agent { status: Some(AgentStatus::Failed), text }) if text == "a1 failed (1.5s): boom")
        );
        // spawn order is kept
        assert_eq!(
            s.agents
                .workers
                .iter()
                .map(|w| w.id.as_str())
                .collect::<Vec<_>>(),
            ["a1", "a2"]
        );
        // a new session clears the workers but keeps the on/off setting
        s.agents.cfg.enabled = true;
        s.reset_session("s2".into());
        assert!(s.agents.workers.is_empty() && s.agents.cost.is_none() && s.agents.enabled());
    }

    #[test]
    fn worker_session_events_go_to_the_worker_only() {
        let mut s = two_workers();
        let before = s.blocks.len();
        let wenv = |sid: &str, e| EventEnvelope {
            session_id: sid.into(),
            turn_id: Some("tw".into()),
            seq: 1,
            event: e,
        };
        s.apply_event(wenv(
            "w1",
            Event::TextDelta {
                content: "hi".into(),
            },
        ));
        s.apply_event(wenv(
            "w2",
            Event::TurnComplete {
                token_usage: Some(TokenUsage {
                    input_tokens: 99,
                    output_tokens: 9,
                    model: None,
                    ..Default::default()
                }),
            },
        ));
        assert_eq!(s.blocks.len(), before);
        assert_eq!(
            s.usage.input_tokens, 0,
            "worker usage must not count as the orchestrator's"
        );
        assert_eq!(s.turn_id, Some("t1".into()));
        assert_eq!(
            s.agents.find("a1").unwrap().transcript.blocks,
            vec![Block::Assistant("hi".into())]
        );
    }

    #[test]
    fn ctrl_g_focus_select_open_close() {
        let mut s = two_workers();
        s.on_key(ctrl('g'));
        assert!(s.agents.focused);
        // typing is swallowed while the panel has focus
        s.on_key(key(KeyCode::Char('z')));
        assert!(s.input.is_empty());
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.agents.cursor(), Some(1));
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.agents.cursor(), Some(1), "clamped");
        s.on_key(key(KeyCode::Up));
        s.on_key(key(KeyCode::Up));
        assert_eq!(s.agents.cursor(), Some(0));
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.on_key(key(KeyCode::Enter)), Action::None);
        assert_eq!(s.agents.view.as_deref(), Some("a2"));
        assert!(!s.agents.focused);
        // read-only overlay: typing goes nowhere, Esc returns
        s.on_key(key(KeyCode::Char('h')));
        assert!(s.input.is_empty());
        s.on_key(key(KeyCode::Esc));
        assert!(s.agents.view.is_none());
        // Esc / Tab leave the focus
        s.on_key(ctrl('g'));
        s.on_key(key(KeyCode::Esc));
        assert!(!s.agents.focused);
        s.on_key(ctrl('g'));
        s.on_key(key(KeyCode::Tab));
        assert!(!s.agents.focused);
        s.on_key(ctrl('g'));
        s.on_key(ctrl('g'));
        assert!(!s.agents.focused);
        // normal typing works again
        s.on_key(key(KeyCode::Char('z')));
        assert_eq!(s.input.text(), "z");
    }

    #[test]
    fn ctrl_g_without_workers_only_explains() {
        let mut s = st();
        assert_eq!(s.on_key(ctrl('g')), Action::None);
        assert!(!s.agents.focused);
        assert!(
            matches!(s.blocks.last(), Some(Block::Notice(n)) if n.contains("no worker agents"))
        );
    }

    #[test]
    fn x_cancels_the_selected_running_worker_once() {
        use pipishrimp_protocol::AgentStatus;
        let mut s = two_workers();
        s.on_key(ctrl('g'));
        s.on_key(key(KeyCode::Down));
        assert_eq!(
            s.on_key(key(KeyCode::Char('x'))),
            Action::CancelAgent("a2".into())
        );
        assert!(s.agents.find("a2").unwrap().cancelling);
        assert_eq!(
            s.on_key(key(KeyCode::Char('x'))),
            Action::None,
            "already cancelling"
        );
        // finished workers cannot be cancelled
        s.apply_event(env(Event::AgentFinished {
            agent_id: "a1".into(),
            status: AgentStatus::Done,
            summary: String::new(),
            usage: None,
            cost_usd: None,
            elapsed_ms: 1,
        }));
        s.on_key(key(KeyCode::Up));
        assert_eq!(s.on_key(key(KeyCode::Char('x'))), Action::None);
        // from inside the transcript view too
        let mut s = two_workers();
        s.agents.view = Some("a1".into());
        assert_eq!(
            s.on_key(key(KeyCode::Char('x'))),
            Action::CancelAgent("a1".into())
        );
    }

    #[test]
    fn transcript_view_scroll_and_switch_keys() {
        let mut s = two_workers();
        s.agents.view = Some("a1".into());
        s.agents.view_total.set(100);
        s.agents.view_h.set(10);
        s.on_key(key(KeyCode::PageUp));
        assert_eq!(s.agents.view_scroll.get(), 9);
        s.on_key(key(KeyCode::Home));
        assert_eq!(s.agents.view_scroll.get(), 90);
        s.on_key(key(KeyCode::End));
        assert_eq!(s.agents.view_scroll.get(), 0);
        s.on_key(key(KeyCode::Right));
        assert_eq!(s.agents.view.as_deref(), Some("a2"));
        s.on_key(key(KeyCode::Right));
        assert_eq!(s.agents.view.as_deref(), Some("a1"));
        // Ctrl-C still works from the overlay (twice to quit)
        assert_eq!(s.on_key(ctrl('c')), Action::None);
        assert_eq!(s.on_key(ctrl('c')), Action::Quit);
    }

    fn mouse_ev(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn click_at(s: &mut ChatState, x: u16, y: u16) {
        s.on_mouse(mouse_ev(MouseEventKind::Down(MouseButton::Left), x, y));
    }

    /// Draw once (so the renderer records the click targets) and return the screen text.
    fn draw_once(s: &ChatState, w: u16, h: u16) -> Vec<String> {
        use ratatui::backend::TestBackend;
        let mut t = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| crate::tui::render::draw(f, s)).unwrap();
        let buf = t.backend().buffer().clone();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect())
            .collect()
    }

    fn rect_of(s: &ChatState, hit: &Hit) -> ratatui::layout::Rect {
        s.agents
            .hits
            .borrow()
            .iter()
            .find(|(_, h)| h == hit)
            .unwrap_or_else(|| panic!("no hit rect for {hit:?}"))
            .0
    }

    fn orch_state() -> (tempfile::TempDir, ChatState) {
        let dir = tempfile::tempdir().unwrap();
        crate::onboarding::config::TEST_CONFIG_DIR
            .with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        let mut s = two_workers();
        s.agents.cfg.enabled = true;
        s.mouse = true;
        // not freshly spawned: no branch-drawing animation in the first frames
        for w in &mut s.agents.workers {
            w.base_ms = 1;
        }
        (dir, s)
    }

    #[test]
    fn click_on_a_live_worker_row_opens_its_transcript_both_views() {
        let (_d, mut s) = orch_state();
        for list in [false, true] {
            s.agents.list_view = list;
            s.agents.view = None;
            let screen = draw_once(&s, 100, 30);
            let r = rect_of(&s, &Hit::Row(Sel::Live("a2".into())));
            assert!(
                screen[r.y as usize].contains("code"),
                "{}",
                screen[r.y as usize]
            );
            click_at(&mut s, r.x + 12, r.y);
            assert_eq!(s.agents.view.as_deref(), Some("a2"), "list={list}");
            assert!(!s.agents.focused);
            assert!(s.input.is_empty());
        }
    }

    #[test]
    fn click_on_standby_or_main_opens_the_model_panel_on_that_tab() {
        let (_d, mut s) = orch_state();
        draw_once(&s, 100, 30);
        let r = rect_of(&s, &Hit::Row(Sel::Ghost("review".into())));
        click_at(&mut s, r.x + 12, r.y);
        let p = s.orch_panel.as_ref().expect("panel opened");
        assert_eq!(p.tab, Slot::tab(2));
        assert!(s.agents.view.is_none());

        // `main` in the graph (only while the mode is on)
        s.orch_panel = None;
        s.agents.sel = Sel::None;
        draw_once(&s, 100, 30);
        let r = rect_of(&s, &Hit::Row(Sel::Main));
        click_at(&mut s, r.x + 2, r.y);
        assert_eq!(s.orch_panel.as_ref().expect("panel").tab, 0);

        // a running turn: the existing notice, no panel
        s.orch_panel = None;
        s.busy = true;
        draw_once(&s, 100, 30);
        let r = rect_of(&s, &Hit::Row(Sel::Ghost("general".into())));
        click_at(&mut s, r.x + 12, r.y);
        assert!(s.orch_panel.is_none());
        assert!(format!("{:?}", s.blocks.last()).contains("a turn is in progress"));
    }

    #[test]
    fn clicks_outside_rows_and_other_mouse_events_do_nothing() {
        let (_d, mut s) = orch_state();
        s.input.insert_char('x');
        s.history.push("old");
        let hist: Vec<String> = s.history.entries().to_vec();
        draw_once(&s, 100, 30);
        let r = rect_of(&s, &Hit::Row(Sel::Live("a1".into())));
        let blocks = s.blocks.len();
        // outside every row: the top-left corner, the input area, past the right edge
        for (x, y) in [(0, 0), (50, 29), (99, 28), (500, 500)] {
            click_at(&mut s, x, y);
        }
        // other buttons, drag, move, release, horizontal scroll over a real row
        use MouseEventKind::*;
        for kind in [
            Down(MouseButton::Right),
            Down(MouseButton::Middle),
            Up(MouseButton::Left),
            Drag(MouseButton::Left),
            Moved,
            ScrollLeft,
            ScrollRight,
        ] {
            s.on_mouse(mouse_ev(kind, r.x + 12, r.y));
        }
        assert!(s.agents.view.is_none() && s.orch_panel.is_none());
        assert_eq!(s.agents.sel, Sel::None);
        assert_eq!(s.input.text(), "x");
        assert_eq!(s.history.entries(), &hist[..]);
        assert!(!s.history.browsing());
        assert_eq!(s.blocks.len(), blocks);
        assert_eq!(s.scroll.get(), 0);
    }

    #[test]
    fn mouse_off_ignores_everything() {
        let (_d, mut s) = orch_state();
        draw_once(&s, 100, 30);
        let r = rect_of(&s, &Hit::Row(Sel::Live("a1".into())));
        s.mouse = false;
        click_at(&mut s, r.x + 12, r.y);
        s.last_total.set(100);
        s.view_h.set(10);
        s.on_mouse(mouse_ev(MouseEventKind::ScrollUp, 5, 5));
        assert!(s.agents.view.is_none() && s.orch_panel.is_none());
        assert_eq!(s.scroll.get(), 0);
    }

    #[test]
    fn wheel_scrolls_the_scrollback_and_the_transcript_view_like_page_keys() {
        let (_d, mut s) = orch_state();
        s.last_total.set(100);
        s.view_h.set(10);
        s.on_mouse(mouse_ev(MouseEventKind::ScrollUp, 3, 3));
        assert_eq!(s.scroll.get(), 3);
        s.on_mouse(mouse_ev(MouseEventKind::ScrollDown, 3, 3));
        s.on_mouse(mouse_ev(MouseEventKind::ScrollDown, 3, 3));
        assert_eq!(s.scroll.get(), 0, "never below the newest output");
        for _ in 0..100 {
            s.on_mouse(mouse_ev(MouseEventKind::ScrollUp, 3, 3));
        }
        assert_eq!(s.scroll.get(), 90, "clamped to the top");

        s.agents.view = Some("a1".into());
        s.agents.view_total.set(50);
        s.agents.view_h.set(10);
        s.on_mouse(mouse_ev(MouseEventKind::ScrollUp, 3, 3));
        assert_eq!(s.agents.view_scroll.get(), 3);
        assert_eq!(s.scroll.get(), 90, "the chat scrollback is untouched");
        for _ in 0..50 {
            s.on_mouse(mouse_ev(MouseEventKind::ScrollUp, 3, 3));
        }
        assert_eq!(s.agents.view_scroll.get(), 40);
        s.on_mouse(mouse_ev(MouseEventKind::ScrollDown, 3, 3));
        assert_eq!(s.agents.view_scroll.get(), 37);
    }

    #[test]
    fn clicking_the_transcript_header_or_footer_goes_back() {
        let (_d, mut s) = orch_state();
        s.agents.view = Some("a1".into());
        let screen = draw_once(&s, 100, 20);
        assert!(screen[0].contains("LIVE"), "{}", screen[0]);
        assert!(
            screen[19].contains("Esc back (or click here)"),
            "{}",
            screen[19]
        );
        click_at(&mut s, 5, 10); // the body: nothing
        assert!(s.agents.view.is_some());
        click_at(&mut s, 5, 19);
        assert!(s.agents.view.is_none());
        s.agents.view = Some("a1".into());
        draw_once(&s, 100, 20);
        click_at(&mut s, 5, 0);
        assert!(s.agents.view.is_none());
    }

    #[test]
    fn model_panel_open_swallows_mouse_events() {
        let (_d, mut s) = orch_state();
        draw_once(&s, 100, 30);
        let r = rect_of(&s, &Hit::Row(Sel::Ghost("review".into())));
        click_at(&mut s, r.x + 12, r.y);
        assert!(s.orch_panel.is_some());
        let tab = s.orch_panel.as_ref().unwrap().tab;
        s.on_mouse(mouse_ev(MouseEventKind::ScrollUp, 3, 3));
        click_at(&mut s, r.x + 12, r.y);
        assert_eq!(s.orch_panel.as_ref().unwrap().tab, tab);
        assert_eq!(s.scroll.get(), 0);
    }

    #[test]
    fn first_worker_start_prints_the_watch_notice_once_per_session() {
        use pipishrimp_protocol::AgentRole::*;
        let mut s = st();
        s.apply_event(env(started("a1", "w1", Explore)));
        s.apply_event(env(started("a2", "w2", Code)));
        let notices: Vec<&Block> = s
            .blocks
            .iter()
            .filter(|b| matches!(b, Block::Notice(t) if t.contains("Ctrl-G then Enter")))
            .collect();
        assert_eq!(
            notices,
            [&Block::Notice(
                "worker explore started: Ctrl-G then Enter watches it live".into()
            )]
        );
        // a new session is a new "first time"
        s.reset_session("s1".into());
        s.apply_event(env(started("a3", "w3", Review)));
        let n = s
            .blocks
            .iter()
            .filter(|b| matches!(b, Block::Notice(t) if t.contains("worker review started")))
            .count();
        assert_eq!(n, 1, "{:?}", s.blocks);
    }

    #[test]
    fn mouse_command_parses_and_reports() {
        assert_eq!(parse_command("/mouse"), Some(Command::Mouse(None)));
        assert_eq!(parse_command("/mouse on"), Some(Command::Mouse(Some(true))));
        assert_eq!(
            parse_command("/mouse off"),
            Some(Command::Mouse(Some(false)))
        );
        assert!(matches!(
            parse_command("/mouse sideways"),
            Some(Command::Mouse(None))
        ));
        let dir = tempfile::tempdir().unwrap();
        crate::onboarding::config::TEST_CONFIG_DIR
            .with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        let mut s = st();
        let off = s.mouse_text();
        assert!(
            off.contains("mouse: off") && off.contains("Shift/Option"),
            "{off}"
        );
        let on = s.set_mouse(true);
        assert!(
            s.mouse && on.contains("mouse: on") && on.contains("Shift"),
            "{on}"
        );
        assert!(crate::onboarding::config::load_mouse());
        let t = s.set_mouse(false);
        assert!(!s.mouse && t.contains("mouse: off"));
        assert!(!crate::onboarding::config::load_mouse());
    }

    #[test]
    fn orchestrate_profile_commands_parse() {
        use crate::orchestrator::ProfileCmd;
        assert_eq!(
            parse_command("/orchestrate profile"),
            Some(Command::OrchestrateProfile(ProfileCmd::List))
        );
        assert_eq!(
            parse_command("/orchestrator profile add tester review m-1"),
            Some(Command::OrchestrateProfile(ProfileCmd::Add {
                name: "tester".into(),
                role: "review".into(),
                model: Some("m-1".into())
            }))
        );
        assert_eq!(
            parse_command("/orchestrate  profile  prompt tester  be   careful"),
            Some(Command::OrchestrateProfile(ProfileCmd::Prompt {
                name: "tester".into(),
                text: Some("be   careful".into())
            }))
        );
        assert!(matches!(
            parse_command("/orchestrate profile nonsense"),
            Some(Command::OrchestrateProfile(ProfileCmd::Bad(_)))
        ));
    }

    #[test]
    fn agent_started_with_a_profile_labels_the_worker() {
        let mut s = st();
        let mut ev = started("a1", "w1", pipishrimp_protocol::AgentRole::Review);
        if let Event::AgentStarted { profile, .. } = &mut ev {
            *profile = Some("tester".into());
        }
        s.apply_event(env(ev));
        assert_eq!(s.agents.workers[0].label(), "tester");
        assert!(
            matches!(&s.blocks[0], Block::Agent { status: None, text } if text == "spawned tester (review) agent a1: task a1")
        );
    }

    #[test]
    fn orchestrator_commands_parse() {
        assert_eq!(
            parse_command("/orchestrate"),
            Some(Command::Orchestrate(None))
        );
        assert_eq!(
            parse_command("/orchestrate on"),
            Some(Command::Orchestrate(Some(true)))
        );
        assert_eq!(
            parse_command("/orchestrate off"),
            Some(Command::Orchestrate(Some(false)))
        );
        assert_eq!(
            parse_command("/orchestrate status"),
            Some(Command::OrchestrateStatus)
        );
        assert_eq!(
            parse_command("/orchestrate worker"),
            Some(Command::OrchestrateModel {
                worker: true,
                model: None
            })
        );
        assert_eq!(
            parse_command("/orchestrator main  claude-x-1 extra"),
            Some(Command::OrchestrateModel {
                worker: false,
                model: Some("claude-x-1".into())
            })
        );
        assert!(matches!(
            parse_command("/orchestrate maybe"),
            Some(Command::Unknown(_))
        ));
        assert_eq!(
            parse_command("/agents"),
            Some(Command::Agents { list: false })
        );
        assert_eq!(
            parse_command("/agents list"),
            Some(Command::Agents { list: true })
        );
        let h = help_text(&CommandCatalog::builtin());
        assert!(h.contains("/orchestrate") && h.contains("/agents") && h.contains("Ctrl-G"));
    }

    #[test]
    fn space_folds_the_panel_and_a_new_spawn_unhides_it() {
        let mut s = two_workers();
        s.on_key(ctrl('g'));
        s.on_key(key(KeyCode::Char(' ')));
        assert!(s.agents.collapsed);
        s.on_key(key(KeyCode::Esc));
        s.agents.hidden = true;
        s.apply_event(env(started(
            "a3",
            "w3",
            pipishrimp_protocol::AgentRole::Review,
        )));
        assert!(!s.agents.hidden);
        // Ctrl-G on a folded panel expands it
        s.on_key(ctrl('g'));
        assert!(!s.agents.collapsed && s.agents.focused);
    }

    #[test]
    fn goal_commands_parse() {
        assert_eq!(parse_command("/goal"), Some(Command::Goal(None)));
        assert_eq!(parse_command("/goal clear"), Some(Command::GoalClear));
        assert_eq!(parse_command("/goal off"), Some(Command::GoalClear));
        assert_eq!(
            parse_command("/goal  all tests pass  and clippy is clean "),
            Some(Command::Goal(Some(
                "all tests pass  and clippy is clean".into()
            )))
        );
        assert_eq!(parse_command("/usage"), Some(Command::Usage));
        let cd = |p: &str, create: bool| {
            Some(Command::Cd(crate::tui::cwd::CdRequest {
                path: p.to_string(),
                create,
            }))
        };
        assert_eq!(parse_command("/cd ~/work"), cd("~/work", false));
        assert_eq!(parse_command("/cd  ../my app "), cd("../my app", false));
        assert_eq!(parse_command("/cd --new demo"), cd("demo", true));
        assert_eq!(parse_command("/cd --new ~/p/x y"), cd("~/p/x y", true));
        // missing argument: usage (via the unknown-command message)
        assert!(matches!(parse_command("/cd"), Some(Command::Unknown(_))));
        assert!(matches!(
            parse_command("/cd --new"),
            Some(Command::Unknown(_))
        ));
        assert_eq!(parse_command("/cost"), Some(Command::Usage));
    }

    fn finish_turn(s: &mut ChatState, reply: &str) {
        s.begin_turn("x");
        s.apply_event(env(Event::TextDelta {
            content: reply.into(),
        }));
        s.apply_event(env(Event::TurnComplete { token_usage: None }));
    }

    #[test]
    fn goal_loop_continues_then_stops_when_met() {
        let mut s = ChatState {
            session_id: Some("s1".into()),
            ..Default::default()
        };
        s.goal = Some(GoalState {
            text: "tests pass".into(),
            turns: 1,
        });
        finish_turn(&mut s, "worked\nGOAL NOT MET: 1 red test");
        let next = s.goal_after_turn().expect("another turn");
        assert!(next.contains("tests pass") && next.contains("1 red test"));
        assert_eq!(s.goal.as_ref().unwrap().turns, 2);
        // the automatic turn stays out of the input history
        let before = s.history.entries().len();
        s.begin_turn("auto");
        assert_eq!(s.history.entries().len(), before);
        s.apply_event(env(Event::TextDelta {
            content: "fixed\nGOAL MET".into(),
        }));
        s.apply_event(env(Event::TurnComplete { token_usage: None }));
        assert!(s.goal_after_turn().is_none());
        assert!(s.goal.is_none());
        assert!(
            matches!(s.blocks.last(), Some(Block::Notice(t)) if t.contains("goal met after 2"))
        );
        // asking again without a new turn does nothing
        assert!(s.goal_after_turn().is_none());
    }

    #[test]
    fn goal_ends_on_block_error_and_when_there_is_none() {
        let mut s = ChatState {
            session_id: Some("s1".into()),
            ..Default::default()
        };
        finish_turn(&mut s, "GOAL NOT MET: x");
        assert!(s.goal_after_turn().is_none(), "no goal, no loop");
        s.goal = Some(GoalState {
            text: "g".into(),
            turns: 1,
        });
        finish_turn(&mut s, "GOAL BLOCKED: need a key");
        assert!(s.goal_after_turn().is_none() && s.goal.is_none());
        s.goal = Some(GoalState {
            text: "g".into(),
            turns: 1,
        });
        s.begin_turn("x");
        s.apply_event(env(Event::Error {
            error: "boom".into(),
            token_usage: None,
        }));
        assert!(s.goal.is_none());
        s.goal = Some(GoalState {
            text: "g".into(),
            turns: crate::goal::MAX_TURNS,
        });
        finish_turn(&mut s, "GOAL NOT MET: still");
        assert!(s.goal_after_turn().is_none() && s.goal.is_none());
    }

    #[test]
    fn usage_report_clamps_the_cache_share_and_prices_it() {
        let mut s = ChatState::default();
        s.usage.input_tokens = 1_000_000;
        s.usage.output_tokens = 100_000;
        assert_eq!(s.usage_report().cost, None);
        s.price = Some((3.0, 15.0));
        let r = s.usage_report();
        assert_eq!((r.input, r.cached, r.output), (1_000_000, 0, 100_000));
        assert!((r.cost.unwrap() - 4.5).abs() < 1e-9);
        s.usage.cache_read_tokens = 5_000_000;
        assert_eq!(s.usage_report().cached, 1_000_000);
        s.model = Some("m".into());
        assert_eq!(s.usage_report().model.as_deref(), Some("m"));
    }

    #[test]
    fn not_connected_says_what_to_do() {
        let mut s = ChatState::default();
        assert!(
            s.not_connected_text().contains("/provider"),
            "no provider yet"
        );
        s.model = Some("m".into());
        assert!(
            s.not_connected_text().contains("/retry"),
            "had a provider: reconnect"
        );
    }

    #[test]
    fn estimated_cost_prices_each_token_class_at_its_own_price() {
        let mut s = ChatState {
            usage: TokenUsage {
                input_tokens: 1_000_000,
                output_tokens: 100_000,
                cache_read_tokens: 500_000,
                cache_write_tokens: 100_000,
                ..Default::default()
            },
            price: Some((2.0, 10.0)),
            cache_price: (Some(0.1), Some(2.5)),
            ..Default::default()
        };
        // 400k plain + 500k read + 100k write + 100k output
        let want = 0.4 * 2.0 + 0.5 * 0.1 + 0.1 * 2.5 + 0.1 * 10.0;
        assert!((s.estimated_cost().unwrap() - want).abs() < 1e-9);
        // a table without cache prices falls back to the usual ratios (a tenth, one and a quarter)
        s.cache_price = (None, None);
        let want = 0.4 * 2.0 + 0.5 * 0.2 + 0.1 * 2.5 + 0.1 * 10.0;
        assert!((s.estimated_cost().unwrap() - want).abs() < 1e-9);
    }

    #[test]
    fn a_model_switch_keeps_the_price_earlier_turns_ran_at() {
        let mut s = ChatState {
            price: Some((15.0, 75.0)),
            ..Default::default()
        };
        s.add_usage(TokenUsage {
            input_tokens: 2_000_000,
            output_tokens: 200_000,
            ..Default::default()
        });
        let before = 2.0 * 15.0 + 0.2 * 75.0; // $45
        assert!((s.estimated_cost().unwrap() - before).abs() < 1e-9);
        // `/model` to a cheap one: the $45 stay, new turns cost the new price
        s.set_price(Some((0.8, 4.0)), (None, None));
        assert!((s.estimated_cost().unwrap() - before).abs() < 1e-9);
        s.add_usage(TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            ..Default::default()
        });
        let after = before + 1.0 * 0.8 + 0.1 * 4.0;
        assert!((s.estimated_cost().unwrap() - after).abs() < 1e-9);
        // a model without a known price makes the total unknown from then on
        s.set_price(None, (None, None));
        s.add_usage(TokenUsage {
            input_tokens: 10,
            ..Default::default()
        });
        s.set_price(Some((1.0, 1.0)), (None, None));
        assert_eq!(s.estimated_cost(), None);
    }

    #[test]
    fn permission_request_closes_the_orchestrator_panel() {
        let mut s = ChatState {
            session_id: Some("main".into()),
            ..Default::default()
        };
        s.agents.started_as(
            "a1",
            "ws1",
            pipishrimp_protocol::AgentRole::Code,
            None,
            "m",
            "work",
        );
        s.orch_open();
        assert!(s.orch_panel.is_some());
        s.apply_event(EventEnvelope {
            session_id: "ws1".into(),
            turn_id: None,
            seq: 1,
            event: Event::PermissionRequest {
                request_id: "r1".into(),
                tool: ToolCall {
                    id: "t1".into(),
                    name: "execute_command".into(),
                    arguments: r#"{"command":"rm -rf tmp"}"#.into(),
                    extra_content: None,
                },
                risk: RiskLevel::High,
                suggested_scope: None,
            },
        });
        assert!(s.orch_panel.is_none());
        assert!(s.pending.is_some());
        assert_eq!(
            s.on_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)),
            Action::Permission("r1".into(), PermissionDecision::Deny)
        );
    }

    #[test]
    fn paste_is_dropped_behind_overlays_and_normalizes_tabs_and_controls() {
        let mut s = ChatState::default();
        s.agents.focused = true;
        s.on_paste("behind focus");
        assert!(s.input.is_empty());
        s.agents.focused = false;

        s.agents.view = Some("a1".into());
        s.on_paste("behind worker");
        assert!(s.input.is_empty());
        s.agents.view = None;

        s.offer = Some(crate::tui::offer::Offer {
            plugin: "p".into(),
            command: "c".into(),
            input: "/c".into(),
            phase: crate::tui::offer::OfferPhase::Ask,
            since: Instant::now(),
        });
        s.on_paste("behind offer");
        assert!(s.input.is_empty());
        s.offer = None;

        s.on_paste("a\tb\r\nc\x07\x1b[31md\re");
        assert_eq!(s.input.text(), "a    b\nc[31md\ne");
        assert_eq!(s.input.cursor(), s.input.text().len());
    }

    #[test]
    fn reset_session_clears_status_turn_id_and_turn_flags() {
        let mut s = ChatState {
            session_id: Some("s1".into()),
            status: Some("turn cancelled".into()),
            turn_id: Some("t9".into()),
            cancel_requested: true,
            finished_turn: true,
            auto_turn: true,
            steered_shown: vec!["hi".into()],
            pending_since: Some(Instant::now()),
            held: Some(HeldKey {
                c: 'y',
                at: Instant::now(),
                request_id: "r1".into(),
                answerable: true,
            }),
            ..Default::default()
        };
        s.hidden_tool_ids.insert("t1".into(), "spawn_agent".into());
        s.reset_session("s2".into());
        assert_eq!(s.session_id.as_deref(), Some("s2"));
        assert!(s.status.is_none());
        assert!(s.turn_id.is_none());
        assert!(!s.cancel_requested);
        assert!(!s.finished_turn);
        assert!(!s.auto_turn);
        assert!(s.steered_shown.is_empty());
        assert!(s.hidden_tool_ids.is_empty());
        assert!(s.held.is_none());
        assert!(s.pending_since.is_none());
    }

    #[test]
    fn needs_tick_redraw_tracks_animations_and_quit_window_expiry() {
        let mut s = ChatState::default();
        assert!(!s.needs_tick_redraw());
        s.orch_panel = Some(super::super::orch_panel::OrchPanel::new(Default::default()));
        assert!(!s.needs_tick_redraw());
        s.orch_panel.as_mut().unwrap().agent_menu = Some("agy");
        assert!(s.needs_tick_redraw(), "its models may arrive at any time");
        s.orch_panel = None;
        assert!(!s.needs_tick_redraw());
        s.busy = true;
        assert!(s.needs_tick_redraw());
        s.busy = false;
        s.agents.started_as(
            "a1",
            "ws1",
            pipishrimp_protocol::AgentRole::Code,
            None,
            "m",
            "work",
        );
        assert!(s.needs_tick_redraw());
        s.agents.reset();
        s.quit_armed = Some(Instant::now());
        assert!(!s.needs_tick_redraw());
        assert!(s.quit_armed.is_some());
        s.quit_armed = Some(Instant::now() - QUIT_WINDOW);
        assert!(s.needs_tick_redraw());
        assert!(s.quit_armed.is_none());
        assert!(!s.needs_tick_redraw());
    }

    #[test]
    fn requeue_after_failed_send_shown_clears_auto_turn_and_matches_banner() {
        let mut s = ChatState {
            session_id: Some("s1".into()),
            auto_turn: true,
            ..Default::default()
        };
        let shown = "next\n\n\u{21bb} goal not met yet; continuing (turn 2/20)";
        s.begin_turn(shown);
        s.auto_turn = true;
        s.busy = false;
        s.blocks.push(Block::Notice("attached: a.rs".into()));
        s.blocks
            .push(Block::Error("session s1 already has a running turn".into()));
        s.requeue_after_failed_send_shown("next".into(), shown);
        assert!(!s.auto_turn);
        assert!(s.busy);
        assert_eq!(s.queued, vec!["next".to_string()]);
        assert!(!s
            .blocks
            .iter()
            .any(|b| matches!(b, Block::Error(_) | Block::User(_))));
    }

    #[test]
    fn a_command_typed_while_scrolled_up_shows_its_answer() {
        let mut s = st();
        s.scroll.set(7);
        s.on_key(key(KeyCode::Enter));
        assert_eq!(s.scroll.get(), 7, "nothing was sent");
        type_str(&mut s, "/usage");
        s.on_key(key(KeyCode::Enter));
        assert_eq!(s.scroll.get(), 0);
    }

    #[test]
    fn a_new_turn_forgets_the_last_turns_id() {
        let mut s = st();
        s.turn_id = Some("t1".into());
        s.begin_turn("again");
        assert_eq!(s.turn_id, None);
    }

    fn ask_from(s: &mut ChatState, session: &str, id: &str) {
        s.apply_event(EventEnvelope {
            session_id: session.into(),
            ..env(Event::PermissionRequest {
                request_id: id.into(),
                tool: ToolCall {
                    id: id.into(),
                    name: "write_file".into(),
                    arguments: "{}".into(),
                    extra_content: None,
                },
                risk: RiskLevel::Medium,
                suggested_scope: None,
            })
        });
    }

    fn end_of(agent: &str) -> EventEnvelope {
        env(Event::AgentFinished {
            agent_id: agent.into(),
            status: AgentStatus::Cancelled,
            summary: String::new(),
            usage: None,
            cost_usd: None,
            elapsed_ms: 1,
        })
    }

    #[test]
    fn a_finished_workers_prompts_go_away() {
        let mut s = two_workers();
        ask_from(&mut s, "w1", "p1");
        ask_from(&mut s, "w2", "p2");
        ask_from(&mut s, "w1", "p3");
        s.apply_event(end_of("a1"));
        assert_eq!(s.pending.as_ref().unwrap().request_id, "p2");
        assert!(s.pending_more.is_empty());
        s.apply_event(end_of("a2"));
        assert!(s.pending.is_none());
    }

    #[test]
    fn a_turn_end_drops_queued_main_prompts_and_keeps_the_workers() {
        for end in [
            Event::TurnComplete { token_usage: None },
            Event::Error {
                error: "boom".into(),
                token_usage: None,
            },
        ] {
            let mut s = two_workers();
            ask_from(&mut s, "w1", "p1");
            ask_from(&mut s, "s1", "main");
            ask_from(&mut s, "w2", "p2");
            s.apply_event(env(end));
            assert_eq!(s.pending.as_ref().unwrap().request_id, "p1");
            let queued: Vec<_> = s.pending_more.iter().map(|p| &p.request_id).collect();
            assert_eq!(queued, ["p2"]);
        }
    }

    #[test]
    fn moving_around_a_recalled_entry_keeps_the_draft() {
        for k in [
            key(KeyCode::Left),
            key(KeyCode::End),
            key(KeyCode::PageUp),
            ctrl('t'),
        ] {
            let mut s = st();
            s.history.push("old");
            type_str(&mut s, "long draft");
            s.on_key(key(KeyCode::Up));
            s.on_key(k);
            s.on_key(key(KeyCode::Down));
            assert_eq!(s.input.text(), "long draft", "{k:?}");
        }
    }

    #[test]
    fn editing_a_recalled_entry_keeps_the_draft_in_history() {
        for k in [
            key(KeyCode::Char('!')),
            key(KeyCode::Backspace),
            key(KeyCode::Esc),
            ctrl('c'),
            key(KeyCode::Enter),
        ] {
            let mut s = st();
            s.history.push("old");
            type_str(&mut s, "long draft");
            s.on_key(key(KeyCode::Up));
            s.on_key(k);
            assert!(!s.history.browsing(), "{k:?}");
            assert_eq!(s.history.entries().last().unwrap(), "long draft", "{k:?}");
        }
    }

    #[test]
    fn goal_export_and_diff_take_the_whole_argument() {
        assert_eq!(
            parse_command("/goal stop the flaky test"),
            Some(Command::Goal(Some("stop the flaky test".into())))
        );
        assert_eq!(parse_command("/goal stop"), Some(Command::GoalClear));
        assert_eq!(
            parse_command("/export My notes.md"),
            Some(Command::Export(Some("My notes.md".into())))
        );
        assert_eq!(
            parse_command("/export \"a b.md\""),
            Some(Command::Export(Some("a b.md".into())))
        );
        assert_eq!(
            parse_command("/diff src/my file.rs"),
            Some(Command::Diff(Some("src/my file.rs".into())))
        );
        assert_eq!(parse_command("/diff"), Some(Command::Diff(None)));
    }
}
