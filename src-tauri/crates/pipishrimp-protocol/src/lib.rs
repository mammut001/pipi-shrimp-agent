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

pub const PROTOCOL_VERSION: u32 = 1;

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
}

pub mod method {
    pub const INITIALIZE: &str = "initialize";
    pub const SESSION_CREATE: &str = "session.create";
    pub const SESSION_RESUME: &str = "session.resume";
    pub const SESSION_LIST: &str = "session.list";
    pub const TURN_SEND: &str = "turn.send";
    pub const TURN_CANCEL: &str = "turn.cancel";
    pub const PERMISSION_RESPOND: &str = "permission.respond";
    pub const CONFIG_GET: &str = "config.get";
    pub const CONFIG_SET: &str = "config.set";
    pub const RUN_START: &str = "run.start";
    /// Notification method used for all core -> client events.
    pub const EVENT: &str = "event";
}

// ------------------------------------------------------------ request params

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    pub protocol_version: u32,
    pub client: ClientKind,
    /// Capabilities the client itself provides (e.g. `permission.prompt`, `browser`).
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Tui,
    Headless,
    Desktop,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: u32,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRef {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnSendResult {
    pub turn_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnCancelParams {
    pub session_id: String,
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    /// Ask the client for every risky tool call.
    Ask,
    /// Deny everything that is not read-only.
    Deny,
    AllowReadOnly,
    AllowAll,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CancelReason {
    UserCancel,
    OwnershipLost,
    Aborted,
}

/// Event envelope: every event carries routing + ordering info.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventEnvelope {
    pub session_id: String,
    pub turn_id: Option<String>,
    /// Monotonic per session; lets reconnecting clients resume.
    pub seq: u64,
    #[serde(flatten)]
    pub event: Event,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    TextDelta { content: String },
    ReasoningDelta { content: String },
    ToolCall { tool: ToolCall },
    ToolResult { id: String, content: String, is_error: bool },
    ToolsCancelled { tools: Vec<ToolRef>, reason: CancelReason },
    StatusUpdate { message: String },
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
    TurnComplete { token_usage: Option<TokenUsage> },
    Error { error: String },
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_envelope_roundtrip() {
        let env = EventEnvelope {
            session_id: "s1".into(),
            turn_id: Some("t1".into()),
            seq: 7,
            event: Event::TextDelta { content: "hi".into() },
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
            tool: ToolCall { id: "c1".into(), name: "bash".into(), arguments: "{}".into() },
            risk: RiskLevel::High,
            suggested_scope: None,
        };
        let json = serde_json::to_string(&ev).unwrap();
        let back: Event = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, Event::PermissionRequest { risk: RiskLevel::High, .. }));
    }
}
