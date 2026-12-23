//! Wire protocol between the pipishrimp core and its clients.
//!
//! Transport: JSON-RPC 2.0, one JSON object per line (NDJSON), over stdio or a
//! local socket. Client -> core messages are requests; core -> client streaming
//! output is delivered as `event` notifications carrying [`Event`].
//!
//! Every payload must stay JSON-serialisable. This mirrors the `EngineEvent`
//! transport type in `src/core/types.ts`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Highest protocol version this build speaks.
pub const PROTOCOL_VERSION: u32 = 1;
/// Lowest protocol version this build still speaks.
pub const MIN_PROTOCOL_VERSION: u32 = 1;

/// Pick the version for a client that speaks `client_min..=client_max`:
/// the highest both sides speak, or an error naming both ranges.
pub fn negotiate_protocol(client_min: u32, client_max: u32) -> Result<u32, String> {
    let chosen = PROTOCOL_VERSION.min(client_max);
    if chosen >= MIN_PROTOCOL_VERSION.max(client_min) {
        return Ok(chosen);
    }
    Err(format!(
        "this core speaks protocol {MIN_PROTOCOL_VERSION}..{PROTOCOL_VERSION}, the client needs \
         {client_min}..{client_max}: update the pipishrimp CLI / unset PIPISHRIMP_BIN"
    ))
}

// ---------------------------------------------------------------- JSON-RPC

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum RequestId {
    Num(i64),
    Str(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    pub id: RequestId,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    pub id: RequestId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Notification (no id). Core -> client uses method `event`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Notification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

pub mod error_code {
    pub const PARSE_ERROR: i32 = -32700;
    pub const INVALID_REQUEST: i32 = -32600;
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL_ERROR: i32 = -32603;
    pub const SESSION_BUSY: i32 = -32001;
    pub const PERMISSION_DENIED: i32 = -32002;
    /// Client -> core error response to `capability.invoke`: the client does
    /// not provide the capability / tool, or it is not usable right now.
    pub const CAPABILITY_UNAVAILABLE: i32 = -32003;
    /// A plugin connection (restricted role) called a method it may not use, or
    /// named a session it does not own. Deliberately identical for "not yours" and
    /// "does not exist" so session ids cannot be probed.
    pub const SCOPE_DENIED: i32 = -32004;
    /// A per-connection limit was hit (sessions, concurrent turns, request size).
    pub const LIMIT_EXCEEDED: i32 = -32005;
    /// The connection's request rate limit (token bucket) is exhausted; retry later.
    pub const RATE_LIMITED: i32 = -32006;
    /// `models.list`: no provider (or no key) is configured for the request.
    pub const PROVIDER_NOT_CONFIGURED: i32 = -32007;
}

/// Method names. Each constant documents `params -> result` in a JSON-Schema-ish
/// shorthand (`?` = optional). Full reference with examples:
/// docs/design/core-protocol.md.
pub mod method {
    /// `{protocolVersion: u32, minProtocolVersion?: u32, client: "tui"|"headless"|"desktop",
    /// capabilities?: string[]}` -> `{protocolVersion: u32, minProtocolVersion?, maxProtocolVersion?,
    /// schemaVersion?, coreVersion: string, tools: string[]}`. The client sends the highest
    /// version it speaks (and the lowest, default = the highest); the result is the chosen one.
    /// Must be the first request; no common version is `INVALID_PARAMS`.
    pub const INITIALIZE: &str = "initialize";
    /// `{title?, projectFolder?, model?}` -> `{sessionId, session: SessionSummary}`.
    pub const SESSION_CREATE: &str = "session.create";
    /// `{sessionId}` -> `{sessionId, session, messageCount: u64, lastSeq: u64}`.
    pub const SESSION_RESUME: &str = "session.resume";
    /// `{}` -> `{sessions: SessionSummary[]}`.
    pub const SESSION_LIST: &str = "session.list";
    /// `{sessionId}` -> `{messages: HistoryMessage[]}`: the session's stored conversation, oldest
    /// first (compaction markers left out), so a GUI client can show the whole transcript.
    pub const SESSION_MESSAGES: &str = "session.messages";
    /// `{sessionId, text, model?, executionMode?, permissionMode?, acceptCommands?: string[],
    /// maxRepairTurns?, systemPrompt?, allowedTools?, maxToolRounds?, requireDeliveryReport?,
    /// acceptanceCommands?: {command, timeoutMs?}[], provider?: ProviderConfig}`
    /// -> `{turnId}` immediately; progress arrives as `event` notifications.
    /// `SESSION_BUSY` if the session already has a running turn.
    pub const TURN_SEND: &str = "turn.send";
    /// `{sessionId, instructions?}` -> `{compacted, beforeTokens, afterTokens, summarizedMessages,
    /// reason?}`. Manual context compaction: summarises the older part of the session's model
    /// context (the stored history is untouched). `SESSION_BUSY` while a turn runs. Emits a
    /// `compaction` event when something was compacted; `compacted: false` + `reason` otherwise.
    pub const SESSION_COMPACT: &str = "session.compact";
    /// `{sessionId}` -> `{undone, turnId?, restored, removed, failed, changed, saved}`. Puts back the files the
    /// session's latest file-changing turn wrote with write_file / edit_file (shell commands are
    /// not tracked). Refused while a turn runs.
    pub const SESSION_UNDO: &str = "session.undo";
    /// `{sessionId, title}` -> `{}`. Renames the session (empty titles are `INVALID_PARAMS`).
    pub const SESSION_RENAME: &str = "session.rename";
    /// `{sessionId}` -> `{deleted: true}`. Removes the session and its stored messages for good.
    /// `SESSION_BUSY` while a turn runs; `INVALID_PARAMS` for an unknown session.
    pub const SESSION_DELETE: &str = "session.delete";
    /// `{sessionId, turnId?}` -> `{cancelled: bool}`.
    pub const TURN_CANCEL: &str = "turn.cancel";
    /// `{sessionId, text}` -> `{accepted}`. A message for the running turn: the agent gets it at
    /// the next step (after the current tool round, or right after its answer, as a new user
    /// message in the same turn). `accepted: false` when no turn is running.
    pub const TURN_INJECT: &str = "turn.inject";
    /// `{requestId, decision: "allow_once"|"allow_session"|"deny"}` -> `{}`.
    pub const PERMISSION_RESPOND: &str = "permission.respond";
    /// `{key}` -> `{key, value}`; secrets (provider `apiKey`) come back as `"<redacted>"`.
    pub const CONFIG_GET: &str = "config.get";
    /// `{key, value}` -> `{key}`. Key `"provider"` takes a `ProviderConfig`.
    pub const CONFIG_SET: &str = "config.set";
    /// `{providerId?: string}` -> `{models: string[], provider: string}`. The models the current
    /// provider's key can use, fetched by the core (the key never leaves it), newest first.
    /// `PROVIDER_NOT_CONFIGURED` without a provider/key; `INTERNAL_ERROR` when the endpoint fails.
    pub const MODELS_LIST: &str = "models.list";
    /// `{text, title?, projectFolder?, model?, executionMode?, permissionMode?,
    /// acceptCommands?: string[], maxRepairTurns?: u32}`
    /// -> `{sessionId, turnId, state: "accepted"|"rejected"|"complete"|"error", detail}`.
    /// Creates a session, sends one turn and replies only after the terminal
    /// event; other requests (e.g. `permission.respond`) stay serviceable meanwhile.
    pub const RUN_START: &str = "run.start";
    /// `{sessionId}` -> `{agents: AgentSummary[]}`: workers spawned by that (orchestrator) session.
    pub const AGENT_LIST: &str = "agent.list";
    /// `{agentId}` -> `{cancelled: bool}`.
    pub const AGENT_CANCEL: &str = "agent.cancel";
    /// `{sessionId, afterSeq?: u64}` -> `{events: EventEnvelope[], truncated: bool}`.
    pub const EVENTS_REPLAY: &str = "events.replay";
    /// Notification `{skipped: u64}` (core -> client). Follow up with `events.replay`.
    pub const EVENTS_LAGGED: &str = "events.lagged";
    /// Notification method used for all core -> client events.
    pub const EVENT: &str = "event";
    /// **Core -> client request.** `{capability, tool, arguments, sessionId, turnId, requestId}`
    /// -> `{content: string, isError: bool}` (or a JSON-RPC error). Only sent for a
    /// capability the client advertised in `initialize`.
    pub const CAPABILITY_INVOKE: &str = "capability.invoke";
    /// **Core -> client notification.** `{requestId, sessionId, turnId}`: abandon the
    /// in-flight `capability.invoke` with that `requestId` (turn cancelled or timed out).
    /// The client should stop work; any late response is ignored by the core.
    pub const CAPABILITY_CANCEL: &str = "capability.cancel";
    /// **Core -> client request.** `{sessionId, turnId, toolCallId, tool, arguments, requestId}`
    /// -> `{allow: bool, reason?: string, cause?: string, arguments?: object}` (or a JSON-RPC
    /// error, which counts as a denial). Only sent when the client advertised `tool_gate`
    /// AND the turn set `toolGate: true`. `arguments` is the call's JSON arguments after
    /// the turn's `pathRewrites`. Abandoned calls are announced with `capability.cancel`.
    pub const TOOL_GATE: &str = "tool.gate";
}

/// Every method name in [`method`], for completeness checks (tests, docs).
pub mod method_all {
    use super::method::*;
    pub const ALL: &[&str] = &[
        INITIALIZE,
        SESSION_CREATE,
        SESSION_RESUME,
        SESSION_LIST,
        SESSION_MESSAGES,
        TURN_SEND,
        SESSION_COMPACT,
        SESSION_UNDO,
        SESSION_RENAME,
        SESSION_DELETE,
        TURN_CANCEL,
        TURN_INJECT,
        PERMISSION_RESPOND,
        CONFIG_GET,
        CONFIG_SET,
        MODELS_LIST,
        RUN_START,
        AGENT_LIST,
        AGENT_CANCEL,
        EVENTS_REPLAY,
        EVENTS_LAGGED,
        EVENT,
        CAPABILITY_INVOKE,
        CAPABILITY_CANCEL,
        TOOL_GATE,
    ];
}

/// Capability names a client may advertise in `initialize.capabilities`.
pub mod capability {
    /// The client can drive a browser (`browser_*` tools).
    pub const BROWSER: &str = "browser";
    /// The client can answer `tool.gate` requests (per-call allow/deny).
    pub const TOOL_GATE: &str = "tool_gate";
}

// ------------------------------------------------------------ request params

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    /// The highest protocol version the client speaks.
    pub protocol_version: u32,
    /// The lowest it speaks; absent = `protocol_version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_protocol_version: Option<u32>,
    pub client: ClientKind,
    /// Capabilities the client itself provides (e.g. `permission.prompt`, `browser`).
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// `initialize` params of a plugin connection (restricted role, see
/// docs/design/core-protocol.md "Plugin connections"). A superset of
/// [`InitializeParams`]: `client` is ignored (a plugin is not a `ClientKind`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginInitializeParams {
    pub protocol_version: u32,
    #[serde(default)]
    pub client: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub plugin: Option<PluginDeclaration>,
}

/// What a plugin declares in `initialize`: who it is and the tools it provides.
///
/// ```json
/// {"name":"notes","version":"1.0.0","tools":[{"name":"add","description":"Add a note"}],"sessionScopedTools":true}
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct PluginDeclaration {
    /// Must equal the name the host started the connection with.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Tools the plugin answers `capability.invoke` for. The model sees them as
    /// `<plugin>__<tool>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ProviderToolSpec>,
    /// Tools are visible only in sessions this plugin created (default: global).
    #[serde(default, skip_serializing_if = "is_false")]
    pub session_scoped_tools: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// One provider tool as declared by the provider. Everything is validated and
/// clamped by the core: `readOnly` unspecified = false; `risk` unspecified =
/// `high`; a tool that is not `readOnly` is never below `medium`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderToolSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// JSON schema (an object) of the arguments.
    #[serde(default = "default_schema")]
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<RiskLevel>,
}

fn default_schema() -> Value {
    serde_json::json!({"type": "object"})
}

/// Params of `session.list`: `{includePluginSessions?: bool}` (default false).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct SessionListParams {
    #[serde(default)]
    pub include_plugin_sessions: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Tui,
    Headless,
    Desktop,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    /// The chosen protocol version.
    pub protocol_version: u32,
    /// The range this core speaks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_protocol_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_protocol_version: Option<u32>,
    /// Database schema version this core supports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u32>,
    pub core_version: String,
    /// Tool names usable given the capabilities negotiated.
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SessionCreateParams {
    pub title: Option<String>,
    pub project_folder: Option<String>,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionRef {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TurnSendParams {
    pub session_id: String,
    pub text: String,
    pub model: Option<String>,
    pub execution_mode: Option<String>,
    pub permission_mode: Option<PermissionMode>,
    /// Commands the run is expected to pass (completion acceptance gate).
    #[serde(default)]
    pub accept_commands: Vec<String>,
    /// Repair-turn budget of the completion contract (default 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_repair_turns: Option<u32>,
    /// Per-turn agent overrides (system prompt, tool allowlist, ...).
    #[serde(flatten)]
    pub overrides: TurnOverrides,
    /// Images sent with the message (a screenshot, a diagram): shown to models that read images.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ToolImage>,
}

/// Acceptance command with an optional per-command timeout.
///
/// ```json
/// {"command":"cargo test","timeoutMs":60000}
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AcceptanceCommandSpec {
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Optional per-turn overrides shared by `turn.send` and `run.start`
/// (flattened into their params). Every field is optional and omitted from the
/// wire when unset, so older clients/cores keep working.
///
/// ```json
/// {"systemPrompt":"You are a reviewer","allowedTools":["read_file"],"maxToolRounds":3,
///  "requireDeliveryReport":true,"acceptanceCommands":[{"command":"cargo test","timeoutMs":60000}]}
/// ```
///
/// * `systemPrompt`: replaces the core's default system prompt for this turn.
/// * `systemPromptSuffix`: text appended (after a blank line) to whatever
///   system prompt the turn uses (the default or `systemPrompt`), after any
///   orchestrator guide. Blank is ignored; at most
///   [`TurnOverrides::MAX_SYSTEM_PROMPT_SUFFIX_CHARS`] chars, no NUL (see
///   [`TurnOverrides::validate`]). The main agent only: orchestrator workers
///   do not get it. Never logged.
/// * `allowedTools`: tool allowlist. Absent = every tool; `[]` = no tools (the
///   model can only answer in text). Calls to tools outside the list are
///   refused with an error tool result.
/// * `maxToolRounds`: model->tools round budget for this turn.
/// * `requireDeliveryReport`: attach a completion contract that demands a
///   valid `[[DELIVERY]]` block (and non-empty output), even without
///   acceptance commands.
/// * `acceptanceCommands`: like `acceptCommands` but with per-command timeouts;
///   merged after `acceptCommands`.
/// * `provider`: LLM provider for this turn only, overriding the global
///   `config.set "provider"` (agents with their own key/base URL). Its
///   `apiKey` is never printed by `Debug`.
/// * `pathRewrites`: [`PathRewrite`] rules applied to tool arguments before the
///   gate, permission check and execution.
/// * `contextWindow`: context window in tokens for automatic compaction.
/// * `toolGate`: ask the client (`tool.gate`) before every tool call; needs the
///   `tool_gate` capability and fails closed.
/// * `unattended`: nobody can answer questions during this turn (`pipishrimp
///   run` sets it); the core nudges a final answer that asks for input and
///   changed no file. Interactive clients leave it unset.
/// * `effort`: thinking effort for adaptive-thinking Anthropic models; unset =
///   env `PIPISHRIMP_EFFORT`, then the model default (Sonnet 5.5: `medium`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TurnOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_rounds: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_delivery_report: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acceptance_commands: Vec<AcceptanceCommandSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_rewrites: Vec<PathRewrite>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_gate: Option<bool>,
    /// Orchestrator mode for this turn (spawn_agent & friends become available to the model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator: Option<OrchestratorConfig>,
    /// Model context window (tokens) used for this turn's compaction
    /// threshold, overriding the core's per-model table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_suffix: Option<String>,
    /// Thinking effort `low|medium|high|xhigh|max` for adaptive-thinking Anthropic models.
    /// Unset = env `PIPISHRIMP_EFFORT`, then the model default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Nobody can answer questions during this turn (`pipishrimp run`): the core
    /// adds a line to the system prompt and nudges a final answer that asks for input.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unattended: bool,
}

impl TurnOverrides {
    pub const MAX_SYSTEM_PROMPT_SUFFIX_CHARS: usize = 16_000;

    /// Reject an oversized or NUL-carrying `systemPromptSuffix` (INVALID_PARAMS).
    pub fn validate(&self) -> Result<(), String> {
        if let Some(s) = &self.system_prompt_suffix {
            if s.chars().count() > Self::MAX_SYSTEM_PROMPT_SUFFIX_CHARS {
                return Err(format!(
                    "systemPromptSuffix must be at most {} characters",
                    Self::MAX_SYSTEM_PROMPT_SUFFIX_CHARS
                ));
            }
            if s.contains('\0') {
                return Err("systemPromptSuffix must not contain NUL".into());
            }
        }
        Ok(())
    }
}

/// Per-turn path prefix rewrite applied by the core to tool arguments
/// (path-like keys of file tools / `cwd`, and absolute occurrences inside an
/// `execute_command` `command`) BEFORE the call is gated, permission-checked
/// and executed. It is lexical only: the rewritten path still goes through the
/// engine's `path_security` checks, so `..` and symlinks cannot be used to
/// escape. Paths are matched on whole components (`/exp` does not match
/// `/exp2`); `.`/`..` segments are resolved lexically before matching, so a
/// path that only reaches `from` through `..` is rewritten and one that leaves
/// it is not. A path already under `to`, or under any `except` prefix, is left
/// as is.
///
/// ```json
/// {"from":"/exp","to":"/iter/code","except":["/iter","/exp/runs"]}
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct PathRewrite {
    pub from: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub except: Vec<String>,
}

/// Params of the core -> client request `tool.gate`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolGateParams {
    pub session_id: String,
    pub turn_id: String,
    pub tool_call_id: String,
    pub tool: String,
    /// The call's arguments (JSON), after `pathRewrites`; the raw string when not valid JSON.
    pub arguments: Value,
    pub request_id: String,
}

/// Result of `tool.gate`. A denial reaches the model as a `tool_disabled`
/// JSON tool result carrying `reason` (and `cause`, default `reason`).
/// `arguments`, when an object on an allow, replaces the call's arguments.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ToolGateResult {
    pub allow: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TurnSendResult {
    pub turn_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TurnCancelParams {
    pub session_id: String,
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    /// Ask the client (`permission_request` event) for every tool call that is
    /// not read-only with low risk. Headless cores with nobody to ask deny.
    Ask,
    /// Deny EVERY tool call, including read-only ones (even low-risk). The
    /// model can only answer in text.
    Deny,
    /// Allow tools whose spec is `read_only`, regardless of risk; deny the rest.
    AllowReadOnly,
    /// Allow every tool call without asking.
    AllowAll,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRespondParams {
    pub request_id: String,
    pub decision: PermissionDecision,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    AllowOnce,
    AllowSession,
    Deny,
}

// -------------------------------------------------------------------- events

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// JSON string, as produced by the model.
    pub arguments: String,
    /// Provider data that has to come back with the call (Gemini's thought signature).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_content: Option<serde_json::Value>,
}

/// An image a tool returned (a browser screenshot, ...): base64 `data` of `mimeType`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolImage {
    pub mime_type: String,
    pub data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub model: Option<String>,
    /// Part of `input_tokens` read from the provider's prompt cache (omitted when 0).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_read_tokens: u64,
    /// Part of `input_tokens` written to the provider's prompt cache (billed above the input price;
    /// omitted when 0). `input_tokens - cache_read_tokens - cache_write_tokens` is the plain input.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_tokens: u64,
    /// Part of `cache_write_tokens` written with the one-hour lifetime (billed at twice the input
    /// price instead of 1.25 times; omitted when 0).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_1h_tokens: u64,
    /// How full the context is: the size of the turn's last request (all input, cached or not),
    /// and the model's context window (both omitted when unknown).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub context_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub context_window: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CancelReason {
    UserCancel,
    OwnershipLost,
    Aborted,
}

/// Event envelope: every event carries routing + ordering info.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EventEnvelope {
    pub session_id: String,
    pub turn_id: Option<String>,
    /// Monotonic per session; lets reconnecting clients resume.
    pub seq: u64,
    #[serde(flatten)]
    pub event: Event,
}

/// Core -> client event. The `type` tag is snake_case; every field is camelCase.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Event {
    TextDelta {
        content: String,
    },
    ReasoningDelta {
        content: String,
    },
    ToolCall {
        tool: ToolCall,
    },
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
        /// Images the tool returned (screenshots); omitted when empty.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ToolImage>,
    },
    ToolsCancelled {
        tools: Vec<ToolRef>,
        reason: CancelReason,
    },
    StatusUpdate {
        message: String,
    },
    PermissionRequest {
        request_id: String,
        tool: ToolCall,
        risk: RiskLevel,
        #[serde(default)]
        suggested_scope: Option<String>,
    },
    CompletionUpdate {
        state: CompletionState,
        #[serde(default)]
        detail: Option<String>,
    },
    /// The session's model context was compacted (older messages replaced by a
    /// summary in model requests; stored history is unchanged). Token counts
    /// are estimates.
    Compaction {
        before_tokens: u64,
        after_tokens: u64,
        summarized_messages: u64,
    },
    TurnComplete {
        token_usage: Option<TokenUsage>,
    },
    Error {
        error: String,
        /// What the failed turn spent (it was paid for even though it failed). Absent from
        /// older cores and from errors outside a turn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token_usage: Option<TokenUsage>,
    },
    /// Orchestrator mode: a worker agent was spawned. Its own events (text, tool calls...) flow
    /// under its own session id, given here as `agentSessionId` (NOT `sessionId`, which the event
    /// envelope already uses for the session the event is delivered under).
    AgentStarted {
        agent_id: String,
        parent_session_id: String,
        agent_session_id: String,
        role: AgentRole,
        model: String,
        task: String,
        /// Name of the worker profile it was spawned with, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
    },
    /// Throttled one-line progress of a running worker (for the agents panel).
    AgentActivity {
        agent_id: String,
        kind: AgentActivityKind,
        summary: String,
    },
    /// A worker ended. `summary` is what the orchestrator receives, never the raw transcript.
    AgentFinished {
        agent_id: String,
        status: AgentStatus,
        summary: String,
        usage: Option<TokenUsage>,
        cost_usd: Option<f64>,
        elapsed_ms: u64,
    },
    /// Running cost split after every worker finish and orchestrator turn.
    /// `saved_estimate_usd` = what the workers' tokens would have cost on the orchestrator model
    /// minus what they actually cost (an estimate from the pricing table; `None` if unknown).
    CostUpdate {
        orchestrator_usd: f64,
        workers_usd: f64,
        saved_estimate_usd: Option<f64>,
    },
}

// ------------------------------------------------------- orchestrator mode

/// What a worker is for. The role picks the tool allowlist and the default worker model.
/// `explore` is read-only (read/list/search/grep), `code` can also write/edit/execute,
/// `review` is read-only plus command execution for running tests, `general` = `code` tools.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    Explore,
    Code,
    Review,
    General,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Running,
    Done,
    Failed,
    Cancelled,
    TimedOut,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentActivityKind {
    Text,
    Tool,
    Status,
}

/// Orchestrator settings: persisted with `config.set` key `"orchestrator"` or sent per turn in
/// `TurnOverrides.orchestrator`. Disabled by default.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OrchestratorConfig {
    pub enabled: bool,
    /// Model for the main (orchestrating) thread; `None` = the session/default model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator_model: Option<String>,
    /// Worker model per role; a missing role falls back to `default_worker_model`, then to the
    /// orchestrator model.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub worker_models: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_worker_model: Option<String>,
    /// Workers running at the same time (default 4).
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: u32,
    /// Tool-round cap per worker (default 25).
    #[serde(default = "default_worker_rounds")]
    pub worker_max_tool_rounds: u32,
    /// Wall-clock cap per worker in seconds (default 600).
    #[serde(default = "default_worker_timeout")]
    pub worker_timeout_secs: u64,
    /// When workers finish while the orchestrator is idle, start a continuation turn so it can
    /// react without the user typing (default true).
    #[serde(default = "default_true")]
    pub auto_continue: bool,
    /// User-defined named workers (`spawn_agent profile=<name>`), e.g. "tester".
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub worker_profiles: std::collections::BTreeMap<String, WorkerProfile>,
}

/// A named worker: a fixed role plus an optional model and extra instructions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkerProfile {
    pub role: AgentRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Run this worker as another coding agent installed on the machine (`claude`, `agy`,
    /// `cursor-agent`; see `pipishrimp agents`) instead of calling a model directly. It works in a
    /// git worktree and its changes come back on a branch; `model` is then the model that tool runs with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

/// A worker model written `agent:claude` means: run that external coding agent (in a git worktree)
/// instead of calling a model (`agent:<name>:<model>` also picks that tool's model). Any worker,
/// never the main agent.
pub const EXTERNAL_AGENT_PREFIX: &str = "agent:";

fn default_max_concurrent() -> u32 {
    4
}
fn default_worker_rounds() -> u32 {
    25
}
fn default_worker_timeout() -> u64 {
    600
}
fn default_true() -> bool {
    true
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            orchestrator_model: None,
            worker_models: Default::default(),
            default_worker_model: None,
            max_concurrent: default_max_concurrent(),
            worker_max_tool_rounds: default_worker_rounds(),
            worker_timeout_secs: default_worker_timeout(),
            auto_continue: true,
            worker_profiles: Default::default(),
        }
    }
}

impl OrchestratorConfig {
    pub const MAX_CONCURRENT_RANGE: std::ops::RangeInclusive<u32> = 1..=16;
    pub const MAX_TOOL_ROUNDS_RANGE: std::ops::RangeInclusive<u32> = 1..=200;
    pub const TIMEOUT_SECS_RANGE: std::ops::RangeInclusive<u64> = 1..=86_400;
    pub const MAX_PROFILES: usize = 12;
    pub const MAX_PROFILE_PROMPT_CHARS: usize = 2000;
    pub const MAX_PROFILE_MODEL_CHARS: usize = 128;

    /// Reject nonsensical caps (`config.set "orchestrator"` returns the message as INVALID_PARAMS).
    pub fn validate(&self) -> Result<(), String> {
        if !Self::MAX_CONCURRENT_RANGE.contains(&self.max_concurrent) {
            return Err(format!(
                "maxConcurrent must be between {} and {}",
                Self::MAX_CONCURRENT_RANGE.start(),
                Self::MAX_CONCURRENT_RANGE.end()
            ));
        }
        if !Self::MAX_TOOL_ROUNDS_RANGE.contains(&self.worker_max_tool_rounds) {
            return Err(format!(
                "workerMaxToolRounds must be between {} and {}",
                Self::MAX_TOOL_ROUNDS_RANGE.start(),
                Self::MAX_TOOL_ROUNDS_RANGE.end()
            ));
        }
        if !Self::TIMEOUT_SECS_RANGE.contains(&self.worker_timeout_secs) {
            return Err(format!(
                "workerTimeoutSecs must be between {} and {}",
                Self::TIMEOUT_SECS_RANGE.start(),
                Self::TIMEOUT_SECS_RANGE.end()
            ));
        }
        let known = ["explore", "code", "review", "general"];
        if let Some(k) = self
            .worker_models
            .keys()
            .find(|k| !known.contains(&k.as_str()))
        {
            return Err(format!(
                "workerModels: unknown role '{k}' (expected explore, code, review or general)"
            ));
        }
        let external = |m: &str| m.starts_with(EXTERNAL_AGENT_PREFIX);
        // the main agent is pipishrimp's own; every worker (any role, or the default) may be one
        if self.orchestrator_model.as_deref().is_some_and(external) {
            return Err(
                "orchestratorModel: an external agent (agent:<name>) can run a worker, not the main agent"
                    .to_string(),
            );
        }
        self.validate_profiles()
    }

    fn validate_profiles(&self) -> Result<(), String> {
        let roles = ["explore", "code", "review", "general"];
        if self.worker_profiles.len() > Self::MAX_PROFILES {
            return Err(format!(
                "workerProfiles: at most {} profiles",
                Self::MAX_PROFILES
            ));
        }
        for (name, p) in &self.worker_profiles {
            let b = name.as_bytes();
            let ok_name = (1..=24).contains(&b.len())
                && b[0].is_ascii_lowercase()
                && b.iter().all(|c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-'
                });
            if !ok_name {
                return Err(format!(
                    "workerProfiles: invalid name '{}' (use a-z, 0-9, _ or -, starting with a letter, at most 24 characters)",
                    name.chars().take(40).collect::<String>()
                ));
            }
            if roles.contains(&name.as_str()) {
                return Err(format!(
                    "workerProfiles: name '{name}' clashes with a role name"
                ));
            }
            if let Some(a) = &p.agent {
                let ok = (1..=24).contains(&a.len())
                    && a.bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
                if !ok {
                    return Err(format!(
                        "workerProfiles.{name}.agent: 1 to 24 characters of a-z, 0-9 or -"
                    ));
                }
            }
            if p.model
                .as_deref()
                .is_some_and(|m| m.starts_with(EXTERNAL_AGENT_PREFIX))
            {
                return Err(format!(
                    "workerProfiles.{name}.model: to run an external agent set `agent`, not a model"
                ));
            }
            if let Some(m) = &p.model {
                if m.is_empty()
                    || m.chars().count() > Self::MAX_PROFILE_MODEL_CHARS
                    || m.chars().any(|c| c.is_whitespace() || c.is_control())
                {
                    return Err(format!(
                        "workerProfiles.{name}.model: 1 to {} characters, no whitespace or control characters",
                        Self::MAX_PROFILE_MODEL_CHARS
                    ));
                }
            }
            if let Some(t) = &p.prompt {
                if t.chars().count() > Self::MAX_PROFILE_PROMPT_CHARS || t.contains('\0') {
                    return Err(format!(
                        "workerProfiles.{name}.prompt: at most {} characters, no NUL",
                        Self::MAX_PROFILE_PROMPT_CHARS
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Snapshot of one worker for `agent.list` and the agents panel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentSummary {
    pub agent_id: String,
    pub parent_session_id: String,
    pub session_id: String,
    pub role: AgentRole,
    pub model: String,
    pub task: String,
    /// Worker profile name, if spawned with one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub status: AgentStatus,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub last_activity: Option<String>,
    /// Final summary once the worker is no longer running.
    #[serde(default)]
    pub summary: Option<String>,
}

/// `agent.list` params.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentListParams {
    pub session_id: String,
}

/// `agent.list` result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentListResult {
    pub agents: Vec<AgentSummary>,
}

/// `agent.cancel` params: cancel one running worker (its turn ends, status `cancelled`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentCancelParams {
    pub agent_id: String,
}

/// `agent.cancel` result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentCancelResult {
    pub cancelled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompletionState {
    Running,
    Stalled,
    Verifying,
    Accepted,
    Rejected,
}

// ------------------------------------------------- sessions / replay / config

/// Session summary as returned by `session.list` / `session.create` /
/// `session.resume`. Timestamps are unix milliseconds.
///
/// ```json
/// {"sessionId":"s1","title":"t","createdAt":1,"updatedAt":2,"projectFolder":"/p","model":"m"}
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub session_id: String,
    pub title: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub project_folder: Option<String>,
    pub model: Option<String>,
    /// Name of the plugin that created the session (absent for client sessions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    /// The creating plugin's connection is gone (absent/false otherwise).
    #[serde(default, skip_serializing_if = "is_false")]
    pub detached: bool,
}

/// Result of `session.create`: `{sessionId, session}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionCreateResult {
    pub session_id: String,
    pub session: SessionSummary,
}

/// One of the last few user/assistant messages of a resumed session, so a client can show
/// where the conversation stopped. Text is truncated.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecentMessage {
    /// `"user"` or `"assistant"`.
    pub role: String,
    pub text: String,
}

/// Result of `session.resume`: `{sessionId, session, messageCount, lastSeq, recent?}`.
/// `lastSeq` is the last event seq of this process (0 if none yet).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionResumeResult {
    pub session_id: String,
    pub session: SessionSummary,
    pub message_count: u64,
    pub last_seq: u64,
    /// The last few user/assistant messages, oldest first (absent when empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent: Vec<RecentMessage>,
}

/// Result of `session.list`: `{sessions: [SessionSummary]}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionListResult {
    pub sessions: Vec<SessionSummary>,
}

/// Params of `session.rename`: `{sessionId, title}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionRenameParams {
    pub session_id: String,
    pub title: String,
}

/// One stored message of `session.messages`. `role` is `user`, `assistant` or `tool` (system
/// messages are not returned); `toolCalls` only on assistant messages, `toolCallId` / `isError` /
/// `images` only on tool results.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HistoryMessage {
    pub role: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    /// Images a tool result carried (screenshots).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ToolImage>,
}

/// Result of `session.messages`: `{messages: HistoryMessage[]}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionMessagesResult {
    pub messages: Vec<HistoryMessage>,
}

/// Params of `session.delete`: `{sessionId, onlyIfEmpty?}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionDeleteParams {
    pub session_id: String,
    /// Delete only when the session has no stored messages; otherwise `{deleted: false}`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub only_if_empty: bool,
}

/// Result of `session.delete`: `{deleted}` (`false` only for `onlyIfEmpty` on a used session).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionDeleteResult {
    pub deleted: bool,
}

/// Params of `session.compact`: `{sessionId, instructions?, model?}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionCompactParams {
    pub session_id: String,
    /// Extra focus for the summary (e.g. "keep the API decisions").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Model that writes the summary; default: the one the session was created with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Result of `session.compact`. `compacted: false` carries a `reason`
/// (e.g. nothing old enough to summarise); the token fields are then equal.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionCompactResult {
    pub compacted: bool,
    pub before_tokens: u64,
    pub after_tokens: u64,
    pub summarized_messages: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Params of `turn.inject`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TurnInjectParams {
    pub session_id: String,
    pub text: String,
}

/// Result of `turn.inject`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TurnInjectResult {
    pub accepted: bool,
}

/// Result of `session.undo`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct SessionUndoResult {
    /// `false`: nothing to undo.
    pub undone: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub restored: Vec<String>,
    #[serde(default)]
    pub removed: Vec<String>,
    /// `path: why` for files that could not be put back.
    #[serde(default)]
    pub failed: Vec<String>,
    /// Files changed again after that turn: left as they are.
    #[serde(default)]
    pub changed: Vec<String>,
    /// Put-back files that something else had also changed during the turn, each with a copy of
    /// its content from before the undo.
    #[serde(default)]
    pub saved: Vec<UndoCopy>,
}

/// One entry of [`SessionUndoResult::saved`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UndoCopy {
    pub path: String,
    pub copy: String,
}

/// Result of `turn.cancel`: `{cancelled}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TurnCancelResult {
    pub cancelled: bool,
}

/// Params of `events.replay`: `{sessionId, afterSeq?}` (afterSeq defaults to 0).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EventsReplayParams {
    pub session_id: String,
    #[serde(default)]
    pub after_seq: u64,
}

/// Result of `events.replay`: `{events, truncated}`. `truncated` means events
/// between `afterSeq` and the oldest buffered one were dropped; reload the
/// session from the store instead.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventsReplayResult {
    pub events: Vec<EventEnvelope>,
    pub truncated: bool,
}

/// Params of the `events.lagged` notification: `{skipped}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventsLaggedParams {
    pub skipped: u64,
}

/// Placeholder returned in place of a stored API key.
pub const REDACTED: &str = "<redacted>";

/// Config key carrying the active LLM provider ([`ProviderConfig`]).
pub const CONFIG_KEY_PROVIDER: &str = "provider";

/// Config key carrying the orchestrator settings ([`OrchestratorConfig`]).
pub const CONFIG_KEY_ORCHESTRATOR: &str = "orchestrator";

/// Value of config key `"provider"`.
///
/// `apiKey` is write-only: `config.get` returns [`REDACTED`] instead, and
/// `Debug` never prints it.
///
/// ```json
/// {"id":"anthropic","style":"anthropic","baseUrl":"https://api.anthropic.com","model":"m","apiKey":"sk-..."}
/// ```
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    pub id: String,
    /// Wire style, e.g. `anthropic` or `openai`.
    pub style: String,
    pub base_url: Option<String>,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
}

impl ProviderConfig {
    /// Copy with the api key replaced by [`REDACTED`] (if one is set).
    pub fn redacted(&self) -> Self {
        let mut c = self.clone();
        if c.api_key.is_some() {
            c.api_key = Some(REDACTED.to_string());
        }
        c
    }
}

impl std::fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderConfig")
            .field("id", &self.id)
            .field("style", &self.style)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| REDACTED))
            .finish()
    }
}

/// Params of `models.list`: `{providerId?}` (default: the current provider).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModelsListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
}

/// Result of `models.list`: `{models, provider}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelsListResult {
    pub models: Vec<String>,
    pub provider: String,
}

/// Params of `config.get`: `{key}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigGetParams {
    pub key: String,
}

/// Result of `config.get`: `{key, value}`; `value` is `null` when unset.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigGetResult {
    pub key: String,
    pub value: Value,
}

/// Params of `config.set`: `{key, value}`. For key `"provider"` the value is a
/// [`ProviderConfig`].
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigSetParams {
    pub key: String,
    pub value: Value,
}

impl std::fmt::Debug for ConfigSetParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The value may carry secrets (provider apiKey).
        f.debug_struct("ConfigSetParams")
            .field("key", &self.key)
            .field("value", &REDACTED)
            .finish()
    }
}

/// Result of `config.set`: `{key}` (the value is never echoed).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigSetResult {
    pub key: String,
}

// ------------------------------------------------------------------ run.start

/// Final state of a `run.start` call.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// A completion contract was given and the acceptance gate passed.
    Accepted,
    /// A completion contract was given and the gate failed after the repair budget.
    Rejected,
    /// No contract; the turn ended normally.
    Complete,
    /// Model/tool/storage failure, or the turn was cancelled.
    Error,
}

/// Params of `run.start`: create a session, send one turn, wait for it to end.
///
/// ```json
/// {"text":"fix it","acceptCommands":["cargo test"],"maxRepairTurns":2,"permissionMode":"allow-read-only"}
/// ```
///
/// With empty `acceptCommands` there is no completion contract and the run
/// resolves as `complete`. `maxRepairTurns` overrides the contract default.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RunStartParams {
    pub text: String,
    pub title: Option<String>,
    pub project_folder: Option<String>,
    pub model: Option<String>,
    pub execution_mode: Option<String>,
    pub permission_mode: Option<PermissionMode>,
    #[serde(default)]
    pub accept_commands: Vec<String>,
    pub max_repair_turns: Option<u32>,
    /// Per-run agent overrides (see [`TurnOverrides`]).
    #[serde(flatten)]
    pub overrides: TurnOverrides,
}

/// Result of `run.start`, sent after the turn's terminal event.
///
/// ```json
/// {"sessionId":"s","turnId":"t","state":"accepted","detail":null}
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunResult {
    pub session_id: String,
    pub turn_id: String,
    pub state: RunState,
    /// Rejection reasons or the error message.
    pub detail: Option<String>,
}

// ------------------------------------------------------------- capabilities

/// Params of the core -> client request `capability.invoke`.
///
/// ```json
/// {"capability":"browser","tool":"browser_navigate","arguments":{"url":"https://example.com"},
///  "sessionId":"s1","turnId":"t1","requestId":"cap-1"}
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityInvokeParams {
    pub capability: String,
    pub tool: String,
    /// Parsed tool arguments (a JSON object).
    pub arguments: Value,
    pub session_id: String,
    pub turn_id: String,
    /// Same value as the JSON-RPC id; used by `capability.cancel`.
    pub request_id: String,
}

/// Result of `capability.invoke`. A tool-level failure is `isError: true`
/// (fed to the model); a JSON-RPC error response is also turned into an error
/// tool result by the core.
///
/// ```json
/// {"content":"navigated","isError":false}
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityInvokeResult {
    pub content: String,
    #[serde(default)]
    pub is_error: bool,
}

/// Params of the core -> client notification `capability.cancel`.
///
/// ```json
/// {"requestId":"cap-1","sessionId":"s1","turnId":"t1"}
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityCancelParams {
    pub request_id: String,
    pub session_id: String,
    pub turn_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_envelope_roundtrip() {
        let env = EventEnvelope {
            session_id: "s1".into(),
            turn_id: Some("t1".into()),
            seq: 7,
            event: Event::TextDelta {
                content: "hi".into(),
            },
        };
        let json = serde_json::to_string(&env).unwrap();
        assert!(json.contains("\"type\":\"text_delta\""));
        assert!(json.contains("\"sessionId\":\"s1\""));
        let back: EventEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(back.seq, 7);
        assert!(matches!(back.event, Event::TextDelta { .. }));
    }

    #[test]
    fn permission_request_roundtrip() {
        let ev = Event::PermissionRequest {
            request_id: "p1".into(),
            tool: ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                extra_content: None,
            },
            risk: RiskLevel::High,
            suggested_scope: None,
        };
        let json = serde_json::to_string(&ev).unwrap();
        let back: Event = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            back,
            Event::PermissionRequest {
                risk: RiskLevel::High,
                ..
            }
        ));
    }
}
