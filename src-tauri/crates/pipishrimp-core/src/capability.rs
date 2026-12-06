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
    ProviderToolSpec, RiskLevel, RpcError, ToolCall, ToolGateParams, ToolGateResult,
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
            grant_group: None,
            deferred: None,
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

// ------------------------------------------------------------- providers

/// Most tools one provider may declare.
pub const MAX_PROVIDER_TOOLS: usize = 64;
/// Longest model-visible tool name (`<provider>__<tool>`).
pub const MAX_TOOL_NAME_LEN: usize = 64;
/// Longest accepted tool description, in bytes.
pub const MAX_TOOL_DESCRIPTION_BYTES: usize = 2048;
/// Longest accepted serialized input schema, in bytes.
pub const MAX_TOOL_SCHEMA_BYTES: usize = 16 * 1024;
/// Provider results are truncated to this many bytes.
pub const MAX_PROVIDER_RESULT_BYTES: usize = 64 * 1024;

/// Provider names that would read like a built-in namespace.
pub const RESERVED_PROVIDER_NAMES: &[&str] = &[
    "browser", "mcp", "core", "builtin", "system", "tool", "tools", "agent",
];

/// Why a provider could not be attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    /// Name charset/length, or a reserved name.
    InvalidName(String),
    /// A provider with this name is already attached.
    Duplicate(String),
    /// A declared tool is invalid (name, description/schema caps, duplicates, ...).
    InvalidTool(String),
    /// The executor has no provider support (not wrapped in a
    /// [`ClientCapabilityToolExecutor`]).
    Unsupported,
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidName(m) => write!(f, "invalid provider name: {m}"),
            Self::Duplicate(n) => write!(f, "a provider named '{n}' is already attached"),
            Self::InvalidTool(m) => write!(f, "invalid provider tool: {m}"),
            Self::Unsupported => write!(f, "this runtime's tool executor has no provider support"),
        }
    }
}

impl std::error::Error for ProviderError {}

/// Options of [`ProviderRegistry::attach`].
#[derive(Debug, Clone, Default)]
pub struct ProviderOptions {
    /// Tools are visible only in sessions created by `owner` (requires `owner`).
    pub session_scoped: bool,
    /// Plugin whose sessions a scoped provider's tools are visible in.
    pub owner: Option<String>,
}

struct ProviderEntry {
    id: u64,
    name: String,
    link: Arc<ClientLink>,
    /// Model-visible specs (namespaced names).
    specs: Vec<ToolSpec>,
    /// namespaced name -> the provider's own tool name.
    remote: HashMap<String, String>,
    session_scoped: bool,
    owner: Option<String>,
}

/// The extra capability providers of one executor. Cheap to share.
pub struct ProviderRegistry {
    inner: Arc<dyn ToolExecutor>,
    entries: Mutex<Vec<Arc<ProviderEntry>>>,
    next_id: AtomicU64,
    owners: RwLock<Option<Arc<crate::scope::SessionOwners>>>,
}

/// Detaches its provider when dropped (or via [`detach`](Self::detach)).
/// In-flight calls are not aborted by a detach; they end when their link
/// closes or they time out. New calls fail with a clear error.
pub struct ProviderHandle {
    registry: Arc<ProviderRegistry>,
    id: u64,
    name: String,
}

impl ProviderHandle {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn detach(self) {}
}

impl Drop for ProviderHandle {
    fn drop(&mut self) {
        self.registry
            .entries
            .lock()
            .unwrap()
            .retain(|e| e.id != self.id);
    }
}

impl std::fmt::Debug for ProviderHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderHandle")
            .field("name", &self.name)
            .finish()
    }
}

fn valid_tool_name(n: &str) -> bool {
    let mut c = n.chars();
    matches!(c.next(), Some(f) if f.is_ascii_alphanumeric())
        && c.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Validate one declared tool and clamp its metadata. Unspecified = not
/// read-only + `high`; a tool that is not read-only is never below `medium`;
/// a read-only tool without a declared risk is `medium`.
fn clamp_spec(provider: &str, t: &ProviderToolSpec) -> Result<ToolSpec, ProviderError> {
    let bad = |m: String| ProviderError::InvalidTool(m);
    if !valid_tool_name(&t.name) {
        return Err(bad(format!(
            "tool name '{}' must match [A-Za-z0-9][A-Za-z0-9_-]*",
            t.name
        )));
    }
    let full = format!("{provider}__{}", t.name);
    if full.len() > MAX_TOOL_NAME_LEN {
        return Err(bad(format!(
            "'{full}' is longer than {MAX_TOOL_NAME_LEN} characters"
        )));
    }
    if t.description.len() > MAX_TOOL_DESCRIPTION_BYTES {
        return Err(bad(format!(
            "description of '{}' exceeds {MAX_TOOL_DESCRIPTION_BYTES} bytes",
            t.name
        )));
    }
    if !t.input_schema.is_object() {
        return Err(bad(format!(
            "inputSchema of '{}' must be a JSON object",
            t.name
        )));
    }
    if t.input_schema.to_string().len() > MAX_TOOL_SCHEMA_BYTES {
        return Err(bad(format!(
            "inputSchema of '{}' exceeds {MAX_TOOL_SCHEMA_BYTES} bytes",
            t.name
        )));
    }
    let read_only = t.read_only == Some(true);
    let risk = match (read_only, t.risk) {
        (true, r) => r.unwrap_or(RiskLevel::Medium),
        (false, None) => RiskLevel::High,
        (false, Some(RiskLevel::Low)) => RiskLevel::Medium,
        (false, Some(r)) => r,
    };
    Ok(ToolSpec {
        name: full,
        description: t.description.clone(),
        input_schema: t.input_schema.clone(),
        read_only,
        risk,
        grant_group: None,
        deferred: None,
    })
}

impl ProviderRegistry {
    fn new(inner: Arc<dyn ToolExecutor>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            entries: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            owners: RwLock::new(None),
        })
    }

    /// Session ownership used to scope tools (the runtime binds its own).
    pub fn bind_owners(&self, owners: Arc<crate::scope::SessionOwners>) {
        *self.owners.write().unwrap() = Some(owners);
    }

    /// Attach a provider. `specs` are validated (see [`clamp_spec`] rules in
    /// the module docs); the model sees `<name>__<tool>`. Names that equal a
    /// built-in tool or a browser tool are refused, as are duplicates.
    pub fn attach(
        self: &Arc<Self>,
        name: &str,
        link: Arc<ClientLink>,
        specs: &[ProviderToolSpec],
        options: ProviderOptions,
    ) -> Result<ProviderHandle, ProviderError> {
        if !crate::scope::valid_plugin_name(name) {
            return Err(ProviderError::InvalidName(format!(
                "'{name}' must match [a-z0-9][a-z0-9-]{{0,31}}"
            )));
        }
        if RESERVED_PROVIDER_NAMES.contains(&name) {
            return Err(ProviderError::InvalidName(format!("'{name}' is reserved")));
        }
        if options.session_scoped && options.owner.is_none() {
            return Err(ProviderError::InvalidName(
                "a session-scoped provider needs an owner".into(),
            ));
        }
        if specs.len() > MAX_PROVIDER_TOOLS {
            return Err(ProviderError::InvalidTool(format!(
                "more than {MAX_PROVIDER_TOOLS} tools"
            )));
        }
        let reserved: HashSet<String> = self
            .inner
            .list_tools()
            .into_iter()
            .map(|s| s.name)
            .chain(browser_specs().into_iter().map(|s| s.name))
            .collect();
        let mut clamped = Vec::with_capacity(specs.len());
        let mut remote = HashMap::new();
        for t in specs {
            let spec = clamp_spec(name, t)?;
            if reserved.contains(&spec.name) {
                return Err(ProviderError::InvalidTool(format!(
                    "'{}' would shadow a built-in tool",
                    spec.name
                )));
            }
            if remote.insert(spec.name.clone(), t.name.clone()).is_some() {
                return Err(ProviderError::InvalidTool(format!(
                    "duplicate tool '{}'",
                    t.name
                )));
            }
            clamped.push(spec);
        }
        let mut entries = self.entries.lock().unwrap();
        // A provider whose link closed is gone for good: reclaim its name.
        entries.retain(|e| !e.link.is_closed());
        if entries.iter().any(|e| e.name == name) {
            return Err(ProviderError::Duplicate(name.to_string()));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        entries.push(Arc::new(ProviderEntry {
            id,
            name: name.to_string(),
            link,
            specs: clamped,
            remote,
            session_scoped: options.session_scoped,
            owner: options.owner,
        }));
        Ok(ProviderHandle {
            registry: self.clone(),
            id,
            name: name.to_string(),
        })
    }

    fn visible(&self, e: &ProviderEntry, session_id: Option<&str>) -> bool {
        if e.link.is_closed() {
            return false;
        }
        if !e.session_scoped {
            return true;
        }
        let (Some(sid), Some(owner)) = (session_id, e.owner.as_deref()) else {
            return false;
        };
        self.owners
            .read()
            .unwrap()
            .as_ref()
            .and_then(|o| o.plugin_of(sid))
            .is_some_and(|p| p == owner)
    }

    /// Provider tools visible in `session_id` (`None` = global tools only).
    fn specs_for(&self, session_id: Option<&str>) -> Vec<ToolSpec> {
        let entries: Vec<_> = self.entries.lock().unwrap().clone();
        entries
            .iter()
            .filter(|e| self.visible(e, session_id))
            .flat_map(|e| e.specs.iter().cloned())
            .collect()
    }

    fn find(&self, tool: &str) -> Option<(Arc<ProviderEntry>, String)> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .find_map(|e| e.remote.get(tool).map(|r| (e.clone(), r.clone())))
    }

    /// Names of the attached providers (diagnostics).
    pub fn provider_names(&self) -> Vec<String> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.name.clone())
            .collect()
    }
}

fn truncate_result(mut s: String) -> String {
    if s.len() <= MAX_PROVIDER_RESULT_BYTES {
        return s;
    }
    let mut cut = MAX_PROVIDER_RESULT_BYTES;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    let total = s.len();
    s.truncate(cut);
    s.push_str(&format!(
        "\n[output truncated: {total} bytes, kept the first {cut}]"
    ));
    s
}

// ------------------------------------------------------------- executor

/// Composes the engine executor with client-provided capability tools.
/// Tool name routing: names of known capability tools go to the client (when
/// it advertised the capability), names of attached provider tools
/// (`<provider>__<tool>`) go to that provider's link, everything else goes to
/// `inner`.
pub struct ClientCapabilityToolExecutor {
    inner: Arc<dyn ToolExecutor>,
    link: RwLock<Option<Arc<ClientLink>>>,
    providers: Arc<ProviderRegistry>,
    timeout: Duration,
}

impl ClientCapabilityToolExecutor {
    pub fn new(inner: Arc<dyn ToolExecutor>) -> Self {
        Self {
            providers: ProviderRegistry::new(inner.clone()),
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

    fn parse_args(call: &ToolCall) -> Result<Value, ToolOutput> {
        if call.arguments.trim().is_empty() {
            return Ok(json!({}));
        }
        match serde_json::from_str(&call.arguments) {
            Ok(v @ Value::Object(_)) => Ok(v),
            Ok(_) => Err(ToolOutput::error(format!(
                "Arguments for tool '{}' must be a JSON object",
                call.name
            ))),
            Err(e) => Err(ToolOutput::error(format!(
                "Invalid JSON arguments for tool '{}': {e}",
                call.name
            ))),
        }
    }

    async fn execute_provider(
        &self,
        entry: Arc<ProviderEntry>,
        remote_name: String,
        call: &ToolCall,
        ctx: &ToolContext,
    ) -> ToolOutput {
        if !self.providers.visible(&entry, Some(&ctx.session_id)) {
            return ToolOutput::error(format!(
                "Tool '{}' is not available: provider '{}' is disconnected or not usable in this session.",
                call.name, entry.name
            ));
        }
        let arguments = match Self::parse_args(call) {
            Ok(v) => v,
            Err(o) => return o,
        };
        let routed = ToolCall {
            name: remote_name,
            ..call.clone()
        };
        match entry
            .link
            .invoke(&entry.name, &routed, arguments, ctx, self.timeout)
            .await
        {
            Ok(r) => ToolOutput {
                content: truncate_result(r.content),
                is_error: r.is_error,
                images: vec![],
                activates: vec![],
            },
            Err(e) => ToolOutput::error(format!(
                "Provider '{}' failed to run tool '{}': {e}",
                entry.name, call.name
            )),
        }
    }
}

#[async_trait]
impl ToolExecutor for ClientCapabilityToolExecutor {
    fn list_tools(&self) -> Vec<ToolSpec> {
        self.tools_in(None)
    }

    fn list_tools_for(&self, session_id: &str) -> Vec<ToolSpec> {
        self.tools_in(Some(session_id))
    }

    fn take_notices(&self) -> Vec<String> {
        self.inner.take_notices()
    }

    fn starting(&self) -> Vec<String> {
        self.inner.starting()
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
        let Some(cap) = capability_for_tool(&call.name) else {
            // Provider tools never shadow what `inner` serves.
            if let Some((entry, remote)) = self.providers.find(&call.name) {
                if !self.inner.list_tools().iter().any(|s| s.name == call.name) {
                    return Ok(self.execute_provider(entry, remote, call, ctx).await);
                }
            }
            return self.inner.execute(call, ctx).await;
        };
        let Some(link) = self.live_link().filter(|l| l.has(cap)) else {
            return Ok(ToolOutput::error(format!(
                "Tool '{}' needs the '{cap}' capability, which the connected client does not provide (or it disconnected).",
                call.name
            )));
        };
        let arguments = match Self::parse_args(call) {
            Ok(v) => v,
            Err(o) => return Ok(o),
        };
        Ok(
            match link.invoke(cap, call, arguments, ctx, self.timeout).await {
                Ok(r) => ToolOutput {
                    content: r.content,
                    is_error: r.is_error,
                    images: vec![],
                    activates: vec![],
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

    fn bind_runtime(&self, runtime: crate::runtime::WeakRuntime) {
        self.inner.bind_runtime(runtime);
    }

    fn provider_registry(&self) -> Option<Arc<ProviderRegistry>> {
        Some(self.providers.clone())
    }
}

impl ClientCapabilityToolExecutor {
    fn tools_in(&self, session_id: Option<&str>) -> Vec<ToolSpec> {
        let mut tools = match session_id {
            Some(s) => self.inner.list_tools_for(s),
            None => self.inner.list_tools(),
        };
        self.append_client_tools(&mut tools, session_id);
        tools
    }

    fn append_client_tools(&self, tools: &mut Vec<ToolSpec>, session_id: Option<&str>) {
        if let Some(link) = self.live_link() {
            // Only the browser capability provides tools today; add more here as they appear.
            let cap = capability::BROWSER;
            if link.has(cap) {
                tools.extend(specs_for(cap));
            }
        }
        // A provider tool never shadows a name that is already listed.
        let have: HashSet<String> = tools.iter().map(|t| t.name.clone()).collect();
        tools.extend(
            self.providers
                .specs_for(session_id)
                .into_iter()
                .filter(|s| !have.contains(&s.name)),
        );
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
