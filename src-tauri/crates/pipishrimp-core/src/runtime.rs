//! `SessionRuntime`: the turn loop (model call -> tool calls -> permission ->
//! execute -> feed results -> repeat), cancellation, per-session single-owner
//! lock, and sequenced event emission with a replay buffer.
//!
//! Every turn ends with exactly one terminal event: `turn_complete` (normal
//! end, or cancelled) or `error` (model failure, tool-round budget exceeded,
//! completion rejected).

use crate::completion::acceptance::AcceptanceRunDeps;
use crate::completion::{
    append_completion_ledger_entry, build_completion_repair_message, build_stall_nudge,
    detect_stall, estimate_cost_usd, evaluate_completion, parse_delivery_report,
    run_acceptance_commands, CompletionContract, CompletionLedger, CompletionLedgerEntry,
    StallSignalInput,
};
use crate::traits::*;
use futures::StreamExt;
use pipishrimp_protocol::{
    CancelReason, CompletionState, Event, EventEnvelope, PathRewrite, PermissionDecision,
    PermissionMode, RiskLevel, SessionCreateParams, TokenUsage, ToolCall, ToolRef,
};
use crate::capability::{CapabilityError, ClientLink};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// `status_update` message emitted just before `turn_complete` for a cancelled turn.
pub const TURN_CANCELLED_MESSAGE: &str = "turn cancelled";

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("session not found: {0}")]
    SessionNotFound(String),
    #[error("session {0} already has a running turn")]
    SessionBusy(String),
    #[error("storage error: {0}")]
    Store(#[from] anyhow::Error),
}

#[derive(Clone)]
pub struct RuntimeDeps {
    pub llm: Arc<dyn LlmClient>,
    pub tools: Arc<dyn ToolExecutor>,
    pub store: Arc<dyn SessionStore>,
    pub permissions: Arc<dyn PermissionGate>,
}

#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// Max model->tools rounds inside one model loop (TS `maxToolRounds`).
    pub max_tool_rounds: u32,
    /// Events kept per session for `replay`.
    pub replay_capacity: usize,
    pub broadcast_capacity: usize,
    /// Used when a turn does not specify a permission mode.
    pub default_permission_mode: PermissionMode,
    pub system_prompt: Option<String>,
    /// Per-million-token USD pricing for the completion ledger estimate.
    pub input_per_million: Option<f64>,
    pub output_per_million: Option<f64>,
    /// How long the client gets to answer one `tool.gate` request before the
    /// call is denied (fail closed).
    pub tool_gate_timeout: Duration,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            max_tool_rounds: 50,
            replay_capacity: 4096,
            broadcast_capacity: 4096,
            default_permission_mode: PermissionMode::AllowAll,
            system_prompt: None,
            input_per_million: None,
            output_per_million: None,
            tool_gate_timeout: DEFAULT_TOOL_GATE_TIMEOUT,
        }
    }
}

/// Default time a client gets to answer one `tool.gate` request.
pub const DEFAULT_TOOL_GATE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default)]
pub struct TurnOptions {
    pub model: Option<String>,
    pub permission_mode: Option<PermissionMode>,
    /// When set, the turn is verified (and possibly repaired) before it ends.
    pub completion: Option<CompletionContract>,
    /// Replaces [`RuntimeConfig::system_prompt`] for this turn.
    pub system_prompt: Option<String>,
    /// Tool allowlist: `None` = all tools, `Some([])` = no tools.
    pub allowed_tools: Option<Vec<String>>,
    /// Overrides [`RuntimeConfig::max_tool_rounds`] for this turn.
    pub max_tool_rounds: Option<u32>,
    /// LLM provider for this turn only (see `TurnOverrides::provider`).
    pub provider: Option<pipishrimp_protocol::ProviderConfig>,
    /// Path prefix rewrites applied to tool arguments before gating/execution.
    pub path_rewrites: Vec<PathRewrite>,
    /// Ask the client (`tool.gate`) before every tool call; denies and fails closed.
    pub tool_gate: bool,
}

#[derive(Debug, Clone)]
pub struct Replay {
    pub events: Vec<EventEnvelope>,
    /// True when events between `after_seq` and the oldest buffered one were
    /// dropped; the client should reload the session from the store.
    pub truncated: bool,
}

// ------------------------------------------------------------------- events

struct EventLog {
    next_seq: u64,
    buf: VecDeque<EventEnvelope>,
    cap: usize,
}

struct ActiveTurn {
    turn_id: String,
    cancel: CancellationToken,
}

struct SessionState {
    id: String,
    meta: Mutex<SessionMeta>,
    log: Mutex<EventLog>,
    active: Mutex<Option<ActiveTurn>>,
    /// Tool names granted with `allow_session`.
    grants: Mutex<HashSet<String>>,
    ledger: Mutex<CompletionLedger>,
}

#[derive(Clone)]
struct Emitter {
    state: Arc<SessionState>,
    tx: broadcast::Sender<EventEnvelope>,
    turn_id: Option<String>,
}

impl Emitter {
    fn emit(&self, event: Event) -> u64 {
        let mut log = self.state.log.lock().unwrap();
        let seq = log.next_seq;
        log.next_seq += 1;
        let env = EventEnvelope {
            session_id: self.state.id.clone(),
            turn_id: self.turn_id.clone(),
            seq,
            event,
        };
        if log.buf.len() >= log.cap {
            log.buf.pop_front();
        }
        log.buf.push_back(env.clone());
        // Sent under the lock so broadcast order equals seq order.
        let _ = self.tx.send(env);
        seq
    }
}

struct Inner {
    deps: RuntimeDeps,
    config: RuntimeConfig,
    sessions: Mutex<HashMap<String, Arc<SessionState>>>,
    tx: broadcast::Sender<EventEnvelope>,
    /// The connected client, for `tool.gate`. `None` = nobody to ask.
    client: RwLock<Option<Arc<ClientLink>>>,
}

/// Cheap to clone (shared state).
#[derive(Clone)]
pub struct SessionRuntime {
    inner: Arc<Inner>,
}

/// Clears the session's active-turn slot when the turn task ends (even on panic).
struct ActiveGuard(Arc<SessionState>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        *self.0.active.lock().unwrap() = None;
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl SessionRuntime {
    pub fn new(deps: RuntimeDeps, config: RuntimeConfig) -> Self {
        let (tx, _) = broadcast::channel(config.broadcast_capacity.max(16));
        Self {
            inner: Arc::new(Inner {
                deps,
                config,
                sessions: Mutex::new(HashMap::new()),
                tx,
                client: RwLock::new(None),
            }),
        }
    }

    /// Set (or clear) the client connection used for `tool.gate` requests.
    /// The protocol server calls this after `initialize` and when the client leaves.
    pub fn attach_client(&self, link: Option<Arc<ClientLink>>) {
        *self.inner.client.write().unwrap() = link;
    }

    /// Whether the attached client advertised `capability` (and is still connected).
    pub fn client_has(&self, capability: &str) -> bool {
        self.inner
            .client
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|l| l.has(capability))
    }

    pub fn deps(&self) -> &RuntimeDeps {
        &self.inner.deps
    }

    pub fn config(&self) -> &RuntimeConfig {
        &self.inner.config
    }

    /// All events of all sessions, in emission order.
    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.inner.tx.subscribe()
    }

    fn new_state(&self, meta: SessionMeta) -> Arc<SessionState> {
        Arc::new(SessionState {
            id: meta.id.clone(),
            meta: Mutex::new(meta),
            log: Mutex::new(EventLog {
                next_seq: 1,
                buf: VecDeque::new(),
                cap: self.inner.config.replay_capacity.max(1),
            }),
            active: Mutex::new(None),
            grants: Mutex::new(HashSet::new()),
            ledger: Mutex::new(CompletionLedger::default()),
        })
    }

    async fn ensure_state(&self, id: &str) -> Result<Arc<SessionState>, RuntimeError> {
        if let Some(s) = self.inner.sessions.lock().unwrap().get(id) {
            return Ok(s.clone());
        }
        let meta = self
            .inner
            .deps
            .store
            .get_session(id)
            .await?
            .ok_or_else(|| RuntimeError::SessionNotFound(id.to_string()))?;
        let mut map = self.inner.sessions.lock().unwrap();
        Ok(map
            .entry(id.to_string())
            .or_insert_with(|| self.new_state(meta))
            .clone())
    }

    // ------------------------------------------------------------ sessions

    pub async fn create_session(
        &self,
        params: SessionCreateParams,
    ) -> Result<SessionMeta, RuntimeError> {
        let now = now_ms();
        let meta = SessionMeta {
            id: uuid::Uuid::new_v4().to_string(),
            title: params.title,
            project_folder: params.project_folder,
            model: params.model,
            created_at: now,
            updated_at: now,
        };
        self.inner.deps.store.create_session(meta.clone()).await?;
        self.inner
            .sessions
            .lock()
            .unwrap()
            .insert(meta.id.clone(), self.new_state(meta.clone()));
        Ok(meta)
    }

    /// Returns the session meta, its stored message count and the last event
    /// seq (0 when nothing was emitted since this process started).
    pub async fn resume_session(
        &self,
        id: &str,
    ) -> Result<(SessionMeta, usize, u64), RuntimeError> {
        let state = self.ensure_state(id).await?;
        let count = self.inner.deps.store.load_messages(id).await?.len();
        let last_seq = state.log.lock().unwrap().next_seq - 1;
        let meta = state.meta.lock().unwrap().clone();
        Ok((meta, count, last_seq))
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionMeta>, RuntimeError> {
        Ok(self.inner.deps.store.list_sessions().await?)
    }

    pub fn is_busy(&self, session_id: &str) -> bool {
        self.inner
            .sessions
            .lock()
            .unwrap()
            .get(session_id)
            .map(|s| s.active.lock().unwrap().is_some())
            .unwrap_or(false)
    }

    // -------------------------------------------------------------- events

    /// Events with `seq > after_seq` still in the replay buffer.
    pub fn replay(&self, session_id: &str, after_seq: u64) -> Result<Replay, RuntimeError> {
        let state = self
            .inner
            .sessions
            .lock()
            .unwrap()
            .get(session_id)
            .cloned()
            .ok_or_else(|| RuntimeError::SessionNotFound(session_id.to_string()))?;
        let log = state.log.lock().unwrap();
        let events: Vec<_> = log
            .buf
            .iter()
            .filter(|e| e.seq > after_seq)
            .cloned()
            .collect();
        let truncated = match log.buf.front() {
            Some(first) => first.seq > after_seq + 1,
            None => false,
        };
        Ok(Replay { events, truncated })
    }

    pub fn completion_ledger(&self, session_id: &str) -> Option<CompletionLedger> {
        let state = self
            .inner
            .sessions
            .lock()
            .unwrap()
            .get(session_id)
            .cloned()?;
        let l = state.ledger.lock().unwrap().clone();
        Some(l)
    }

    // --------------------------------------------------------------- turns

    /// Start a turn. Fails with `SessionBusy` if the session already has one
    /// (single owner per session). Returns the new turn id immediately; follow
    /// progress via [`subscribe`](Self::subscribe).
    pub async fn send_turn(
        &self,
        session_id: &str,
        text: &str,
        options: TurnOptions,
    ) -> Result<String, RuntimeError> {
        let state = self.ensure_state(session_id).await?;
        let turn_id = uuid::Uuid::new_v4().to_string();
        let cancel = CancellationToken::new();
        {
            let mut active = state.active.lock().unwrap();
            if active.is_some() {
                return Err(RuntimeError::SessionBusy(session_id.to_string()));
            }
            *active = Some(ActiveTurn {
                turn_id: turn_id.clone(),
                cancel: cancel.clone(),
            });
        }
        let guard = ActiveGuard(state.clone());
        let runtime = self.clone();
        let text = text.to_string();
        let tid = turn_id.clone();
        tokio::spawn(async move {
            let _guard = guard;
            runtime.run_turn(state, tid, text, options, cancel).await;
        });
        Ok(turn_id)
    }

    /// Cancel the running turn. With `turn_id`, only if it is the active one.
    /// Returns whether a turn was signalled.
    pub fn cancel_turn(&self, session_id: &str, turn_id: Option<&str>) -> bool {
        let Some(state) = self.inner.sessions.lock().unwrap().get(session_id).cloned() else {
            return false;
        };
        let active = state.active.lock().unwrap();
        match active.as_ref() {
            Some(t) if turn_id.is_none_or(|id| id == t.turn_id) => {
                t.cancel.cancel();
                true
            }
            _ => false,
        }
    }

    pub fn cancel_all(&self) {
        let states: Vec<_> = self
            .inner
            .sessions
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for s in states {
            if let Some(t) = s.active.lock().unwrap().as_ref() {
                t.cancel.cancel();
            }
        }
    }

    pub fn respond_permission(&self, request_id: &str, decision: PermissionDecision) -> bool {
        self.inner.deps.permissions.respond(request_id, decision)
    }

    async fn run_turn(
        &self,
        state: Arc<SessionState>,
        turn_id: String,
        text: String,
        options: TurnOptions,
        cancel: CancellationToken,
    ) {
        let emitter = Emitter {
            state: state.clone(),
            tx: self.inner.tx.clone(),
            turn_id: Some(turn_id),
        };
        let specs = filter_specs(
            self.inner.deps.tools.list_tools(),
            options.allowed_tools.as_deref(),
        );
        let mut ctx = TurnCtx {
            rt: self.clone(),
            state,
            emitter: emitter.clone(),
            cancel,
            options,
            history: Vec::new(),
            specs,
            usage: TokenUsage::default(),
            tool_names: Vec::new(),
            tool_rounds: 0,
        };
        let outcome = ctx.drive(text).await;
        let usage = TokenUsage {
            input_tokens: ctx.usage.input_tokens,
            output_tokens: ctx.usage.output_tokens,
            model: ctx.usage.model.clone(),
        };
        match outcome {
            Outcome::Done => {
                emitter.emit(Event::TurnComplete {
                    token_usage: Some(usage),
                });
            }
            Outcome::Cancelled => {
                emitter.emit(Event::StatusUpdate {
                    message: TURN_CANCELLED_MESSAGE.into(),
                });
                emitter.emit(Event::TurnComplete {
                    token_usage: Some(usage),
                });
            }
            Outcome::Failed(error) => {
                emitter.emit(Event::Error { error });
            }
        }
    }
}

/// Model-visible refusal in the same JSON shape the desktop's legacy runner
/// uses for a blocked tool (`error_kind: "tool_disabled"`).
fn tool_disabled_result(tool: &str, message: &str, cause: Option<&str>) -> String {
    let q = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into());
    format!(
        "{{\"error\":true,\"error_kind\":\"tool_disabled\",\"tool\":{},\"message\":{},\"cause\":{}}}",
        q(tool),
        q(message),
        q(cause.unwrap_or(message)),
    )
}

/// Apply a turn's tool allowlist to the advertised tool specs.
fn filter_specs(specs: Vec<ToolSpec>, allowed: Option<&[String]>) -> Vec<ToolSpec> {
    match allowed {
        None => specs,
        Some(list) => specs
            .into_iter()
            .filter(|s| list.iter().any(|n| n == &s.name))
            .collect(),
    }
}

// --------------------------------------------------------------- turn driver

enum Outcome {
    Done,
    Cancelled,
    Failed(String),
}

enum LoopEnd {
    /// Final assistant text (no tool calls requested).
    Final(String),
    Cancelled,
    Failed(String),
}

struct TurnCtx {
    rt: SessionRuntime,
    state: Arc<SessionState>,
    emitter: Emitter,
    cancel: CancellationToken,
    options: TurnOptions,
    history: Vec<ChatMessage>,
    specs: Vec<ToolSpec>,
    usage: TokenUsage,
    tool_names: Vec<String>,
    tool_rounds: u32,
}

impl TurnCtx {
    fn deps(&self) -> &RuntimeDeps {
        &self.rt.inner.deps
    }

    async fn persist(&mut self, msg: ChatMessage) -> Result<(), String> {
        self.history.push(msg.clone());
        self.deps()
            .store
            .append_messages(&self.state.id, std::slice::from_ref(&msg))
            .await
            .map_err(|e| format!("failed to persist message: {e}"))
    }

    async fn drive(&mut self, text: String) -> Outcome {
        match self.deps().store.load_messages(&self.state.id).await {
            Ok(h) => self.history = h,
            Err(e) => return Outcome::Failed(format!("failed to load session: {e}")),
        }
        if let Err(e) = self.persist(ChatMessage::user(text)).await {
            return Outcome::Failed(e);
        }

        let mut repairs = 0u32;
        loop {
            let final_text = match self.model_loop().await {
                LoopEnd::Final(t) => t,
                LoopEnd::Cancelled => return Outcome::Cancelled,
                LoopEnd::Failed(e) => return Outcome::Failed(e),
            };
            let Some(contract) = self.options.completion.clone() else {
                return Outcome::Done;
            };

            self.emitter.emit(Event::CompletionUpdate {
                state: CompletionState::Verifying,
                detail: None,
            });
            let work_dir = self.state.meta.lock().unwrap().project_folder.clone();
            let acceptance = run_acceptance_commands(
                &contract.acceptance_commands,
                &AcceptanceRunDeps {
                    work_dir,
                    cancel: Some(self.cancel.clone()),
                },
            )
            .await;
            if self.cancel.is_cancelled() {
                return Outcome::Cancelled;
            }
            let eval = evaluate_completion(&contract, &final_text, &acceptance);
            if eval.pass {
                self.record_ledger("pass", repairs, vec![], &contract);
                self.emitter.emit(Event::CompletionUpdate {
                    state: CompletionState::Accepted,
                    detail: None,
                });
                return Outcome::Done;
            }

            let files_changed = parse_delivery_report(&final_text)
                .map(|r| r.files_changed)
                .unwrap_or_default();
            let stall = detect_stall(&StallSignalInput {
                tool_names: self.tool_names.clone(),
                files_changed,
                tool_rounds_used: self.tool_rounds,
                tool_rounds_max: self
                    .options
                    .max_tool_rounds
                    .unwrap_or(self.rt.inner.config.max_tool_rounds),
            });
            let mut reasons = eval.reasons.clone();
            reasons.extend(stall.reasons.iter().cloned());
            if stall.stalled {
                self.emitter.emit(Event::CompletionUpdate {
                    state: CompletionState::Stalled,
                    detail: Some(stall.reasons.join("; ")),
                });
            }

            if repairs < contract.max_repair_turns {
                repairs += 1;
                let mut shown = eval.clone();
                if stall.stalled {
                    shown.detail =
                        format!("{}\n{}", shown.detail, build_stall_nudge(&stall.reasons))
                            .trim()
                            .to_string();
                }
                let msg =
                    build_completion_repair_message(&shown, repairs, contract.max_repair_turns);
                self.emitter.emit(Event::CompletionUpdate {
                    state: CompletionState::Running,
                    detail: Some(format!(
                        "repair {repairs}/{}: {}",
                        contract.max_repair_turns,
                        eval.reasons.join("; ")
                    )),
                });
                if let Err(e) = self.persist(ChatMessage::user(msg)).await {
                    return Outcome::Failed(e);
                }
                continue;
            }

            self.record_ledger("failed", repairs, reasons.clone(), &contract);
            let err = crate::completion::CompletionRejected {
                reasons: reasons.clone(),
                command_outputs: vec![],
                stalled: stall.stalled,
            };
            self.emitter.emit(Event::CompletionUpdate {
                state: CompletionState::Rejected,
                detail: Some(reasons.join("; ")),
            });
            return Outcome::Failed(err.to_string());
        }
    }

    fn record_ledger(
        &self,
        status: &str,
        repairs: u32,
        reasons: Vec<String>,
        contract: &CompletionContract,
    ) {
        let cfg = &self.rt.inner.config;
        let entry = CompletionLedgerEntry {
            status: status.into(),
            repairs,
            reasons,
            model_trail: self.usage.model.clone().into_iter().collect(),
            input_tokens: self.usage.input_tokens,
            output_tokens: self.usage.output_tokens,
            estimated_cost_usd: estimate_cost_usd(
                self.usage.input_tokens,
                self.usage.output_tokens,
                cfg.input_per_million,
                cfg.output_per_million,
            ),
            acceptance_commands: contract
                .acceptance_commands
                .iter()
                .map(|c| c.command.clone())
                .collect(),
            timestamp: now_ms(),
        };
        let mut ledger = self.state.ledger.lock().unwrap();
        let current = std::mem::take(&mut *ledger);
        *ledger = append_completion_ledger_entry(current, entry);
    }

    /// Model call -> tools -> model call ... until the model stops requesting tools.
    async fn model_loop(&mut self) -> LoopEnd {
        let max_rounds = self
            .options
            .max_tool_rounds
            .unwrap_or(self.rt.inner.config.max_tool_rounds);
        let mut rounds_here = 0u32;
        loop {
            if rounds_here >= max_rounds {
                return LoopEnd::Failed(format!("exceeded max tool rounds ({max_rounds})"));
            }
            let model = self
                .options
                .model
                .clone()
                .or_else(|| self.state.meta.lock().unwrap().model.clone());
            let request = ChatRequest {
                model,
                system: self
                    .options
                    .system_prompt
                    .clone()
                    .or_else(|| self.rt.inner.config.system_prompt.clone()),
                messages: self.history.clone(),
                tools: self.specs.clone(),
                provider: self.options.provider.clone(),
            };
            let llm = self.deps().llm.clone();
            let stream = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return LoopEnd::Cancelled,
                r = llm.stream_chat(request) => match r {
                    Ok(s) => s,
                    Err(e) => return LoopEnd::Failed(format!("model request failed: {e}")),
                },
            };
            let mut stream = stream;

            let mut text = String::new();
            let mut calls: Vec<ToolCall> = Vec::new();
            let mut cancelled = false;
            loop {
                let item = tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => { cancelled = true; break; }
                    item = stream.next() => item,
                };
                match item {
                    None => break,
                    Some(Err(e)) => return LoopEnd::Failed(format!("model stream failed: {e}")),
                    Some(Ok(LlmChunk::Text(t))) => {
                        text.push_str(&t);
                        self.emitter.emit(Event::TextDelta { content: t });
                    }
                    Some(Ok(LlmChunk::Reasoning(t))) => {
                        self.emitter.emit(Event::ReasoningDelta { content: t });
                    }
                    Some(Ok(LlmChunk::ToolCall(c))) => {
                        // Observers see the call as it will run (after path rewrites).
                        self.emitter.emit(Event::ToolCall { tool: self.rewritten(&c) });
                        calls.push(c);
                    }
                    Some(Ok(LlmChunk::Usage(u))) => {
                        self.usage.input_tokens += u.input_tokens;
                        self.usage.output_tokens += u.output_tokens;
                        if u.model.is_some() {
                            self.usage.model = u.model;
                        }
                    }
                }
            }
            drop(stream);

            if cancelled {
                // Keep the partial text for context; announced-but-unrun calls are dropped.
                if !calls.is_empty() {
                    self.emitter.emit(Event::ToolsCancelled {
                        tools: calls
                            .iter()
                            .map(|c| ToolRef {
                                id: c.id.clone(),
                                name: c.name.clone(),
                            })
                            .collect(),
                        reason: CancelReason::UserCancel,
                    });
                }
                if !text.is_empty() {
                    let _ = self.persist(ChatMessage::assistant(text, vec![])).await;
                }
                return LoopEnd::Cancelled;
            }

            if let Err(e) = self
                .persist(ChatMessage::assistant(text.clone(), calls.clone()))
                .await
            {
                return LoopEnd::Failed(e);
            }
            if calls.is_empty() {
                return LoopEnd::Final(text);
            }
            rounds_here += 1;
            self.tool_rounds += 1;

            for (i, call) in calls.iter().enumerate() {
                self.tool_names.push(call.name.clone());
                if self.cancel.is_cancelled() {
                    return self.cancel_remaining(&calls[i..]).await;
                }
                // Path rewrites first, then the client's gate, then permissions:
                // every later check (and the engine's path_security) sees the
                // rewritten call; the stored history keeps the model's original.
                let authorized: Result<ToolCall, String> = match self.gate(self.rewritten(call)).await {
                    // A gate/permission wait that ended because of cancellation is not a denial.
                    Err(_) if self.cancel.is_cancelled() => {
                        return self.cancel_remaining(&calls[i..]).await
                    }
                    Err(msg) => Err(msg),
                    Ok(exec_call) => match self.authorize(&exec_call).await {
                        Err(_) if self.cancel.is_cancelled() => {
                            return self.cancel_remaining(&calls[i..]).await
                        }
                        Err(msg) => Err(msg),
                        Ok(()) => Ok(exec_call),
                    },
                };
                let (content, is_error) = match authorized {
                    Err(msg) => (msg, true),
                    Ok(exec_call) => {
                        if self.cancel.is_cancelled() {
                            return self.cancel_remaining(&calls[i..]).await;
                        }
                        let tctx = ToolContext {
                            session_id: self.state.id.clone(),
                            turn_id: self.emitter.turn_id.clone().unwrap_or_default(),
                            work_dir: self.state.meta.lock().unwrap().project_folder.clone(),
                            cancel: self.cancel.clone(),
                        };
                        let tools = self.deps().tools.clone();
                        let out = tokio::select! {
                            biased;
                            _ = self.cancel.cancelled() => None,
                            r = tools.execute(&exec_call, &tctx) => Some(r),
                        };
                        match out {
                            None => return self.cancel_remaining(&calls[i..]).await,
                            Some(Ok(o)) => (o.content, o.is_error),
                            Some(Err(e)) => (format!("tool execution failed: {e}"), true),
                        }
                    }
                };
                self.emitter.emit(Event::ToolResult {
                    id: call.id.clone(),
                    content: content.clone(),
                    is_error,
                });
                if let Err(e) = self
                    .persist(ChatMessage::tool_result(&call.id, content, is_error))
                    .await
                {
                    return LoopEnd::Failed(e);
                }
            }
        }
    }

    /// Emit `tools_cancelled` and write synthetic results so the stored
    /// history stays valid (every tool call answered).
    async fn cancel_remaining(&mut self, remaining: &[ToolCall]) -> LoopEnd {
        self.emitter.emit(Event::ToolsCancelled {
            tools: remaining
                .iter()
                .map(|c| ToolRef {
                    id: c.id.clone(),
                    name: c.name.clone(),
                })
                .collect(),
            reason: CancelReason::UserCancel,
        });
        for c in remaining {
            let _ = self
                .persist(ChatMessage::tool_result(&c.id, "Cancelled by user.", true))
                .await;
        }
        LoopEnd::Cancelled
    }

    /// The call with this turn's `pathRewrites` applied (a clone when none apply).
    fn rewritten(&self, call: &ToolCall) -> ToolCall {
        match crate::pathrewrite::rewrite_arguments_str(&call.arguments, &self.options.path_rewrites) {
            Some(arguments) => ToolCall { arguments, ..call.clone() },
            None => call.clone(),
        }
    }

    /// Ask the client whether `call` may run now (`tool.gate`). Returns the call
    /// to execute (the client may return replacement arguments) or the
    /// model-visible denial. FAIL CLOSED: no client, no `tool_gate` capability,
    /// disconnect, timeout, RPC error or a malformed answer all deny.
    async fn gate(&self, call: ToolCall) -> Result<ToolCall, String> {
        if !self.options.tool_gate {
            return Ok(call);
        }
        let link = self.rt.inner.client.read().unwrap().clone();
        let Some(link) = link.filter(|l| l.has(pipishrimp_protocol::capability::TOOL_GATE)) else {
            return Err(tool_disabled_result(
                &call.name,
                "Tool execution gate is unavailable (the client does not provide `tool_gate`); the call was refused.",
                None,
            ));
        };
        let arguments = serde_json::from_str(&call.arguments)
            .unwrap_or_else(|_| serde_json::Value::String(call.arguments.clone()));
        let tctx = ToolContext {
            session_id: self.state.id.clone(),
            turn_id: self.emitter.turn_id.clone().unwrap_or_default(),
            work_dir: None,
            cancel: self.cancel.clone(),
        };
        let timeout = self.rt.inner.config.tool_gate_timeout;
        match link.tool_gate(&call, arguments, &tctx, timeout).await {
            Ok(r) if r.allow => match r.arguments {
                Some(v @ serde_json::Value::Object(_)) => {
                    Ok(ToolCall { arguments: v.to_string(), ..call })
                }
                _ => Ok(call),
            },
            Ok(r) => {
                let reason = r
                    .reason
                    .unwrap_or_else(|| format!("Tool \"{}\" is blocked.", call.name));
                Err(tool_disabled_result(&call.name, &reason, r.cause.as_deref()))
            }
            Err(CapabilityError::Cancelled) => Err("Cancelled by user.".to_string()),
            Err(e) => Err(tool_disabled_result(
                &call.name,
                &format!("Tool execution gate failed ({e}); the call was refused."),
                None,
            )),
        }
    }

    /// Permission check. `Err` carries the message fed back to the model.
    async fn authorize(&mut self, call: &ToolCall) -> Result<(), String> {
        // The model may hallucinate a tool outside this turn's allowlist.
        if let Some(allowed) = &self.options.allowed_tools {
            if !allowed.iter().any(|n| n == &call.name) {
                return Err(format!(
                    "Tool '{}' is disabled for this run. Allowed tools: {}",
                    call.name,
                    if allowed.is_empty() { "(none)".to_string() } else { allowed.join(", ") }
                ));
            }
        }
        let (read_only, risk) = self
            .specs
            .iter()
            .find(|s| s.name == call.name)
            .map(|s| (s.read_only, s.risk))
            .unwrap_or((false, RiskLevel::High));
        let mode = self
            .options
            .permission_mode
            .unwrap_or(self.rt.inner.config.default_permission_mode);
        // `deny` refuses every call: no read-only shortcut, no session grants.
        if mode == PermissionMode::Deny {
            return Err(format!(
                "Permission denied: the user or policy refused to run tool '{}'.",
                call.name
            ));
        }
        if self.state.grants.lock().unwrap().contains(&call.name) {
            return Ok(());
        }
        if read_only && risk == RiskLevel::Low {
            return Ok(());
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let emitter = self.emitter.clone();
        let announced_call = call.clone();
        let rid = request_id.clone();
        let announce: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            emitter.emit(Event::PermissionRequest {
                request_id: rid.clone(),
                tool: announced_call.clone(),
                risk,
                suggested_scope: Some(announced_call.name.clone()),
            });
        });
        let query = PermissionQuery {
            session_id: self.state.id.clone(),
            request_id,
            tool: call.clone(),
            read_only,
            risk,
            mode,
            announce,
        };
        let gate = self.deps().permissions.clone();
        match gate.decide(&query, &self.cancel).await {
            PermissionDecision::AllowOnce => Ok(()),
            PermissionDecision::AllowSession => {
                self.state.grants.lock().unwrap().insert(call.name.clone());
                Ok(())
            }
            PermissionDecision::Deny => Err(format!(
                "Permission denied: the user or policy refused to run tool '{}'.",
                call.name
            )),
        }
    }
}
