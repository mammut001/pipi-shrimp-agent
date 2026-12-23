//! Capability traits the core is generic over. The CLI wires real
//! implementations (from `pipishrimp-engine`); tests use [`crate::mock`].

use async_trait::async_trait;
use futures::stream::BoxStream;
pub use pipishrimp_protocol::ToolImage;
use pipishrimp_protocol::{PermissionDecision, PermissionMode, RiskLevel, TokenUsage, ToolCall};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

// ------------------------------------------------------------------ messages

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatMessage {
    pub role: Role,
    pub content: String,
    /// Tool calls requested by an assistant message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// For `Role::Tool`: the call this message answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_error: bool,
    /// For `Role::Tool`: images the tool returned (screenshots), shown to vision models.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ToolImage>,
    /// For `Role::Assistant` with tool calls: the model's reasoning, kept because some providers
    /// (Moonshot / Kimi) refuse the history without it. Not part of the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl ChatMessage {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: text.into(),
            tool_calls: vec![],
            tool_call_id: None,
            is_error: false,
            images: vec![],
            reasoning: None,
        }
    }
    pub fn assistant(text: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: text.into(),
            tool_calls,
            tool_call_id: None,
            is_error: false,
            images: vec![],
            reasoning: None,
        }
    }
    pub fn tool_result(id: impl Into<String>, content: impl Into<String>, is_error: bool) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: vec![],
            tool_call_id: Some(id.into()),
            is_error,
            images: vec![],
            reasoning: None,
        }
    }
}

// ----------------------------------------------------------------------- LLM

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatRequest {
    pub model: Option<String>,
    pub system: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolSpec>,
    /// Per-turn provider override (agent-specific key / base URL); `None` =
    /// the client's global provider. `Debug` never prints the api key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<pipishrimp_protocol::ProviderConfig>,
    /// Thinking effort for this request (`low|medium|high|xhigh|max`); `None` = env/model default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// One item of a streaming model response.
#[derive(Debug, Clone, PartialEq)]
pub enum LlmChunk {
    Text(String),
    Reasoning(String),
    /// A fully assembled tool call (arguments complete).
    ToolCall(ToolCall),
    Usage(TokenUsage),
    /// The client is asking the model again, for the reason given (its previous attempt ended in
    /// a malformed tool call, or the provider refused an attachment): the text streamed so far
    /// for this request was part of the dropped attempt and is not the answer.
    Restart(String),
    /// The reply did not end normally.
    Stop(StopReason),
}

/// Why a reply ended early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The text ran into the output limit.
    Cut,
    /// The provider refused or filtered the reply.
    Blocked,
    /// The output limit cut a tool call: there is no call to run.
    CutToolCall,
}

pub type LlmStream = BoxStream<'static, anyhow::Result<LlmChunk>>;

tokio::task_local! {
    /// Where a client leaves the provider-reported usage of a request whose stream is dropped
    /// before its end (a cancel). Set around `LlmClient::stream_chat`.
    pub static ABANDONED_USAGE: Arc<std::sync::Mutex<Option<TokenUsage>>>;
}

#[async_trait]
pub trait LlmClient: Send + Sync {
    /// Start a streaming chat completion. Dropping the stream aborts the request.
    async fn stream_chat(&self, request: ChatRequest) -> anyhow::Result<LlmStream>;
}

// --------------------------------------------------------------------- tools

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON schema of the arguments.
    pub input_schema: Value,
    pub read_only: bool,
    pub risk: RiskLevel,
    /// Tools that act on the same thing (the tools of one plugin MCP server, such as a browser).
    /// "Allow for this session" on one of them at low or medium risk covers all of them up to
    /// medium risk, so a browsing task asks once instead of once per kind of click. High-risk
    /// tools of the group are still granted one by one. The group is also the permission
    /// request's `suggestedScope`, written as a tool-name pattern (`browser__playwright__*`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_group: Option<String>,
    /// Offered to the model only once this key is on in the session, so a task that never needs
    /// the tool does not carry its schema in every request. A key goes on when a tool output
    /// names it in [`ToolOutput::activates`] (a plugin skill was loaded), or when a tool with
    /// this key is called, in this turn or earlier in the session; from then on for the rest of
    /// the session, starting with the next model request of the same turn. A turn with an
    /// explicit tool allowlist offers its tools at once. `None`: always offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<String>,
}

impl ToolSpec {
    pub fn new(name: &str, read_only: bool, risk: RiskLevel) -> Self {
        Self {
            name: name.into(),
            description: String::new(),
            input_schema: serde_json::json!({"type": "object"}),
            read_only,
            risk,
            grant_group: None,
            deferred: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolContext {
    pub session_id: String,
    /// Id of the running turn (empty outside a turn).
    pub turn_id: String,
    pub work_dir: Option<String>,
    /// Cancelled when the turn is cancelled; long-running tools should abort.
    pub cancel: CancellationToken,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
    /// Images that go with `content` (a screenshot); empty for most tools.
    pub images: Vec<ToolImage>,
    /// [`ToolSpec::deferred`] keys this output turns on (`load_skill` names its plugin).
    pub activates: Vec<String>,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            images: vec![],
            activates: vec![],
        }
    }
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            images: vec![],
            activates: vec![],
        }
    }
}

#[async_trait]
pub trait ToolExecutor: Send + Sync {
    fn list_tools(&self) -> Vec<ToolSpec>;
    /// Tools for a turn of `session_id`. Defaults to [`list_tools`](Self::list_tools);
    /// the orchestrator wrapper adds `spawn_agent` & co. on orchestrator turns only.
    fn list_tools_for(&self, _session_id: &str) -> Vec<ToolSpec> {
        self.list_tools()
    }
    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> anyhow::Result<ToolOutput>;

    /// One-line notices the executor wants the user to see (e.g. a plugin process that
    /// failed). Drained by the runtime after listing tools and after each tool call and
    /// emitted as `status_update` events. Wrappers must delegate to their inner executor.
    fn take_notices(&self) -> Vec<String> {
        Vec::new()
    }

    /// Plugin servers that the next [`list_tools_for`](Self::list_tools_for) has to start before
    /// it can list their tools (`browser/playwright`). A first start can take a while (`npx`
    /// downloads the package), so the runtime shows them as a status first. Wrappers must delegate
    /// to their inner executor.
    fn starting(&self) -> Vec<String> {
        Vec::new()
    }

    /// Called by the protocol server with the current client connection after
    /// `initialize` (and with `None` when it ends). Executors that route calls
    /// back to the client (see [`crate::capability`]) keep it; others ignore it.
    fn attach_client(&self, _link: Option<Arc<crate::capability::ClientLink>>) {}

    /// Called once by `SessionRuntime::new` with a non-owning handle to the runtime these
    /// tools belong to. Executors that serve plugin connections on that runtime (tool-provider
    /// plugins) keep it; the handle is weak so the executor never keeps the runtime alive.
    /// Wrappers must delegate to their inner executor.
    fn bind_runtime(&self, _runtime: crate::runtime::WeakRuntime) {}

    /// The registry for additional named tool providers (plugins), when this
    /// executor supports them (see [`crate::capability::ClientCapabilityToolExecutor`]).
    fn provider_registry(&self) -> Option<Arc<crate::capability::ProviderRegistry>> {
        None
    }
}

// ------------------------------------------------------------------- storage

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionMeta {
    pub id: String,
    pub title: Option<String>,
    pub project_folder: Option<String>,
    pub model: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// Set for orchestrator worker sessions: the orchestrator session that spawned it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
}

impl From<SessionMeta> for pipishrimp_protocol::SessionSummary {
    fn from(m: SessionMeta) -> Self {
        Self {
            session_id: m.id,
            title: m.title,
            created_at: m.created_at,
            updated_at: m.updated_at,
            project_folder: m.project_folder,
            model: m.model,
            created_by: None,
            detached: false,
        }
    }
}

#[async_trait]
pub trait SessionStore: Send + Sync {
    async fn create_session(&self, meta: SessionMeta) -> anyhow::Result<()>;
    async fn get_session(&self, id: &str) -> anyhow::Result<Option<SessionMeta>>;
    async fn list_sessions(&self) -> anyhow::Result<Vec<SessionMeta>>;
    async fn append_messages(&self, id: &str, messages: &[ChatMessage]) -> anyhow::Result<()>;
    async fn load_messages(&self, id: &str) -> anyhow::Result<Vec<ChatMessage>>;
    /// Change a session's title. Stores that cannot rename say so.
    async fn rename_session(&self, _id: &str, _title: &str) -> anyhow::Result<()> {
        anyhow::bail!("this store cannot rename sessions")
    }
    /// Delete a session and its messages for good. `Ok(false)` when it did not exist.
    async fn delete_session(&self, _id: &str) -> anyhow::Result<bool> {
        anyhow::bail!("this store cannot delete sessions")
    }
    /// Record a finished turn's token usage against the session. Stores that keep no usage
    /// ignore it.
    async fn record_usage(&self, _session_id: &str, _usage: &TokenUsage) -> anyhow::Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------- permission

#[derive(Clone)]
pub struct PermissionQuery {
    pub session_id: String,
    pub request_id: String,
    pub tool: ToolCall,
    pub read_only: bool,
    pub risk: RiskLevel,
    pub mode: PermissionMode,
    /// Set when the call deletes or irreversibly rewrites data: gates must
    /// ask (never auto-allow, whatever `mode` says).
    pub destructive: Option<String>,
    /// Call once the gate is genuinely waiting for a client answer: the runtime
    /// uses it to emit the `permission_request` event (so a response can never
    /// arrive before the gate is ready, and headless gates never emit it).
    pub announce: Arc<dyn Fn() + Send + Sync>,
}

#[async_trait]
pub trait PermissionGate: Send + Sync {
    /// Decide whether a tool call may run. Must return promptly (as `Deny`)
    /// when `cancel` fires.
    async fn decide(
        &self,
        query: &PermissionQuery,
        cancel: &CancellationToken,
    ) -> PermissionDecision;

    /// Deliver a client's answer to an outstanding request. Returns false when
    /// the request is unknown (always, for headless gates).
    fn respond(&self, _request_id: &str, _decision: PermissionDecision) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tc() -> ToolCall {
        ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
            extra_content: None,
        }
    }

    #[test]
    fn constructors_set_role_and_linkage() {
        let u = ChatMessage::user("hi");
        assert_eq!((u.role, u.content.as_str()), (Role::User, "hi"));
        assert!(u.tool_calls.is_empty() && u.tool_call_id.is_none() && !u.is_error);

        let a = ChatMessage::assistant("ok", vec![tc()]);
        assert_eq!(a.role, Role::Assistant);
        assert_eq!(a.tool_calls.len(), 1);

        let t = ChatMessage::tool_result("c1", "boom", true);
        assert_eq!(t.role, Role::Tool);
        assert_eq!(t.tool_call_id.as_deref(), Some("c1"));
        assert!(t.is_error);
    }

    #[test]
    fn stored_message_json_omits_empty_fields() {
        // Messages are persisted: the shape must stay small and stable.
        assert_eq!(
            serde_json::to_value(ChatMessage::user("hi")).unwrap(),
            json!({"role": "user", "content": "hi"})
        );
        assert_eq!(
            serde_json::to_value(ChatMessage::tool_result("c1", "x", false)).unwrap(),
            json!({"role": "tool", "content": "x", "tool_call_id": "c1"})
        );
        let v = serde_json::to_value(ChatMessage::tool_result("c1", "x", true)).unwrap();
        assert_eq!(v["is_error"], true);
    }

    #[test]
    fn older_stored_messages_without_optional_fields_still_load() {
        let m: ChatMessage =
            serde_json::from_value(json!({"role": "assistant", "content": "done"})).unwrap();
        assert_eq!(m, ChatMessage::assistant("done", vec![]));
        for role in ["system", "user", "assistant", "tool"] {
            let m: ChatMessage =
                serde_json::from_value(json!({"role": role, "content": ""})).unwrap();
            assert_eq!(serde_json::to_value(m.role).unwrap(), role);
        }
        assert!(
            serde_json::from_value::<ChatMessage>(json!({"role": "bot", "content": ""})).is_err()
        );
    }

    #[test]
    fn tool_spec_and_output_helpers() {
        let s = ToolSpec::new("read_file", true, RiskLevel::Low);
        assert_eq!(
            (s.name.as_str(), s.read_only, s.risk),
            ("read_file", true, RiskLevel::Low)
        );
        assert_eq!(s.input_schema, json!({"type": "object"}));
        assert!(s.description.is_empty());

        assert_eq!(
            ToolOutput::ok("fine"),
            ToolOutput {
                content: "fine".into(),
                is_error: false,
                images: vec![],
                activates: vec![],
            }
        );
        assert_eq!(
            ToolOutput::error("bad"),
            ToolOutput {
                content: "bad".into(),
                is_error: true,
                images: vec![],
                activates: vec![],
            }
        );
    }
}
