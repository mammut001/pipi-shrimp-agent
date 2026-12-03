//! Client-provided capabilities (design doc `cli-core-split.md` section 5).
//!
//! A client lists capabilities in `initialize` (today: `browser`). When it
//! does, [`ClientCapabilityToolExecutor`] adds that capability's tool specs to
//! the tool list and routes calls to those tools back to the client as the
//! core -> client JSON-RPC request `capability.invoke`. Permission gating is
//! unchanged: the runtime's `PermissionGate` runs before `execute` using the
//! `read_only` / `risk` metadata declared here.
//!
//! Failure model: a call never hangs. It ends with an error tool result when
//! the turn is cancelled (the client is told via `capability.cancel`), when
//! the timeout elapses (same), when the client disconnects, or when the
//! client answers with a JSON-RPC error.

use crate::traits::{ToolContext, ToolExecutor, ToolOutput, ToolSpec};
use async_trait::async_trait;
use pipishrimp_protocol::{
    capability, method, CapabilityCancelParams, CapabilityInvokeParams, CapabilityInvokeResult,
    RiskLevel, RpcError, ToolCall, ToolGateParams, ToolGateResult,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// Default time a client gets to answer one `capability.invoke`.
pub const DEFAULT_CAPABILITY_TIMEOUT: Duration = Duration::from_secs(120);

type Reply = Result<Value, RpcError>;

/// Why a capability call did not produce a client result.
#[derive(Debug, Clone)]
pub enum CapabilityError {
    Disconnected,
    Timeout(Duration),
    Cancelled,
    /// The client answered with a JSON-RPC error.
    Rpc(RpcError),
    /// The client's result did not match `{content, isError}`.
    BadResult(String),
}

impl std::fmt::Display for CapabilityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disconnected => write!(f, "the client disconnected during the call"),
            Self::Timeout(d) => write!(f, "the client did not answer within {}s", d.as_secs_f32()),
            Self::Cancelled => write!(f, "cancelled"),
            Self::Rpc(e) => write!(
                f,
                "the client reported an error ({}): {}",
                e.code, e.message
            ),
            Self::BadResult(m) => write!(f, "the client returned an invalid result: {m}"),
        }
    }
}

/// The connection to one client, as seen by capability calls. Created by the
/// protocol server per connection; closed when the connection ends.
pub struct ClientLink {
    out: mpsc::UnboundedSender<String>,
    capabilities: Mutex<HashSet<String>>,
    /// `None` once closed.
    pending: Mutex<Option<HashMap<String, oneshot::Sender<Reply>>>>,
    next_id: AtomicU64,
}

impl ClientLink {
    pub fn new(out: mpsc::UnboundedSender<String>) -> Arc<Self> {
        Arc::new(Self {
            out,
            capabilities: Mutex::new(HashSet::new()),
            pending: Mutex::new(Some(HashMap::new())),
            next_id: AtomicU64::new(1),
        })
    }

    /// Record what the client advertised in `initialize` (replaces earlier).
    pub fn set_capabilities(&self, caps: impl IntoIterator<Item = String>) {
        *self.capabilities.lock().unwrap() = caps.into_iter().collect();
    }

    pub fn has(&self, capability: &str) -> bool {
        !self.is_closed() && self.capabilities.lock().unwrap().contains(capability)
    }

    pub fn is_closed(&self) -> bool {
        self.pending.lock().unwrap().is_none()
    }

    /// Fail every in-flight call and refuse new ones (client disconnected).
    pub fn close(&self) {
        // Dropping the senders wakes each waiter with `Disconnected`.
        self.pending.lock().unwrap().take();
    }

    /// Route a JSON-RPC response from the client to its waiting call.
    /// Returns false when the id matches no in-flight call (late / unknown).
    pub fn handle_response(&self, response: &Value) -> bool {
        let Some(id) = response.get("id").and_then(Value::as_str) else {
            return false;
        };
        let tx = self
            .pending
            .lock()
            .unwrap()
            .as_mut()
            .and_then(|m| m.remove(id));
        let Some(tx) = tx else { return false };
        let reply: Reply = match response.get("error") {
            Some(e) if !e.is_null() => Err(serde_json::from_value(e.clone()).unwrap_or(RpcError {
                code: -32603,
                message: "malformed error from client".into(),
                data: None,
            })),
            _ => Ok(response.get("result").cloned().unwrap_or(Value::Null)),
        };
        tx.send(reply).is_ok()
    }

    fn send(&self, value: &Value) -> bool {
        self.out.send(value.to_string()).is_ok()
    }

    fn forget(&self, id: &str) {
        if let Some(m) = self.pending.lock().unwrap().as_mut() {
            m.remove(id);
        }
    }

    /// Issue one `capability.invoke` and wait for the answer.
    pub async fn invoke(
        &self,
        capability: &str,
        call: &ToolCall,
        arguments: Value,
        ctx: &ToolContext,
        timeout: Duration,
    ) -> Result<CapabilityInvokeResult, CapabilityError> {
        let request_id = self.new_request_id("cap");
        let params = CapabilityInvokeParams {
            capability: capability.to_string(),
            tool: call.name.clone(),
            arguments,
            session_id: ctx.session_id.clone(),
            turn_id: ctx.turn_id.clone(),
            request_id: request_id.clone(),
        };
        let value = self
            .request(
                request_id,
                method::CAPABILITY_INVOKE,
                json!(params),
                ctx,
                timeout,
            )
            .await?;
        Ok(
            serde_json::from_value(value).unwrap_or_else(|e| CapabilityInvokeResult {
                content: format!("invalid result from client: {e}"),
                is_error: true,
            }),
        )
    }

    /// Issue one `tool.gate` and wait for the answer. Every failure is an
    /// `Err`: callers must treat it as a denial (fail closed).
    pub async fn tool_gate(
        &self,
        call: &ToolCall,
        arguments: Value,
        ctx: &ToolContext,
        timeout: Duration,
    ) -> Result<ToolGateResult, CapabilityError> {
        let request_id = self.new_request_id("gate");
        let params = ToolGateParams {
            session_id: ctx.session_id.clone(),
            turn_id: ctx.turn_id.clone(),
            tool_call_id: call.id.clone(),
            tool: call.name.clone(),
            arguments,
            request_id: request_id.clone(),
        };
        let value = self
            .request(request_id, method::TOOL_GATE, json!(params), ctx, timeout)
            .await?;
        serde_json::from_value(value).map_err(|e| CapabilityError::BadResult(e.to_string()))
    }

    fn new_request_id(&self, prefix: &str) -> String {
        format!("{prefix}-{}", self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    /// Send one core -> client request and wait for its answer, the turn's
    /// cancellation or the timeout. Whenever this ends without an answer the
    /// client is told (`capability.cancel`) and a late response is ignored.
    async fn request(
        &self,
        request_id: String,
        rpc_method: &str,
        params: Value,
        ctx: &ToolContext,
        timeout: Duration,
    ) -> Result<Value, CapabilityError> {
        let (tx, rx) = oneshot::channel();
        match self.pending.lock().unwrap().as_mut() {
            Some(m) => {
                m.insert(request_id.clone(), tx);
            }
            None => return Err(CapabilityError::Disconnected),
        }
        let line = json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": rpc_method,
            "params": params,
        });
        if !self.send(&line) {
            self.forget(&request_id);
            return Err(CapabilityError::Disconnected);
        }
        // Whenever this future ends without an answer (timeout, cancellation,
        // or being dropped by the runtime's cancel `select!`), tell the client
        // to stop and forget the id so a late response is ignored.
        let mut abandon = AbandonGuard {
            link: self,
            request_id,
            session_id: ctx.session_id.clone(),
            turn_id: ctx.turn_id.clone(),
            armed: true,
        };
        let outcome = tokio::select! {
            r = rx => {
                abandon.armed = false;
                return match r {
                    Ok(Ok(res)) => Ok(res),
                    Ok(Err(e)) => Err(CapabilityError::Rpc(e)),
                    Err(_) => Err(CapabilityError::Disconnected),
                };
            }
            _ = ctx.cancel.cancelled() => CapabilityError::Cancelled,
            _ = tokio::time::sleep(timeout) => CapabilityError::Timeout(timeout),
        };
        Err(outcome)
    }
}

struct AbandonGuard<'a> {
    link: &'a ClientLink,
    request_id: String,
    session_id: String,
    turn_id: String,
    armed: bool,
}

impl Drop for AbandonGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.link.forget(&self.request_id);
        let _ = self.link.send(&json!({
            "jsonrpc": "2.0",
            "method": method::CAPABILITY_CANCEL,
            "params": CapabilityCancelParams {
                request_id: self.request_id.clone(),
                session_id: self.session_id.clone(),
                turn_id: self.turn_id.clone(),
            },
        }));
    }
}

// ---------------------------------------------------------------- specs

/// Browser tool specs, mirroring the desktop's `browser_*` tool definitions
/// (`src/services/browser/browserTools.ts` names / read-only set and the engine
/// `tool_catalog` schemas). Risk follows the desktop policy
/// (`isBrowserMutationTool` => high): reading the user's live browser page is
/// medium (asks under `ask`), pure navigation/typing/clicking is high.
pub fn browser_specs() -> Vec<ToolSpec> {
    fn spec(
        name: &str,
        description: &str,
        read_only: bool,
        risk: RiskLevel,
        properties: Value,
        required: &[&str],
    ) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: description.into(),
            input_schema: json!({
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false
            }),
            read_only,
            risk,
        }
    }
    use RiskLevel::{High, Medium};
    vec![
        spec(
            "browser_navigate",
            "Navigate the browser to a URL.",
            false,
            High,
            json!({
                "url": {"type": "string", "description": "Full URL to navigate to"},
                "wait_selector": {"type": "string", "description": "Optional selector to wait for"}
            }),
            &["url"],
        ),
        spec(
            "browser_get_page",
            "Get the current browser PageState as pretty JSON.",
            true,
            Medium,
            json!({}),
            &[],
        ),
        spec(
            "browser_click",
            "Click an element on the current browser page.",
            false,
            High,
            json!({
                "element_id": {"type": "number"},
                "backend_node_id": {"type": "number"},
                "navigation_id": {"type": "string"}
            }),
            &[],
        ),
        spec(
            "browser_type",
            "Type text into an input element.",
            false,
            High,
            json!({
                "element_id": {"type": "number"},
                "backend_node_id": {"type": "number"},
                "navigation_id": {"type": "string"},
                "text": {"type": "string"}
            }),
            &["text"],
        ),
        spec(
            "browser_scroll",
            "Scroll the current browser page.",
            false,
            Medium,
            json!({
                "direction": {"type": "string", "enum": ["down", "up"]},
                "pixels": {"type": "number"}
            }),
            &["direction"],
        ),
        spec(
            "browser_get_text",
            "Get the visible text content of the current page.",
            true,
            Medium,
            json!({"max_length": {"type": "number"}}),
            &[],
        ),
        spec(
            "browser_screenshot",
            "Take a screenshot of the current browser page.",
            true,
            Medium,
            json!({}),
            &[],
        ),
        spec(
            "browser_extract_content",
            "Extract structured content from the current page.",
            true,
            Medium,
            json!({}),
            &[],
        ),
        spec(
            "browser_press_key",
            "Press a keyboard key on the current page.",
            false,
            High,
            json!({"key": {"type": "string"}}),
            &["key"],
        ),
        spec(
            "browser_wait",
            "Wait for a specified number of seconds or until a selector appears.",
            false,
            Medium,
            json!({"seconds": {"type": "number"}, "selector": {"type": "string"}}),
            &[],
        ),
    ]
}

/// Capability that provides `tool`, if it is one of the known client tools.
pub fn capability_for_tool(tool: &str) -> Option<&'static str> {
    browser_specs()
        .iter()
        .any(|s| s.name == tool)
        .then_some(capability::BROWSER)
}

fn specs_for(capability: &str) -> Vec<ToolSpec> {
    match capability {
        capability::BROWSER => browser_specs(),
        _ => vec![],
    }
}

// ------------------------------------------------------------- executor

/// Composes the engine executor with client-provided capability tools.
/// Tool name routing: names of known capability tools go to the client (when
/// it advertised the capability), everything else goes to `inner`.
pub struct ClientCapabilityToolExecutor {
    inner: Arc<dyn ToolExecutor>,
    link: RwLock<Option<Arc<ClientLink>>>,
    timeout: Duration,
}

impl ClientCapabilityToolExecutor {
    pub fn new(inner: Arc<dyn ToolExecutor>) -> Self {
        Self {
            inner,
            link: RwLock::new(None),
            timeout: DEFAULT_CAPABILITY_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn live_link(&self) -> Option<Arc<ClientLink>> {
        self.link.read().unwrap().clone().filter(|l| !l.is_closed())
    }

    fn with_capability_tools(&self, mut tools: Vec<ToolSpec>) -> Vec<ToolSpec> {
        if let Some(link) = self.live_link() {
            // Only the browser capability provides tools today; add more here as they appear.
            let cap = capability::BROWSER;
            if link.has(cap) {
                tools.extend(specs_for(cap));
            }
        }
        tools
    }
}

#[async_trait]
impl ToolExecutor for ClientCapabilityToolExecutor {
    fn list_tools(&self) -> Vec<ToolSpec> {
        self.with_capability_tools(self.inner.list_tools())
    }

    fn list_tools_for(&self, session_id: &str) -> Vec<ToolSpec> {
        self.with_capability_tools(self.inner.list_tools_for(session_id))
    }

    fn take_notices(&self) -> Vec<String> {
        self.inner.take_notices()
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
        let Some(cap) = capability_for_tool(&call.name) else {
            return self.inner.execute(call, ctx).await;
        };
        let Some(link) = self.live_link().filter(|l| l.has(cap)) else {
            return Ok(ToolOutput::error(format!(
                "Tool '{}' needs the '{cap}' capability, which the connected client does not provide (or it disconnected).",
                call.name
            )));
        };
        let arguments: Value = if call.arguments.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str(&call.arguments) {
                Ok(v @ Value::Object(_)) => v,
                Ok(_) => {
                    return Ok(ToolOutput::error(format!(
                        "Arguments for tool '{}' must be a JSON object",
                        call.name
                    )))
                }
                Err(e) => {
                    return Ok(ToolOutput::error(format!(
                        "Invalid JSON arguments for tool '{}': {e}",
                        call.name
                    )))
                }
            }
        };
        Ok(
            match link.invoke(cap, call, arguments, ctx, self.timeout).await {
                Ok(r) => ToolOutput {
                    content: r.content,
                    is_error: r.is_error,
                },
                Err(e) => ToolOutput::error(format!(
                    "Client capability call '{}' failed: {e}",
                    call.name
                )),
            },
        )
    }

    fn attach_client(&self, link: Option<Arc<ClientLink>>) {
        *self.link.write().unwrap() = link;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_specs_match_desktop_tool_names_and_read_only_set() {
        let specs = browser_specs();
        let names: Vec<_> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "browser_navigate",
                "browser_get_page",
                "browser_click",
                "browser_type",
                "browser_scroll",
                "browser_get_text",
                "browser_screenshot",
                "browser_extract_content",
                "browser_press_key",
                "browser_wait",
            ]
        );
        let ro: Vec<_> = specs
            .iter()
            .filter(|s| s.read_only)
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(
            ro,
            [
                "browser_get_page",
                "browser_get_text",
                "browser_screenshot",
                "browser_extract_content"
            ]
        );
        // Nothing on a live browser is "low": reads ask under `ask` mode.
        assert!(specs.iter().all(|s| s.risk != RiskLevel::Low));
        assert_eq!(capability_for_tool("browser_click"), Some("browser"));
        assert_eq!(capability_for_tool("read_file"), None);
    }
}
