//! `SessionRuntime`: the turn loop (model call -> tool calls -> permission ->
//! execute -> feed results -> repeat), cancellation, per-session single-owner
//! lock, and sequenced event emission with a replay buffer.
//!
//! Every turn ends with exactly one terminal event: `turn_complete` (normal
//! end, or cancelled) or `error` (model failure, tool-round budget exceeded,
//! completion rejected).

use crate::capability::{CapabilityError, ClientLink};
use crate::compaction::{
    self, compact_context, CompactError, CompactParams, CompactionConfig, CompactionMarker,
    SessionContext,
};
use crate::completion::acceptance::{baseline_note, AcceptanceRunDeps};
use crate::completion::{
    append_completion_ledger_entry, build_completion_repair_message, build_stall_nudge,
    detect_stall, estimate_cost_usd, evaluate_completion, parse_delivery_report,
    run_acceptance_commands, CompletionContract, CompletionLedger, CompletionLedgerEntry,
    StallSignalInput,
};
use crate::orchestrator::{self, Orchestrator, OrchestratorToolExecutor};
use crate::traits::*;
use futures::StreamExt;
use pipishrimp_protocol::{
    CancelReason, CompletionState, Event, EventEnvelope, OrchestratorConfig, PathRewrite,
    PermissionDecision, PermissionMode, RiskLevel, SessionCreateParams, TokenUsage, ToolCall,
    ToolRef,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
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
    #[error("session {0} is running in another pipishrimp process (a chat, the desktop app or a run); wait for it or use another session")]
    SessionInUse(String),
    #[error("storage error: {0}")]
    Store(#[from] anyhow::Error),
    #[error("compaction failed: {0}")]
    Compaction(String),
    #[error("invalid options: {0}")]
    InvalidOptions(String),
    #[error("session limit reached ({0} live sessions)")]
    SessionLimit(u32),
    #[error("session {0} has orchestrator workers still running; wait for them (or stop them) and try again")]
    WorkersRunning(String),
    #[error("session {0} was deleted by another process; use /new")]
    SessionDeleted(String),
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
    /// Context window (tokens) for every model; `None` = per-model table.
    pub context_window: Option<u64>,
    pub compaction: CompactionConfig,
    /// Orchestrator: automatic continuation turns allowed per user turn (loop guard).
    pub orchestrator_max_auto_continuations: u32,
    /// Orchestrator: delay batching near-simultaneous worker finishes into one continuation.
    pub orchestrator_continue_debounce: Duration,
    /// Append the environment block and working rules ([`crate::envinfo`]) to the system
    /// prompt. Off by default (embedders and tests get exactly their own prompt); the CLI core
    /// turns it on. `PIPISHRIMP_NO_ENV_PROMPT=1` turns it off again.
    pub environment_prompt: bool,
    /// Where file checkpoints for `session.undo` are kept; `None` keeps none.
    pub checkpoint_dir: Option<std::path::PathBuf>,
    /// Where per-session turn locks live (one process runs a session's turn at a time);
    /// `None`: no cross-process lock.
    pub lock_dir: Option<std::path::PathBuf>,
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
            context_window: None,
            compaction: CompactionConfig::default(),
            orchestrator_max_auto_continuations: orchestrator::DEFAULT_MAX_AUTO_CONTINUATIONS,
            orchestrator_continue_debounce: orchestrator::DEFAULT_CONTINUE_DEBOUNCE,
            environment_prompt: false,
            checkpoint_dir: None,
            lock_dir: None,
        }
    }
}

/// Default time a client gets to answer one `tool.gate` request.
pub const DEFAULT_TOOL_GATE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a cancelled `write_file` / `edit_file` gets to finish its blocking write
/// before the turn gives up on it (leaving its checkpoint entry intact).
const WRITE_CANCEL_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Default)]
pub struct TurnOptions {
    pub model: Option<String>,
    pub permission_mode: Option<PermissionMode>,
    /// When set, the turn is verified (and possibly repaired) before it ends.
    pub completion: Option<CompletionContract>,
    /// Replaces [`RuntimeConfig::system_prompt`] for this turn.
    pub system_prompt: Option<String>,
    /// Appended (blank line) to the effective system prompt of the main agent; workers never get it.
    pub system_prompt_suffix: Option<String>,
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
    /// Context window (tokens) for this turn's compaction threshold.
    pub context_window: Option<u64>,
    /// Thinking effort for this turn (see `TurnOverrides::effort`); `None` = env/model default.
    pub effort: Option<String>,
    /// Orchestrator mode for this turn (`enabled: true` turns `spawn_agent` & co. on).
    pub orchestrator: Option<OrchestratorConfig>,
    /// Internal: an automatic continuation turn that delivers queued worker results
    /// (no user text). Clients leave this `false`.
    pub continuation: bool,
    /// Images sent with the user's message (`turn.send` `images`).
    pub images: Vec<pipishrimp_protocol::ToolImage>,
    /// Nobody can answer questions during this turn (`TurnOverrides.unattended`):
    /// the prompt says so and one nudge replaces a final question.
    pub unattended: bool,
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
    /// The turn is ending: `turn.inject` no longer accepts messages for it.
    closed: bool,
    /// A manual compaction holds the slot: cancelling it leaves the workers alone.
    compaction: bool,
    /// The user asked to stop it (not a connection or the process ending).
    user_cancelled: bool,
}

struct SessionState {
    id: String,
    meta: Mutex<SessionMeta>,
    log: Mutex<EventLog>,
    active: Mutex<Option<ActiveTurn>>,
    /// Messages for the running turn (`turn.inject`), taken at its next step.
    inbox: Mutex<Vec<String>>,
    /// Tool results below this raw index are masked in requests; kept across turns so the
    /// masked prefix (and the prompt cache) stays the same from one turn to the next.
    mask_upto: Mutex<usize>,
    /// Tool names and grant groups granted with `allow_session`.
    grants: Mutex<HashSet<String>>,
    /// `ToolSpec::deferred` keys that are on: those tools are offered from now on.
    tools_on: Mutex<HashSet<String>>,
    /// The environment block for the system prompt, per project folder: built once so the
    /// prompt (and its cache) stays the same while the agent switches branches or adds files.
    #[allow(clippy::type_complexity)] // (folder, can write) -> block
    env_block: Mutex<Option<((Option<String>, bool), String)>>,
    ledger: Mutex<CompletionLedger>,
    /// Token usage of the most recent turn (also set when it failed).
    last_usage: Mutex<TokenUsage>,
    /// Created by this runtime and no turn started yet: if another process removed the empty
    /// row meanwhile, the next turn stores it again.
    unwritten: AtomicBool,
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
    hub: Arc<Orchestrator>,
    /// Sessions created by plugin connections (all others are the primary client's).
    owners: Arc<crate::scope::SessionOwners>,
    /// File checkpoints for `session.undo` (`None`: not kept).
    checkpoints: Option<crate::checkpoint::Checkpoints>,
}

/// Non-owning handle (the orchestrator hub lives inside the runtime).
#[derive(Clone)]
pub struct WeakRuntime(std::sync::Weak<Inner>);

impl WeakRuntime {
    pub fn upgrade(&self) -> Option<SessionRuntime> {
        self.0.upgrade().map(|inner| SessionRuntime { inner })
    }
}

/// Cheap to clone (shared state).
#[derive(Clone)]
pub struct SessionRuntime {
    inner: Arc<Inner>,
}

/// Clears the session's active-turn slot when the turn task ends (even on panic).
/// Frees the turn slot (and the cross-process turn lock it holds) when dropped.
struct ActiveGuard(Arc<SessionState>, Option<crate::session_lock::TurnLock>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        // The lock goes first: whoever sees the session idle must be able to take it.
        self.1.take();
        *self.0.active.lock().unwrap() = None;
    }
}

/// Claim the session's turn slot for a non-turn operation (delete, undo) so a
/// same-process `send_turn` fails with `SessionBusy` instead of hitting the cross-process lock.
fn claim_slot(state: &Arc<SessionState>, session_id: &str) -> Result<ActiveGuard, RuntimeError> {
    let mut active = state.active.lock().unwrap();
    if active.is_some() {
        return Err(RuntimeError::SessionBusy(session_id.to_string()));
    }
    *active = Some(ActiveTurn {
        turn_id: String::new(),
        cancel: CancellationToken::new(),
        // Not a turn: nothing to inject into.
        closed: true,
        compaction: false,
        user_cancelled: false,
    });
    drop(active);
    Ok(ActiveGuard(state.clone(), None))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl SessionRuntime {
    pub fn new(mut deps: RuntimeDeps, config: RuntimeConfig) -> Self {
        let (tx, _) = broadcast::channel(config.broadcast_capacity.max(16));
        let hub = Orchestrator::new(
            config.orchestrator_max_auto_continuations,
            config.orchestrator_continue_debounce,
        );
        deps.tools = Arc::new(OrchestratorToolExecutor::new(deps.tools, hub.clone()));
        let owners = Arc::new(crate::scope::SessionOwners::default());
        if let Some(reg) = deps.tools.provider_registry() {
            reg.bind_owners(owners.clone());
        }
        let rt = Self {
            inner: Arc::new(Inner {
                deps,
                sessions: Mutex::new(HashMap::new()),
                tx,
                client: RwLock::new(None),
                hub: hub.clone(),
                owners,
                checkpoints: config
                    .checkpoint_dir
                    .clone()
                    .map(crate::checkpoint::Checkpoints::open),
                config,
            }),
        };
        hub.bind(rt.downgrade());
        rt.inner.deps.tools.bind_runtime(rt.downgrade());
        rt
    }

    pub fn downgrade(&self) -> WeakRuntime {
        WeakRuntime(Arc::downgrade(&self.inner))
    }

    /// Price table for orchestrator cost accounting (unknown models cost `None`).
    pub fn with_pricing(self, pricing: Arc<dyn orchestrator::PricingProvider>) -> Self {
        self.inner.hub.set_pricing(pricing);
        self
    }

    /// Workers spawned by an orchestrator session (`agent.list`).
    pub fn agents(&self, session_id: &str) -> Vec<pipishrimp_protocol::AgentSummary> {
        self.inner.hub.list(session_id)
    }

    /// Orchestrator mode was switched off: no more automatic turns for worker results.
    pub fn stop_auto_continue(&self) {
        self.inner.hub.stop_auto_continue();
    }

    /// Cancel one worker (`agent.cancel`). False when unknown or already finished.
    pub fn cancel_agent(&self, agent_id: &str) -> bool {
        self.inner.hub.cancel_agent(agent_id, None)
    }

    /// Emit an event under `session_id` (replay buffer + broadcast).
    pub(crate) fn emit_to(&self, session_id: &str, turn_id: Option<String>, event: Event) {
        let state = self.inner.sessions.lock().unwrap().get(session_id).cloned();
        if let Some(state) = state {
            Emitter {
                state,
                tx: self.inner.tx.clone(),
                turn_id,
            }
            .emit(event);
        }
    }

    pub(crate) fn last_turn_usage(&self, session_id: &str) -> TokenUsage {
        self.inner
            .sessions
            .lock()
            .unwrap()
            .get(session_id)
            .map(|s| s.last_usage.lock().unwrap().clone())
            .unwrap_or_default()
    }

    /// Create a worker session. The parent link is persisted through the
    /// `SessionStore` (the SQLite store encodes it in the title, see its docs).
    pub(crate) async fn create_child_session(
        &self,
        parent: &str,
        title: String,
        project_folder: Option<String>,
        model: Option<String>,
    ) -> Result<SessionMeta, RuntimeError> {
        let now = now_ms();
        let meta = SessionMeta {
            id: uuid::Uuid::new_v4().to_string(),
            title: Some(title),
            project_folder,
            model,
            created_at: now,
            updated_at: now,
            parent_session_id: Some(parent.to_string()),
        };
        self.inner.deps.store.create_session(meta.clone()).await?;
        self.inner
            .sessions
            .lock()
            .unwrap()
            .insert(meta.id.clone(), self.new_state(meta.clone()));
        // Workers belong to whoever owns the orchestrator session.
        self.inner.owners.inherit(&meta.id, parent);
        Ok(meta)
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
            inbox: Mutex::new(Vec::new()),
            mask_upto: Mutex::new(0),
            grants: Mutex::new(HashSet::new()),
            tools_on: Mutex::new(HashSet::new()),
            env_block: Mutex::new(None),
            ledger: Mutex::new(CompletionLedger::default()),
            last_usage: Mutex::new(TokenUsage::default()),
            unwritten: AtomicBool::new(false),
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
        self.create_session_inner(params, None).await
    }

    /// Create a session owned by a plugin connection (`session.create` over a
    /// plugin role). Fails with `SessionLimit` when `max_sessions` live
    /// sessions of `conn` already exist.
    pub async fn create_session_for_plugin(
        &self,
        params: SessionCreateParams,
        plugin: &str,
        conn: u64,
        max_sessions: u32,
    ) -> Result<SessionMeta, RuntimeError> {
        self.create_session_inner(params, Some((plugin, conn, max_sessions)))
            .await
    }

    async fn create_session_inner(
        &self,
        params: SessionCreateParams,
        owner: Option<(&str, u64, u32)>,
    ) -> Result<SessionMeta, RuntimeError> {
        let now = now_ms();
        let meta = SessionMeta {
            id: uuid::Uuid::new_v4().to_string(),
            title: params.title,
            project_folder: params.project_folder,
            model: params.model,
            created_at: now,
            updated_at: now,
            parent_session_id: None,
        };
        // Reserve the slot first so concurrent creates cannot exceed the cap.
        if let Some((plugin, conn, max)) = owner {
            self.inner
                .owners
                .register(&meta.id, plugin, conn, max)
                .map_err(|_| RuntimeError::SessionLimit(max))?;
        }
        if let Err(e) = self.inner.deps.store.create_session(meta.clone()).await {
            self.inner.owners.forget(&meta.id);
            return Err(e.into());
        }
        let state = self.new_state(meta.clone());
        state.unwritten.store(true, Ordering::SeqCst);
        self.inner
            .sessions
            .lock()
            .unwrap()
            .insert(meta.id.clone(), state);
        Ok(meta)
    }

    /// Session ownership registry (plugin-created sessions).
    pub fn owners(&self) -> &Arc<crate::scope::SessionOwners> {
        &self.inner.owners
    }

    /// Summary of `meta` with the plugin tags (`createdBy`, `detached`).
    pub fn summarize(&self, meta: SessionMeta) -> pipishrimp_protocol::SessionSummary {
        let tag = self.inner.owners.tag(&meta.id);
        let mut s: pipishrimp_protocol::SessionSummary = meta.into();
        if let Some((plugin, detached)) = tag {
            s.created_by = Some(plugin);
            s.detached = detached;
        }
        s
    }

    /// Re-adopt a detached session of `plugin` for `conn`. `Ok(false)` when it
    /// is not a detached session of that plugin.
    pub fn adopt_session(
        &self,
        session_id: &str,
        plugin: &str,
        conn: u64,
        max_sessions: u32,
    ) -> Result<bool, RuntimeError> {
        self.inner
            .owners
            .adopt(session_id, plugin, conn, max_sessions)
            .map_err(|_| RuntimeError::SessionLimit(max_sessions))
    }

    /// Number of sessions driven by `conn` that currently run a turn.
    pub fn running_turns_of(&self, conn: u64) -> usize {
        self.inner
            .owners
            .sessions_of(conn)
            .iter()
            .filter(|s| self.is_busy(s))
            .count()
    }

    /// A plugin connection ended: cancel the turns of its sessions (and their
    /// workers) and mark the sessions detached. They stay resumable by the same
    /// plugin.
    pub fn detach_connection(&self, conn: u64) {
        for sid in self.inner.owners.detach_conn(conn) {
            self.abort_turn(&sid, None);
            // Also when what was cancelled is a compaction, which spares the workers.
            self.inner.hub.cancel_session(&sid, true);
        }
    }

    /// Attach an additional named tool provider reachable over `link`
    /// (global tools). Returns a handle that detaches on drop. The tools show
    /// up as `<name>__<tool>`; see [`crate::capability::ProviderRegistry::attach`].
    pub fn attach_provider(
        &self,
        name: &str,
        link: Arc<ClientLink>,
        specs: &[pipishrimp_protocol::ProviderToolSpec],
    ) -> Result<crate::capability::ProviderHandle, crate::capability::ProviderError> {
        self.attach_provider_with(name, link, specs, Default::default())
    }

    /// [`attach_provider`](Self::attach_provider) with options (session scoping).
    pub fn attach_provider_with(
        &self,
        name: &str,
        link: Arc<ClientLink>,
        specs: &[pipishrimp_protocol::ProviderToolSpec],
        options: crate::capability::ProviderOptions,
    ) -> Result<crate::capability::ProviderHandle, crate::capability::ProviderError> {
        self.inner
            .deps
            .tools
            .provider_registry()
            .ok_or(crate::capability::ProviderError::Unsupported)?
            .attach(name, link, specs, options)
    }

    /// Returns the session meta, its stored message count and the last event
    /// seq (0 when nothing was emitted since this process started).
    pub async fn resume_session(
        &self,
        id: &str,
    ) -> Result<(SessionMeta, usize, u64), RuntimeError> {
        let state = self.ensure_state(id).await?;
        let count =
            compaction::visible_messages(self.inner.deps.store.load_messages(id).await?).len();
        let last_seq = state.log.lock().unwrap().next_seq - 1;
        let meta = state.meta.lock().unwrap().clone();
        Ok((meta, count, last_seq))
    }

    /// The whole stored conversation of a session, oldest first, without compaction markers.
    pub async fn history(&self, id: &str) -> Result<Vec<ChatMessage>, RuntimeError> {
        self.ensure_state(id).await?;
        Ok(compaction::visible_messages(
            self.inner.deps.store.load_messages(id).await?,
        ))
    }

    /// The last `n` user/assistant messages with text, oldest first, each cut to `max_chars`.
    pub async fn recent_messages(
        &self,
        id: &str,
        n: usize,
        max_chars: usize,
    ) -> Result<Vec<(Role, String)>, RuntimeError> {
        let all = compaction::visible_messages(self.inner.deps.store.load_messages(id).await?);
        let mut out: Vec<(Role, String)> = all
            .into_iter()
            .rev()
            .filter(|m| {
                matches!(m.role, Role::User | Role::Assistant) && !m.content.trim().is_empty()
            })
            .take(n)
            .map(|m| {
                let mut text: String = m.content.trim().chars().take(max_chars).collect();
                if m.content.trim().chars().count() > max_chars {
                    text.push('…');
                }
                (m.role, text)
            })
            .collect();
        out.reverse();
        Ok(out)
    }

    /// Rename a session (the title is trimmed and must not be empty).
    pub async fn rename_session(&self, id: &str, title: &str) -> Result<(), RuntimeError> {
        let title = title.trim();
        if title.is_empty() {
            return Err(RuntimeError::InvalidOptions(
                "title must not be empty".into(),
            ));
        }
        let state = self.ensure_state(id).await?;
        self.inner.deps.store.rename_session(id, title).await?;
        state.meta.lock().unwrap().title = Some(title.to_string());
        Ok(())
    }

    /// Take the cross-process session lock without waiting. Fails with `SessionInUse` when
    /// another process holds it; lock-folder errors are ignored (same as `send_turn`).
    fn try_session_lock(
        &self,
        session_id: &str,
    ) -> Result<Option<crate::session_lock::TurnLock>, RuntimeError> {
        let Some(dir) = &self.inner.config.lock_dir else {
            return Ok(None);
        };
        match crate::session_lock::try_lock(dir, session_id) {
            Ok(Some(lock)) => Ok(Some(lock)),
            Ok(None) => Err(RuntimeError::SessionInUse(session_id.to_string())),
            Err(_) => Ok(None),
        }
    }

    /// Delete a session, its messages and its orchestrator worker sessions for good.
    /// `SessionBusy` while a turn of the session (or one of its workers) is running;
    /// `WorkersRunning` while an orchestrator worker is running or queued;
    /// `SessionInUse` when another process holds the session lock.
    pub async fn delete_session(&self, id: &str) -> Result<(), RuntimeError> {
        self.delete_session_inner(id, false).await.map(|_| ())
    }

    /// [`delete_session`](Self::delete_session), but only for a session without stored
    /// messages. `Ok(false)`: it has some and was left alone.
    pub async fn delete_session_if_empty(&self, id: &str) -> Result<bool, RuntimeError> {
        self.delete_session_inner(id, true).await
    }

    async fn delete_session_inner(
        &self,
        id: &str,
        only_if_empty: bool,
    ) -> Result<bool, RuntimeError> {
        let state = self.ensure_state(id).await?;
        let _guard = claim_slot(&state, id)?;
        // External-agent and queued workers never hold a turn slot on their child session.
        if self
            .inner
            .hub
            .list(id)
            .iter()
            .any(|a| a.status == pipishrimp_protocol::AgentStatus::Running)
        {
            return Err(RuntimeError::WorkersRunning(id.to_string()));
        }
        // Hold the lock until deletion finishes so another process cannot write to gone rows.
        // The `.lock` file itself is kept (see session_lock::try_lock).
        let _lock = self.try_session_lock(id)?;
        let store = &self.inner.deps.store;
        // Read under the lock: another process may have used the session since the caller saw it.
        if only_if_empty && !store.load_messages(id).await?.is_empty() {
            return Ok(false);
        }
        let workers: Vec<String> = store
            .list_sessions()
            .await?
            .into_iter()
            .filter(|s| s.parent_session_id.as_deref() == Some(id) && s.id != id)
            .map(|s| s.id)
            .collect();
        let mut worker_guards = Vec::with_capacity(workers.len());
        let mut worker_locks = Vec::with_capacity(workers.len());
        for w in &workers {
            let ws = match self.ensure_state(w).await {
                Ok(s) => Some(s),
                Err(RuntimeError::SessionNotFound(_)) => None,
                Err(e) => return Err(e),
            };
            if let Some(ws) = ws {
                worker_guards.push(claim_slot(&ws, w)?);
            }
            worker_locks.push(self.try_session_lock(w)?);
        }
        for w in &workers {
            store.delete_session(w).await?;
            self.inner.sessions.lock().unwrap().remove(w);
            self.inner.owners.forget(w);
        }
        store.delete_session(id).await?;
        self.inner.sessions.lock().unwrap().remove(id);
        self.inner.owners.forget(id);
        if let Some(cp) = &self.inner.checkpoints {
            cp.forget(id);
        }
        Ok(true)
    }

    /// Put back the files the session's most recent file-changing turn wrote with write_file or
    /// edit_file. `Ok(None)` when there is nothing to undo; refused while a turn runs, or while
    /// one of the session's workers does (their edits are checkpointed under this session, so the
    /// newest checkpoint may be a running worker's).
    pub async fn undo_last_turn(
        &self,
        session_id: &str,
    ) -> Result<Option<crate::checkpoint::Undone>, RuntimeError> {
        let state = self.ensure_state(session_id).await?;
        let guard = claim_slot(&state, session_id)?;
        let res = self.undo_last_turn_inner(session_id).await;
        // Free the slot before resuming any worker continuation that waited on it.
        drop(guard);
        if !matches!(res, Err(RuntimeError::SessionInUse(_))) {
            self.inner.hub.maybe_continue(session_id).await;
        }
        res
    }

    async fn undo_last_turn_inner(
        &self,
        session_id: &str,
    ) -> Result<Option<crate::checkpoint::Undone>, RuntimeError> {
        // A worker counts until its own turn has ended: one marked cancelled or timed out may
        // still be writing for a moment.
        let workers_busy = self.inner.hub.list(session_id).iter().any(|a| {
            a.status == pipishrimp_protocol::AgentStatus::Running
                || self
                    .inner
                    .sessions
                    .lock()
                    .unwrap()
                    .get(&a.session_id)
                    .is_some_and(|w| w.active.lock().unwrap().is_some())
        });
        if workers_busy {
            return Err(RuntimeError::WorkersRunning(session_id.to_string()));
        }
        let _lock = self.try_session_lock(session_id)?;
        let Some(u) = self
            .inner
            .checkpoints
            .as_ref()
            .and_then(|cp| cp.undo_last(session_id))
        else {
            return Ok(None);
        };
        // The conversation still shows the undone edits: tell the model in the session itself
        // (kept across restarts), as a note before the user's next message.
        if !u.restored.is_empty() || !u.removed.is_empty() {
            let names = |v: &[std::path::PathBuf]| {
                v.iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let mut parts = Vec::new();
            if !u.restored.is_empty() {
                parts.push(format!("restored {}", names(&u.restored)));
            }
            if !u.removed.is_empty() {
                parts.push(format!(
                    "deleted {} (created by that turn)",
                    names(&u.removed)
                ));
            }
            let note = format!(
                "{} of an earlier turn: {}. Those edits no longer exist in the files.",
                compaction::UNDO_NOTE_PREFIX,
                parts.join("; ")
            );
            self.inner
                .deps
                .store
                .append_messages(session_id, &[ChatMessage::user(note)])
                .await?;
        }
        Ok(Some(u))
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
    ///
    /// Boxed (not `async fn`) because a finished turn may start a continuation
    /// turn, which would make the future type recursive.
    pub fn send_turn<'a>(
        &'a self,
        session_id: &'a str,
        text: &'a str,
        options: TurnOptions,
    ) -> futures::future::BoxFuture<'a, Result<String, RuntimeError>> {
        Box::pin(self.send_turn_inner(session_id, text, options))
    }

    async fn send_turn_inner(
        &self,
        session_id: &str,
        text: &str,
        options: TurnOptions,
    ) -> Result<String, RuntimeError> {
        if let Some(cfg) = options.orchestrator.as_ref().filter(|c| c.enabled) {
            cfg.validate().map_err(RuntimeError::InvalidOptions)?;
        }
        let state = self.ensure_state(session_id).await?;
        let turn_id = uuid::Uuid::new_v4().to_string();
        let cancel = CancellationToken::new();
        // A client that sends the next message the moment it sees `turn_complete` comes before
        // the ended turn has let go of the slot: wait for that instead of refusing.
        for _ in 0..200 {
            let ending = {
                let active = state.active.lock().unwrap();
                active
                    .as_ref()
                    .is_some_and(|t| t.closed && !t.turn_id.is_empty())
            };
            if !ending {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        {
            // Deleted while we waited: the state in hand belongs to no session any more.
            let sessions = self.inner.sessions.lock().unwrap();
            if !sessions
                .get(session_id)
                .is_some_and(|cur| Arc::ptr_eq(cur, &state))
            {
                return Err(RuntimeError::SessionNotFound(session_id.to_string()));
            }
            let mut active = state.active.lock().unwrap();
            if active.is_some() {
                return Err(RuntimeError::SessionBusy(session_id.to_string()));
            }
            *active = Some(ActiveTurn {
                turn_id: turn_id.clone(),
                cancel: cancel.clone(),
                closed: false,
                compaction: false,
                user_cancelled: false,
            });
        }
        // One process at a time per session.
        let lock = match &self.inner.config.lock_dir {
            Some(dir) => {
                // A few tries: a child process being started elsewhere in this process holds a
                // copy of the lock file for a moment between its fork and its exec.
                let mut got = None;
                let mut held = false;
                for attempt in 0..10 {
                    match crate::session_lock::try_lock(dir, session_id) {
                        Ok(Some(l)) => {
                            got = Some(l);
                            held = false;
                            break;
                        }
                        Ok(None) => held = true,
                        Err(_) => {
                            held = false;
                            break;
                        }
                    }
                    if attempt < 9 {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                }
                if held {
                    *state.active.lock().unwrap() = None;
                    return Err(RuntimeError::SessionInUse(session_id.to_string()));
                }
                got
            }
            None => None,
        };
        let guard = ActiveGuard(state.clone(), lock);
        // Checked under the lock: another process may have deleted the session while it was idle.
        let store = &self.inner.deps.store;
        if store.get_session(session_id).await?.is_none() {
            if !state.unwritten.load(Ordering::SeqCst) {
                self.inner.sessions.lock().unwrap().remove(session_id);
                return Err(RuntimeError::SessionDeleted(session_id.to_string()));
            }
            let meta = state.meta.lock().unwrap().clone();
            store.create_session(meta).await?;
        }
        state.unwritten.store(false, Ordering::SeqCst);
        let runtime = self.clone();
        let text = text.to_string();
        let tid = turn_id.clone();
        let sid = session_id.to_string();
        tokio::spawn(async move {
            runtime.run_turn(state, tid, text, options, cancel).await;
            // Free the turn slot first so a continuation turn can start.
            drop(guard);
            runtime.inner.hub.maybe_continue(&sid).await;
        });
        Ok(turn_id)
    }

    /// Manual compaction (`session.compact`). Holds the session's turn slot
    /// while it runs, so it fails with `SessionBusy` during a turn and no turn
    /// can start meanwhile.
    pub async fn compact_session(
        &self,
        session_id: &str,
        instructions: Option<String>,
    ) -> Result<CompactOutcome, RuntimeError> {
        self.compact_session_with_model(session_id, instructions, None)
            .await
    }

    /// [`compact_session`](Self::compact_session) with the model in use; `None` = the one the
    /// session was created with.
    pub async fn compact_session_with_model(
        &self,
        session_id: &str,
        instructions: Option<String>,
        model: Option<String>,
    ) -> Result<CompactOutcome, RuntimeError> {
        let state = self.ensure_state(session_id).await?;
        let cancel = CancellationToken::new();
        {
            let mut active = state.active.lock().unwrap();
            if active.is_some() {
                return Err(RuntimeError::SessionBusy(session_id.to_string()));
            }
            *active = Some(ActiveTurn {
                turn_id: String::new(),
                cancel: cancel.clone(),
                // A compaction is not a turn: nothing to inject into.
                closed: true,
                compaction: true,
                user_cancelled: false,
            });
        }
        let lock = match self.try_session_lock(session_id) {
            Ok(l) => l,
            Err(e) => {
                *state.active.lock().unwrap() = None;
                return Err(e);
            }
        };
        let guard = ActiveGuard(state.clone(), lock);
        let res = self
            .compact_session_inner(session_id, state, cancel, instructions, model)
            .await;
        // Free the slot before resuming any worker continuation that waited on it.
        drop(guard);
        self.inner.hub.maybe_continue(session_id).await;
        res
    }

    async fn compact_session_inner(
        &self,
        session_id: &str,
        state: Arc<SessionState>,
        cancel: CancellationToken,
        instructions: Option<String>,
        model: Option<String>,
    ) -> Result<CompactOutcome, RuntimeError> {
        let emitter = Emitter {
            state: state.clone(),
            tx: self.inner.tx.clone(),
            turn_id: None,
        };
        let store = &self.inner.deps.store;
        let ctx = SessionContext::from_stored(store.load_messages(session_id).await?);
        let model = model
            .filter(|m| !m.trim().is_empty())
            .or_else(|| state.meta.lock().unwrap().model.clone());
        let window = self.window_for(None, None, model.as_deref());
        let system = self.inner.config.system_prompt.clone();
        let overhead = compaction::estimate_overhead_tokens(
            system.as_deref(),
            &self.inner.deps.tools.list_tools(),
        );
        let before = overhead + compaction::estimate_messages_tokens(&ctx.view(0));
        let none = |reason: &str| CompactOutcome {
            compacted: false,
            before_tokens: before,
            after_tokens: before,
            summarized_messages: 0,
            reason: Some(reason.to_string()),
        };
        let res = compact_context(
            &ctx,
            CompactParams {
                llm: self.inner.deps.llm.as_ref(),
                model,
                provider: None,
                window,
                config: &self.inner.config.compaction,
                overhead_tokens: overhead,
                trunc_upto: 0,
                keep_cap_ratio: Some(0.5),
                instructions,
                cancel,
            },
        )
        .await;
        match res {
            Ok(None) => Ok(none("nothing old enough to compact")),
            Err(CompactError::Cancelled) => Ok(none("cancelled")),
            Err(CompactError::Failed(e)) => Err(RuntimeError::Compaction(e)),
            // A summary that is no smaller than what it replaces is dropped: history stays.
            Ok(Some(marker)) if marker.after_tokens >= marker.before_tokens => Ok(none(&format!(
                "nothing to compact yet (~{before} tokens; a summary would not be smaller)"
            ))),
            Ok(Some(marker)) => {
                store
                    .append_messages(session_id, std::slice::from_ref(&marker.to_message()))
                    .await?;
                let summarized = marker.summarized_messages - ctx.live_start();
                emit_compaction(&emitter, &marker, summarized);
                Ok(CompactOutcome {
                    compacted: true,
                    before_tokens: marker.before_tokens,
                    after_tokens: marker.after_tokens,
                    summarized_messages: summarized,
                    reason: None,
                })
            }
        }
    }

    /// Effective context window: turn override, config override, model table.
    fn window_for(
        &self,
        turn: Option<u64>,
        provider_model: Option<&str>,
        model: Option<&str>,
    ) -> u64 {
        turn.or(self.inner.config.context_window)
            .unwrap_or_else(|| compaction::context_window_for_model(provider_model.or(model)))
            .max(1)
    }

    /// Hand a message to the session's running turn (see `turn.inject`). `false` when no turn
    /// is running.
    pub fn inject(&self, session_id: &str, text: &str) -> bool {
        let Some(state) = self.inner.sessions.lock().unwrap().get(session_id).cloned() else {
            return false;
        };
        // Checked and queued under the turn-slot lock: a turn that is closing (see the end of
        // run_turn) takes the inbox after setting `closed`, so nothing slips in between.
        let active = state.active.lock().unwrap();
        match active.as_ref() {
            Some(t) if !t.closed => {
                if !text.trim().is_empty() {
                    state.inbox.lock().unwrap().push(text.to_string());
                }
                true
            }
            _ => false,
        }
    }

    /// Cancel the running turn. With `turn_id`, only if it is the active one.
    /// Returns whether a turn was signalled.
    /// This is the user's stop: the model is told so in the next request
    /// ([`compaction::STOPPED_NOTE`]).
    pub fn cancel_turn(&self, session_id: &str, turn_id: Option<&str>) -> bool {
        self.signal_cancel(session_id, turn_id, true)
    }

    /// [`cancel_turn`](Self::cancel_turn) when the client went away rather than asked to stop.
    pub(crate) fn abort_turn(&self, session_id: &str, turn_id: Option<&str>) -> bool {
        self.signal_cancel(session_id, turn_id, false)
    }

    fn signal_cancel(&self, session_id: &str, turn_id: Option<&str>, by_user: bool) -> bool {
        let Some(state) = self.inner.sessions.lock().unwrap().get(session_id).cloned() else {
            return false;
        };
        let (signalled, compaction) = {
            let mut active = state.active.lock().unwrap();
            match active.as_mut() {
                Some(t) if turn_id.is_none_or(|id| id == t.turn_id) => {
                    // Not for a turn the process or a connection already stopped.
                    if by_user && !t.cancel.is_cancelled() {
                        t.user_cancelled = true;
                    }
                    t.cancel.cancel();
                    (true, t.compaction)
                }
                _ => (false, false),
            }
        };
        // A compaction is stopped on its own: workers and automatic continuation go on.
        if compaction {
            return true;
        }
        // Cancelling an orchestrator (its turn, or the idle session when no turn id is
        // given) cancels all of its workers and stops automatic continuation.
        let workers = if signalled || turn_id.is_none() {
            self.inner.hub.cancel_session(session_id, true)
        } else {
            0
        };
        signalled || workers > 0
    }

    pub fn cancel_all(&self) {
        self.inner.hub.cancel_all();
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
        let sid = state.id.clone();
        let session_model = state.meta.lock().unwrap().model.clone();
        let orch_cfg = options.orchestrator.clone().filter(|c| c.enabled);
        // Model of the orchestrating thread (also the price basis for the savings estimate).
        let resolved_model = orch_cfg
            .as_ref()
            .and_then(|c| c.orchestrator_model.clone())
            .or_else(|| options.model.clone())
            .or(session_model)
            .or_else(|| options.provider.as_ref().and_then(|p| p.model.clone()));
        let orch = self.inner.hub.begin_turn(
            &sid,
            &options,
            resolved_model.clone(),
            options
                .system_prompt
                .clone()
                .or_else(|| self.inner.config.system_prompt.clone()),
        );
        // Listing starts plugin servers that are not running yet; say so, it can take a while.
        let starting = self.inner.deps.tools.starting();
        if !starting.is_empty() {
            emitter.emit(Event::StatusUpdate {
                message: format!(
                    "starting {} (the first start downloads it and can take a minute)",
                    starting.join(", ")
                ),
            });
        }
        let listed = self.inner.deps.tools.list_tools_for(&sid);
        if !starting.is_empty() {
            // Replace the "starting" status (it would stay up for the whole turn) once the
            // servers listed their tools; one that failed reports itself as a notice next.
            let ready: Vec<&String> = starting
                .iter()
                .filter(|label| {
                    let group = format!("{}__*", label.replace('/', "__"));
                    listed
                        .iter()
                        .any(|s| s.grant_group.as_deref() == Some(group.as_str()))
                })
                .collect();
            if !ready.is_empty() {
                emitter.emit(Event::StatusUpdate {
                    message: format!(
                        "started {}",
                        ready
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                });
            }
        }
        let specs = filter_specs(listed, options.allowed_tools.as_deref());
        let mask_upto = *state.mask_upto.lock().unwrap();
        let mut ctx = TurnCtx {
            orch,
            orch_profiles: orch_cfg
                .as_ref()
                .filter(|_| orch)
                .map(|c| c.worker_profiles.clone())
                .unwrap_or_default(),
            orch_model: orch_cfg.and_then(|c| c.orchestrator_model).filter(|_| orch),
            continuation: options.continuation,
            rt: self.clone(),
            trunc_upto: mask_upto,
            state,
            emitter: emitter.clone(),
            cancel,
            options,
            ctx: SessionContext::default(),
            last_prompt: None,
            window: 0,
            summary_failed: false,
            specs,
            usage: TokenUsage::default(),
            tool_names: Vec::new(),
            edited_since_command: false,
            changed_files: false,
            plan: Vec::new(),
            finish_checked: false,
            tool_rounds: 0,
        };
        ctx.flush_notices();
        let outcome = ctx.drive(text).await;
        let usage = TokenUsage {
            input_tokens: ctx.usage.input_tokens,
            output_tokens: ctx.usage.output_tokens,
            model: ctx.usage.model.clone(),
            cache_read_tokens: ctx.usage.cache_read_tokens,
            cache_write_tokens: ctx.usage.cache_write_tokens,
            cache_write_1h_tokens: ctx.usage.cache_write_1h_tokens,
            context_tokens: ctx.last_prompt.map_or(0, |(n, _)| n),
            // Only with a size the provider reported (a turn cancelled early has none).
            context_window: if ctx.last_prompt.is_some() {
                ctx.window
            } else {
                0
            },
        };
        *ctx.state.last_usage.lock().unwrap() = usage.clone();
        if orch {
            self.inner
                .hub
                .record_orchestrator_turn(&sid, &usage, resolved_model.as_deref());
        }
        // Messages sent to the turn that it never got to (it failed, was cancelled, or ended
        // right after they came in): say so, so the client can offer them again.
        let (left, user_cancelled) = {
            let mut active = ctx.state.active.lock().unwrap();
            let mut user_cancelled = false;
            if let Some(t) = active.as_mut() {
                t.closed = true;
                user_cancelled = t.user_cancelled;
            }
            let left = std::mem::take(&mut *ctx.state.inbox.lock().unwrap());
            (left, user_cancelled)
        };
        if !left.is_empty() {
            emitter.emit(Event::StatusUpdate {
                message: format!("{NOT_INJECTED_PREFIX}{}", left.join("\n\n")),
            });
        }
        // Keep what the turn spent (a failed turn spent it too), so its cost can be found
        // later. Best effort: a storage error is reported, never fails the turn.
        if usage.input_tokens > 0 || usage.output_tokens > 0 {
            if let Err(e) = ctx.deps().store.record_usage(&sid, &usage).await {
                emitter.emit(Event::StatusUpdate {
                    message: format!("token usage not saved: {e}"),
                });
            }
        }
        match outcome {
            Outcome::Done => {
                emitter.emit(Event::TurnComplete {
                    token_usage: Some(usage),
                });
            }
            Outcome::Cancelled => {
                // Stored while the turn still holds the session, so the next request has it.
                // A worker's session takes no further message of the user's.
                let worker = ctx.state.meta.lock().unwrap().parent_session_id.is_some();
                if user_cancelled && !worker {
                    let note = ChatMessage::user(compaction::STOPPED_NOTE);
                    if let Err(e) = ctx.persist(note).await {
                        emitter.emit(Event::StatusUpdate { message: e });
                    }
                }
                emitter.emit(Event::StatusUpdate {
                    message: TURN_CANCELLED_MESSAGE.into(),
                });
                emitter.emit(Event::TurnComplete {
                    token_usage: Some(usage),
                });
            }
            Outcome::Failed(error) => {
                emitter.emit(Event::Error {
                    error,
                    token_usage: Some(usage),
                });
            }
        }
    }
}

/// Result of a manual compaction.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactOutcome {
    pub compacted: bool,
    pub before_tokens: u64,
    pub after_tokens: u64,
    pub summarized_messages: usize,
    pub reason: Option<String>,
}

/// See `TurnCtx::note_oversized_round`.
const OVERSIZED_ROUND_NOTE: &str = "\n[pipishrimp: these results were too large to send together. \
Make fewer calls at a time, or read smaller ranges.]";

fn emit_compaction(emitter: &Emitter, marker: &CompactionMarker, summarized: usize) {
    emitter.emit(Event::Compaction {
        before_tokens: marker.before_tokens,
        after_tokens: marker.after_tokens,
        summarized_messages: summarized as u64,
    });
    emitter.emit(Event::StatusUpdate {
        message: format!(
            "context compacted: ~{} -> ~{} tokens ({} messages summarised)",
            marker.before_tokens, marker.after_tokens, summarized
        ),
    });
    if marker.summary.ends_with(compaction::SUMMARY_CUT_NOTE) {
        emitter.emit(Event::StatusUpdate {
            message: "context: the summary was cut off at the model's output limit".to_string(),
        });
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

/// Appended to the system prompt in read-only mode, so the model does not plan edits or
/// commands that the permission gate would refuse anyway.
const READ_ONLY_PROMPT: &str =
    "READ-ONLY MODE: only read-only tools are available in this session \
(no shell commands, no file edits); do not try to change anything.";

/// Appended to the system prompt of an unattended turn (`TurnOptions::unattended`).
pub const UNATTENDED_PROMPT: &str = "Nobody can answer questions during this run. If the task only asks for an answer (a question, an explanation, a review or a plan), answer it and do not change any file. If it asks for a change or reports a bug to fix and you cannot reproduce the problem, make the most plausible change consistent with the task and the repository's own precedent (changelog, sibling code), state your assumption, and finish.";

/// The one nudge an unattended turn gets when its final answer asks for input and no file changed.
pub const UNATTENDED_REMINDER: &str = "[pipishrimp check] Nobody can answer this run. If the task asked you to change or fix something, make the most plausible change now (state the assumption), check it, then give the final answer. If it only asked a question or needs no change, give the final answer without changing anything and without asking anything.";

/// Apply a turn's tool allowlist to the advertised tool specs. Orchestrator
/// tools are exempt: they only appear when orchestrator mode is on for the turn.
fn filter_specs(specs: Vec<ToolSpec>, allowed: Option<&[String]>) -> Vec<ToolSpec> {
    match allowed {
        None => specs,
        Some(list) => specs
            .into_iter()
            .filter(|s| {
                orchestrator::tools::is_orchestrator_tool(&s.name)
                    || list.iter().any(|n| n == &s.name)
            })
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
    /// Orchestrator mode is active for this turn.
    orch: bool,
    /// `OrchestratorConfig::orchestrator_model`, when set.
    orch_model: Option<String>,
    /// User-defined worker profiles, listed to the orchestrator model.
    orch_profiles: std::collections::BTreeMap<String, pipishrimp_protocol::WorkerProfile>,
    continuation: bool,
    rt: SessionRuntime,
    state: Arc<SessionState>,
    emitter: Emitter,
    cancel: CancellationToken,
    options: TurnOptions,
    /// Stored messages + active compaction.
    ctx: SessionContext,
    /// Tool results at raw index below this are sent as placeholders.
    trunc_upto: usize,
    /// Provider-reported prompt tokens of the last call and the raw length then.
    last_prompt: Option<(u64, usize)>,
    /// The context window used by the latest request (for clients' "context full" display).
    window: u64,
    /// A summary call failed this turn: do not retry it every round.
    summary_failed: bool,
    specs: Vec<ToolSpec>,
    usage: TokenUsage,
    tool_names: Vec<String>,
    tool_rounds: u32,
    /// A file was written after the last command ran (nothing checked it since).
    edited_since_command: bool,
    /// A file was written or edited during this turn (a successful `write_file` / `edit_file`).
    changed_files: bool,
    /// Steps of the latest `update_plan` call: (step, status).
    plan: Vec<(String, String)>,
    /// The finish check ([`finish_check`]) already sent its one reminder this turn.
    finish_checked: bool,
}

impl TurnCtx {
    fn deps(&self) -> &RuntimeDeps {
        &self.rt.inner.deps
    }

    /// The tools offered to the model now: a deferred one only once its key is on, unless the
    /// turn names its tools (an allowlist offers them all at once).
    fn offered_specs(&self) -> Vec<ToolSpec> {
        // Read-only mode: the gate refuses every other tool, so do not offer them at all.
        // `authorize` still looks up the full spec list and refuses (defense in depth).
        let read_only_mode = self.permission_mode() == PermissionMode::AllowReadOnly;
        let offered = |s: &ToolSpec| !read_only_mode || s.read_only;
        if self.options.allowed_tools.is_some() {
            return self.specs.iter().filter(|s| offered(s)).cloned().collect();
        }
        let on = self.state.tools_on.lock().unwrap();
        self.specs
            .iter()
            .filter(|s| offered(s) && s.deferred.as_ref().is_none_or(|k| on.contains(k)))
            .cloned()
            .collect()
    }

    /// Whether this turn can change files: a write tool is offered and the mode lets it run
    /// (`unattended`: only allow-all, as nobody can answer a permission prompt).
    fn can_write(&self, unattended: bool) -> bool {
        let mode = self.permission_mode();
        let mode_ok = if unattended {
            mode == PermissionMode::AllowAll
        } else {
            !matches!(mode, PermissionMode::AllowReadOnly | PermissionMode::Deny)
        };
        mode_ok
            && self
                .offered_specs()
                .iter()
                .any(|s| s.name == "write_file" || s.name == "edit_file")
    }

    /// The permission mode of this turn, else the session default.
    fn permission_mode(&self) -> PermissionMode {
        self.options
            .permission_mode
            .unwrap_or(self.rt.inner.config.default_permission_mode)
    }

    fn deferred_key(&self, tool: &str) -> Option<String> {
        self.specs
            .iter()
            .find(|s| s.name == tool)
            .and_then(|s| s.deferred.clone())
    }

    fn turn_on(&self, keys: impl IntoIterator<Item = String>) {
        self.state.tools_on.lock().unwrap().extend(keys);
    }

    async fn persist(&mut self, msg: ChatMessage) -> Result<(), String> {
        self.ctx.raw.push(msg.clone());
        self.deps()
            .store
            .append_messages(&self.state.id, std::slice::from_ref(&msg))
            .await
            .map_err(|e| format!("failed to persist message: {e}"))
    }

    /// Estimated size of the next request (heuristic, raised to the
    /// provider-reported size of the previous call plus what was added since).
    fn estimate_request(&self, overhead: u64) -> u64 {
        let heuristic =
            overhead + compaction::estimate_messages_tokens(&self.ctx.view(self.trunc_upto));
        match self.last_prompt {
            Some((real, raw_len)) if raw_len <= self.ctx.raw.len() => {
                heuristic.max(real + compaction::estimate_messages_tokens(&self.ctx.raw[raw_len..]))
            }
            _ => heuristic,
        }
    }

    /// Keep the next request inside the context window: compact (summarise the
    /// older part) when over the threshold; if that fails or is not enough,
    /// drop old tool-result bodies; if the request still cannot fit, fail.
    async fn prepare_context(
        &mut self,
        model: &Option<String>,
        system: Option<&str>,
    ) -> Result<(), LoopEnd> {
        let provider_model = self.options.provider.as_ref().and_then(|p| p.model.clone());
        let window = self.rt.window_for(
            self.options.context_window,
            provider_model.as_deref(),
            model.as_deref(),
        );
        self.window = window;
        let cfg = self.rt.inner.config.compaction.clone();
        if !cfg.enabled {
            return Ok(());
        }
        let threshold = cfg.threshold(window);
        let overhead = compaction::estimate_overhead_tokens(system, &self.offered_specs());
        let est_now = self.estimate_request(overhead);
        if est_now <= threshold {
            return Ok(());
        }
        // Measured before masking so `scale` below compares counts of the same request.
        let heuristic_before =
            overhead + compaction::estimate_messages_tokens(&self.ctx.view(self.trunc_upto));
        // First drop old tool outputs (free, and studies of coding agents find it about as good as
        // summarising): well below the threshold, in one go, so the cached prefix changes once
        // rather than every round. Only when that is not enough is the older part summarised.
        if !self.summary_failed {
            let est = self.truncate_old_tool_results(est_now, threshold * 6 / 10);
            if est <= threshold {
                self.emitter.emit(Event::StatusUpdate {
                    message: format!(
                        "context: old tool output dropped (~{est_now} -> ~{est} tokens)"
                    ),
                });
                return Ok(());
            }
        }

        // The kept tail is sized with the chars/4 estimate, which undercounts dense text (hex,
        // base64, minified code) by 2-3x: the tail then really holds far more than its budget and
        // the next compaction follows within a few rounds. Shrink the budget by how far off the
        // estimate is, as measured by the provider's own count.
        let scale = (est_now as f64 / heuristic_before.max(1) as f64).clamp(1.0, 4.0);
        let mut cfg = cfg;
        cfg.keep_recent_ratio /= scale;

        let res = if self.summary_failed {
            Ok(None)
        } else {
            compact_context(
                &self.ctx,
                CompactParams {
                    llm: self.deps().llm.as_ref(),
                    model: model.clone().or(provider_model),
                    provider: self.options.provider.clone(),
                    window,
                    config: &cfg,
                    overhead_tokens: overhead,
                    trunc_upto: self.trunc_upto,
                    keep_cap_ratio: None,
                    instructions: None,
                    cancel: self.cancel.clone(),
                },
            )
            .await
        };
        match res {
            Err(CompactError::Cancelled) => return Err(LoopEnd::Cancelled),
            Err(CompactError::Failed(e)) => {
                self.summary_failed = true;
                self.emitter.emit(Event::StatusUpdate {
                    message: format!(
                        "context compaction failed ({e}); dropping old tool output instead"
                    ),
                });
            }
            Ok(None) => {}
            // A summary that is no smaller than what it replaces is dropped: history stays. Not
            // tried again this turn, or every round would pay for another useless one.
            Ok(Some(marker)) if marker.after_tokens >= marker.before_tokens => {
                self.summary_failed = true;
            }
            Ok(Some(marker)) => {
                let summarized = marker.summarized_messages - self.ctx.live_start();
                self.deps()
                    .store
                    .append_messages(&self.state.id, std::slice::from_ref(&marker.to_message()))
                    .await
                    .map_err(|e| LoopEnd::Failed(format!("failed to persist compaction: {e}")))?;
                emit_compaction(&self.emitter, &marker, summarized);
                self.ctx.marker = Some(marker);
                self.last_prompt = None;
            }
        }

        let mut est = self.estimate_request(overhead);
        if est > threshold {
            est = self.truncate_old_tool_results(est, threshold);
        }
        let hard = cfg.hard_limit(window);
        if est > hard {
            est = self.truncate_latest_round(est, hard);
        }
        if est > hard {
            return Err(LoopEnd::Failed(format!(
                "context window exceeded: the conversation needs about {est} tokens but the model allows {hard} \
(window {window}); compaction could not make it fit. Start a new session or raise the context window."
            )));
        }
        Ok(())
    }

    /// Replace the oldest tool-result bodies (never the latest round) with a
    /// placeholder until the estimate is at most `target`. Returns the new estimate.
    fn truncate_old_tool_results(&mut self, mut est: u64, target: u64) -> u64 {
        let limit = self
            .ctx
            .raw
            .iter()
            .rposition(|m| m.role == Role::Assistant)
            .unwrap_or(0);
        let placeholder = compaction::estimate_text_tokens(compaction::TOOL_PLACEHOLDER) + 4;
        let start = self.ctx.live_start().max(self.trunc_upto);
        let mut changed = false;
        for i in start..limit {
            if est <= target {
                break;
            }
            let m = &self.ctx.raw[i];
            if compaction::is_maskable(&self.ctx.raw, i) {
                let t = compaction::estimate_message_tokens(m);
                if t > placeholder {
                    est = est.saturating_sub(t - placeholder);
                }
                changed = true;
            }
            self.trunc_upto = i + 1;
        }
        if changed {
            // The provider-reported size no longer describes this request.
            self.last_prompt = None;
            *self.state.mask_upto.lock().unwrap() = self.trunc_upto;
        }
        est
    }

    /// Last resort, when the latest round's results do not fit by themselves: replace them with
    /// placeholders too, oldest first, only until the request fits. Returns the new estimate.
    fn truncate_latest_round(&mut self, mut est: u64, hard: u64) -> u64 {
        let Some(owner) = self.ctx.raw.iter().rposition(|m| m.role == Role::Assistant) else {
            return est;
        };
        let mut changed = false;
        for i in owner + 1..self.ctx.raw.len() {
            if est <= hard {
                break;
            }
            if i < self.trunc_upto || !compaction::is_maskable(&self.ctx.raw, i) {
                continue;
            }
            let before = compaction::estimate_messages_tokens(&self.ctx.view(self.trunc_upto));
            let after = compaction::estimate_messages_tokens(&self.ctx.view(i + 1));
            if after < before {
                est = est.saturating_sub(before - after);
                self.trunc_upto = i + 1;
                changed = true;
            }
        }
        if changed {
            self.last_prompt = None;
            *self.state.mask_upto.lock().unwrap() = self.trunc_upto;
            self.emitter.emit(Event::StatusUpdate {
                message: "context: the latest tool results do not fit together; some were dropped"
                    .to_string(),
            });
        }
        est
    }

    /// While the latest round has masked results, tell the model why, or it asks for the same
    /// again. Added to the round's first result: no extra message, and not after injected words.
    fn note_oversized_round(&self, messages: &mut [ChatMessage]) {
        let Some(owner) = self.ctx.raw.iter().rposition(|m| m.role == Role::Assistant) else {
            return;
        };
        if self.trunc_upto <= owner + 1 {
            return;
        }
        let first = messages
            .iter()
            .rposition(|m| m.role == Role::Assistant)
            .map(|a| a + 1);
        if let Some(m) = first.and_then(|i| messages.get_mut(i)) {
            let at = m
                .content
                .find(compaction::INJECTED_MARKER)
                .unwrap_or(m.content.len());
            m.content.insert_str(at, OVERSIZED_ROUND_NOTE);
        }
    }

    async fn drive(&mut self, text: String) -> Outcome {
        match self.deps().store.load_messages(&self.state.id).await {
            Ok(h) => self.ctx = SessionContext::from_stored(h),
            Err(e) => return Outcome::Failed(format!("failed to load session: {e}")),
        }
        // Deferred tools the session called before (in this process or an earlier one) are
        // offered again from the start.
        let used: Vec<String> = self
            .ctx
            .raw
            .iter()
            .flat_map(|m| m.tool_calls.iter())
            .filter_map(|c| self.deferred_key(&c.name))
            .collect();
        self.turn_on(used);
        // Turn boundary: deliver finished worker results (delimited, marked as data).
        let mut text = text;
        // Also with orchestrator mode off: workers started before the switch still report.
        // (Nothing is ever pending for a worker session.)
        match self.rt.inner.hub.take_results_message(&self.state.id) {
            Some((block, n)) => {
                self.emitter.emit(Event::StatusUpdate {
                    message: format!("{n} agent result(s) {AGENT_RESULTS_DELIVERED}"),
                });
                text = if text.trim().is_empty() {
                    block
                } else {
                    format!("{block}\n\n{text}")
                };
            }
            None if self.continuation => return Outcome::Done,
            None => {}
        }
        let images = std::mem::take(&mut self.options.images);
        // The user's message is stored first: a cancel during the baseline keeps it.
        if let Err(e) = self
            .persist(ChatMessage {
                images,
                ..ChatMessage::user(text)
            })
            .await
        {
            return Outcome::Failed(e);
        }

        // Acceptance baseline: what already fails before the model changes anything (a project
        // folder is needed to run the commands; without one the acceptance gate reports blocked).
        // Sent as its own message, like the other checks, not inside the user's.
        let work_dir = self.state.meta.lock().unwrap().project_folder.clone();
        let commands = self
            .options
            .completion
            .as_ref()
            .map(|c| c.acceptance_commands.clone())
            .unwrap_or_default();
        if !self.continuation && !commands.is_empty() && work_dir.is_some() {
            self.emitter.emit(Event::StatusUpdate {
                message: BASELINE_STATUS.into(),
            });
            let results = run_acceptance_commands(
                &commands,
                &AcceptanceRunDeps {
                    work_dir,
                    cancel: Some(self.cancel.clone()),
                },
            )
            .await;
            if self.cancel.is_cancelled() {
                return Outcome::Cancelled;
            }
            let note = format!("[pipishrimp check] {}", baseline_note(&results));
            if let Err(e) = self.persist(ChatMessage::user(note)).await {
                return Outcome::Failed(e);
            }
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
            // The check must see what the workers leave behind: wait for them here, and let
            // the model answer their results first. The turn slot is held, so no automatic
            // continuation can take them meanwhile.
            if self.orch {
                let hub = self.rt.inner.hub.clone();
                if !hub.wait_idle(&self.state.id, &self.cancel).await {
                    return Outcome::Cancelled;
                }
                if let Some((block, n)) = hub.take_results_message(&self.state.id) {
                    self.emitter.emit(Event::StatusUpdate {
                        message: format!("{n} agent result(s) {AGENT_RESULTS_DELIVERED}"),
                    });
                    if let Err(e) = self.persist(ChatMessage::user(block)).await {
                        return Outcome::Failed(e);
                    }
                    continue;
                }
            }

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
                // Without the contract the model never heard of the report. `changed_files`
                // only sees `write_file` / `edit_file`, so it cannot decide this alone.
                expects_files: contract.require_delivery_report && !self.changed_files,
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
            // First line: the reasons. Then what the failing commands printed, for the client
            // to show (`run -q` has nothing else to say why it exited 1).
            let mut detail = reasons.join("; ");
            let tail = crate::completion::acceptance_failure_tail(&acceptance);
            if !tail.is_empty() {
                detail = format!("{detail}\n{tail}");
            }
            self.emitter.emit(Event::CompletionUpdate {
                state: CompletionState::Rejected,
                detail: Some(detail),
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

    /// Count one request's provider-reported usage into the turn's.
    fn add_usage(&mut self, u: TokenUsage, prompt_raw_len: usize) {
        if u.input_tokens > 0 {
            self.last_prompt = Some((u.input_tokens, prompt_raw_len));
        }
        self.usage.input_tokens += u.input_tokens;
        self.usage.output_tokens += u.output_tokens;
        self.usage.cache_read_tokens += u.cache_read_tokens;
        self.usage.cache_write_tokens += u.cache_write_tokens;
        self.usage.cache_write_1h_tokens += u.cache_write_1h_tokens;
        if u.model.is_some() {
            self.usage.model = u.model;
        }
    }

    /// Model call -> tools -> model call ... until the model stops requesting tools.
    async fn model_loop(&mut self) -> LoopEnd {
        let max_rounds = self
            .options
            .max_tool_rounds
            .unwrap_or(self.rt.inner.config.max_tool_rounds);
        let mut rounds_here = 0u32;
        let mut cut_calls = 0u32;
        let warn_at = round_budget_warning_at(max_rounds);
        // The round-budget note for the next request: a message of its own, never part of a tool
        // result and never stored, so no tool content can pass for it.
        let mut round_note: Option<String> = None;
        // Calls that failed this turn, by tool and arguments: (failures, last error).
        let mut failed_calls: HashMap<(String, String), (u32, String)> = HashMap::new();
        loop {
            // Past the limit the model gets one more request to sum up; its tool calls are not run.
            let out_of_rounds = rounds_here >= max_rounds;
            let model = self
                .orch_model
                .clone()
                .or_else(|| self.options.model.clone())
                .or_else(|| self.state.meta.lock().unwrap().model.clone());
            let mut system = self
                .options
                .system_prompt
                .clone()
                .or_else(|| self.rt.inner.config.system_prompt.clone());
            if self.orch {
                let guide = orchestrator::prompts::orchestrator_guide(&self.orch_profiles);
                system = Some(match system {
                    Some(s) => format!("{s}\n\n{guide}"),
                    None => guide,
                });
            }
            if self.rt.inner.config.environment_prompt && !crate::envinfo::disabled() {
                let folder = self.state.meta.lock().unwrap().project_folder.clone();
                let key = (folder.clone(), self.can_write(false));
                let block = {
                    let mut cached = self.state.env_block.lock().unwrap();
                    match &*cached {
                        Some((k, b)) if *k == key => b.clone(),
                        _ => {
                            // A session that cannot run commands (read-only) gets no shell facts.
                            let shell = self
                                .offered_specs()
                                .iter()
                                .any(|s| s.name == "execute_command");
                            let b = crate::envinfo::system_block(folder.as_deref(), key.1, shell);
                            *cached = Some((key, b.clone()));
                            b
                        }
                    }
                };
                system = Some(match system {
                    Some(s) => format!("{s}\n\n{block}"),
                    None => block,
                });
            }
            if let Some(sfx) = self
                .options
                .system_prompt_suffix
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                system = Some(match system {
                    Some(s) => format!("{s}\n\n{sfx}"),
                    None => sfx.to_string(),
                });
            }
            // Only when the turn can change files: a read-only or deny run would get "make a
            // change" next to "do not change anything". The mode is fixed for a run's session.
            if self.options.unattended && self.can_write(true) {
                system = Some(match system {
                    Some(s) => format!("{s}\n\n{UNATTENDED_PROMPT}"),
                    None => UNATTENDED_PROMPT.to_string(),
                });
            }
            if self.permission_mode() == PermissionMode::AllowReadOnly {
                system = Some(match system {
                    Some(s) => format!("{s}\n\n{READ_ONLY_PROMPT}"),
                    None => READ_ONLY_PROMPT.to_string(),
                });
            }
            if let Err(end) = self.prepare_context(&model, system.as_deref()).await {
                return end;
            }
            let mut messages = self.ctx.view(self.trunc_upto);
            self.note_oversized_round(&mut messages);
            if let Some(note) = round_note.take() {
                messages.push(ChatMessage::user(note));
            }
            let request = ChatRequest {
                model,
                system,
                messages,
                // Still offered past the limit: a history with tool calls but no tool definitions
                // is refused by some providers. Calls made now are dropped below, never run.
                tools: self.offered_specs(),
                provider: self.options.provider.clone(),
                effort: self.options.effort.clone(),
            };
            let prompt_raw_len = self.ctx.raw.len();
            let llm = self.deps().llm.clone();
            let abandoned = Arc::<Mutex<Option<TokenUsage>>>::default();
            let stream = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return LoopEnd::Cancelled,
                r = ABANDONED_USAGE.scope(abandoned.clone(), llm.stream_chat(request)) => match r {
                    Ok(s) => s,
                    Err(e) => return LoopEnd::Failed(format!("model request failed: {e}")),
                },
            };
            let mut stream = stream;

            let mut text = String::new();
            let mut calls: Vec<ToolCall> = Vec::new();
            let mut reasoning = String::new();
            let mut cancelled = false;
            let mut stop = None;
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
                        reasoning.push_str(&t);
                        self.emitter.emit(Event::ReasoningDelta { content: t });
                    }
                    Some(Ok(LlmChunk::Restart(why))) => {
                        // Only the retry's text is the reply that is stored and answered.
                        text.clear();
                        calls.clear();
                        reasoning.clear();
                        stop = None;
                        self.emitter.emit(Event::StatusUpdate {
                            message: format!("{MODEL_RETRY_PREFIX}{why}"),
                        });
                    }
                    Some(Ok(LlmChunk::ToolCall(c))) => {
                        // Observers see the call as it will run (after path rewrites). Past the
                        // round limit calls are dropped unrun: announcing them would make clients
                        // treat the summary before them as an intermediate step.
                        if !out_of_rounds {
                            self.emitter.emit(Event::ToolCall {
                                tool: self.rewritten(&c),
                            });
                        }
                        calls.push(c);
                    }
                    Some(Ok(LlmChunk::Usage(u))) => self.add_usage(u, prompt_raw_len),
                    Some(Ok(LlmChunk::Stop(s))) => stop = Some(s),
                }
            }
            drop(stream);
            // Dropping a stream is what puts a cancelled request's usage in the slot.
            if cancelled {
                let unsent = abandoned.lock().unwrap().take();
                if let Some(u) = unsent {
                    self.add_usage(u, prompt_raw_len);
                }
            }
            if out_of_rounds {
                // Not run, not announced and not stored: history has no unanswered call.
                calls.clear();
            }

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

            // A reply with no text and no call leaves no message: an empty assistant message
            // makes some providers refuse the whole history.
            if !(calls.is_empty() && text.trim().is_empty()) {
                let mut reply = ChatMessage::assistant(text.clone(), calls.clone());
                if !calls.is_empty() && !reasoning.trim().is_empty() {
                    reply.reasoning = Some(reasoning);
                }
                if let Err(e) = self.persist(reply).await {
                    return LoopEnd::Failed(e);
                }
            }
            if out_of_rounds {
                return LoopEnd::Failed(if text.trim().is_empty() {
                    format!("exceeded max tool rounds ({max_rounds})")
                } else {
                    format!("exceeded max tool rounds ({max_rounds}); the agent's summary is above")
                });
            }
            match stop {
                Some(StopReason::CutToolCall) => {
                    if cut_calls >= MAX_CUT_TOOL_CALLS {
                        return LoopEnd::Failed(
                            "the model's tool call was cut off at the output limit again".into(),
                        );
                    }
                    // Not a tool round (nothing ran): MAX_CUT_TOOL_CALLS bounds these.
                    cut_calls += 1;
                    self.emitter.emit(Event::StatusUpdate {
                        message: CUT_TOOL_CALL_STATUS.into(),
                    });
                    if let Err(e) = self.persist(ChatMessage::user(CUT_TOOL_CALL_NOTE)).await {
                        return LoopEnd::Failed(e);
                    }
                    continue;
                }
                Some(StopReason::Cut) => {
                    self.emitter.emit(Event::StatusUpdate {
                        message: REPLY_CUT_STATUS.into(),
                    });
                }
                Some(StopReason::Blocked) => {
                    self.emitter.emit(Event::StatusUpdate {
                        message: REPLY_BLOCKED_STATUS.into(),
                    });
                }
                None => {}
            }
            if calls.is_empty() {
                // A message that came in while the model wrote its answer: answer it too.
                let inbox = std::mem::take(&mut *self.state.inbox.lock().unwrap());
                if inbox.is_empty() {
                    // One reminder per turn when the answer claims what nothing showed.
                    // Not when an acceptance gate checks the work anyway, nor without room for one
                    // more round and an answer. The plan reminder is skipped when the agent stops
                    // on purpose: to ask the user, or to wait for its workers.
                    let gated = self
                        .options
                        .completion
                        .as_ref()
                        .is_some_and(|c| !c.acceptance_commands.is_empty());
                    let waiting = self.orch
                        && self
                            .rt
                            .inner
                            .hub
                            .list(&self.state.id)
                            .iter()
                            .any(|a| a.status == pipishrimp_protocol::AgentStatus::Running);
                    // A question near the end (also one followed by a few options).
                    let asks = ends_with_question(&text);
                    let plan: &[(String, String)] = if waiting || asks { &[] } else { &self.plan };
                    if !self.finish_checked && !gated && rounds_here + 1 < max_rounds {
                        let reminder = finish_check(&text, self.edited_since_command, plan)
                            .or_else(|| {
                                // Only where a change is possible: allow-all with a write tool
                                // offered; not while workers work or in a continuation turn.
                                if self.options.unattended
                                    && self.can_write(true)
                                    && !waiting
                                    && !self.options.continuation
                                {
                                    unattended_check(&text, self.changed_files)
                                } else {
                                    None
                                }
                            });
                        if let Some(reminder) = reminder {
                            self.finish_checked = true;
                            self.emitter.emit(Event::StatusUpdate {
                                message: FINISH_CHECK_STATUS.into(),
                            });
                            if let Err(e) = self.persist(ChatMessage::user(reminder)).await {
                                return LoopEnd::Failed(e);
                            }
                            continue;
                        }
                    }
                    return LoopEnd::Final(text);
                }
                self.emitter.emit(Event::StatusUpdate {
                    message: INJECTED_STATUS.into(),
                });
                if let Err(e) = self.persist(ChatMessage::user(inbox.join("\n\n"))).await {
                    return LoopEnd::Failed(e);
                }
                continue;
            }
            rounds_here += 1;
            self.tool_rounds += 1;
            cut_calls = 0;
            round_note = if rounds_here >= max_rounds {
                Some(format!(
                    "[pipishrimp: this was the last tool round of this turn ({max_rounds}). No more tools: reply now with what is done, what is left, and the files you changed.]"
                ))
            } else if Some(rounds_here) == warn_at {
                Some(format!(
                    "[pipishrimp: {} tool rounds left in this turn. Finish the essential part, verify it, and wrap up.]",
                    max_rounds - rounds_here
                ))
            } else {
                None
            };

            for (i, call) in calls.iter().enumerate() {
                self.tool_names.push(call.name.clone());
                if self.cancel.is_cancelled() {
                    return self.cancel_remaining(&calls[i..]).await;
                }
                let key = (call.name.clone(), canonical_args(&call.arguments));
                if let Some((n, last)) = failed_calls.get(&key).filter(|(n, _)| *n >= 2) {
                    let content = repeated_failure_message(*n, last);
                    self.emitter.emit(Event::StatusUpdate {
                        message: format!(
                            "skipped a repeat of a {} call that already failed {n} times",
                            call.name
                        ),
                    });
                    self.emitter.emit(Event::ToolResult {
                        id: call.id.clone(),
                        content: content.clone(),
                        is_error: true,
                        images: vec![],
                    });
                    if let Err(e) = self
                        .persist(ChatMessage::tool_result(&call.id, content, true))
                        .await
                    {
                        return LoopEnd::Failed(e);
                    }
                    continue;
                }
                // Path rewrites first, then the client's gate, then permissions:
                // every later check (and the engine's path_security) sees the
                // rewritten call; the stored history keeps the model's original.
                let authorized: Result<ToolCall, String> =
                    match self.gate(self.rewritten(call)).await {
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
                let mut cancelled_during_write = false;
                let (content, is_error, images) = match authorized {
                    Err(msg) => (msg, true, vec![]),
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
                        self.turn_on(self.deferred_key(&exec_call.name));
                        // Checkpoint for /undo. A worker's edits belong to its orchestrator's
                        // session, the one the user undoes in.
                        let checkpoint = self.rt.inner.checkpoints.as_ref().and_then(|cp| {
                            let f = crate::checkpoint::written_file(
                                &exec_call.name,
                                &exec_call.arguments,
                                tctx.work_dir.as_deref(),
                            )?;
                            let owner = self
                                .rt
                                .inner
                                .hub
                                .parent_of(&tctx.session_id)
                                .unwrap_or_else(|| tctx.session_id.clone());
                            // Best effort: a failed snapshot never blocks the write.
                            let _ = cp.record(&owner, &tctx.turn_id, &f);
                            let before = crate::checkpoint::fingerprint(&f);
                            Some((cp.clone(), owner, f, before))
                        });
                        let tools = self.deps().tools.clone();
                        let mut exec = tools.execute(&exec_call, &tctx);
                        let out = tokio::select! {
                            biased;
                            _ = self.cancel.cancelled() => {
                                if checkpoint.is_some() {
                                    // write_file/edit_file run in spawn_blocking and can still land
                                    // after drop; wait briefly so the checkpoint and history match.
                                    cancelled_during_write = true;
                                    tokio::time::timeout(WRITE_CANCEL_GRACE, &mut exec)
                                        .await
                                        .ok()
                                } else {
                                    None
                                }
                            }
                            r = &mut exec => Some(r),
                        };
                        drop(exec);
                        if let (Some(_), Some((cp, owner, f, before))) = (&out, &checkpoint) {
                            cp.written(owner, &tctx.turn_id, f, before.as_deref());
                        }
                        self.flush_notices();
                        match out {
                            None => return self.cancel_remaining(&calls[i..]).await,
                            Some(Ok(o)) => {
                                self.turn_on(o.activates);
                                (o.content, o.is_error, o.images)
                            }
                            Some(Err(e)) => (format!("tool execution failed: {e}"), true, vec![]),
                        }
                    }
                };
                match call.name.as_str() {
                    "write_file" | "edit_file" if !is_error => {
                        self.edited_since_command = true;
                        self.changed_files = true;
                    }
                    "execute_command" => self.edited_since_command = false,
                    "update_plan" if !is_error => {
                        if let Some(steps) = plan_steps(&call.arguments) {
                            self.plan = steps;
                        }
                    }
                    _ => {}
                }
                if is_error {
                    let entry = failed_calls.entry(key).or_insert((0, String::new()));
                    entry.0 += 1;
                    entry.1 = content.clone();
                } else if (self.orch && orchestrator::tools::is_orchestrator_tool(&call.name))
                    || !self
                        .specs
                        .iter()
                        .any(|s| s.name == call.name && s.read_only)
                {
                    // Something changed (a write, a command, workers that edit the same folder):
                    // earlier failures may pass now.
                    failed_calls.clear();
                }
                self.emitter.emit(Event::ToolResult {
                    id: call.id.clone(),
                    content: content.clone(),
                    is_error,
                    images: images.clone(),
                });
                if let Err(e) = self
                    .persist(ChatMessage {
                        images,
                        ..ChatMessage::tool_result(&call.id, content, is_error)
                    })
                    .await
                {
                    return LoopEnd::Failed(e);
                }
                if cancelled_during_write {
                    return if i + 1 < calls.len() {
                        self.cancel_remaining(&calls[i + 1..]).await
                    } else {
                        LoopEnd::Cancelled
                    };
                }
            }
            // Messages the user sent during this round follow as a real user message so
            // reload/history keep them visible and tools cannot spoof them.
            let inbox = std::mem::take(&mut *self.state.inbox.lock().unwrap());
            if !inbox.is_empty() {
                self.emitter.emit(Event::StatusUpdate {
                    message: INJECTED_STATUS.into(),
                });
                if let Err(e) = self.persist(ChatMessage::user(inbox.join("\n\n"))).await {
                    return LoopEnd::Failed(e);
                }
            }
        }
    }

    /// Surface the executor's one-line notices (a failed plugin process, ...) as
    /// `status_update` events.
    fn flush_notices(&self) {
        for message in self.deps().tools.take_notices() {
            self.emitter.emit(Event::StatusUpdate { message });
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
        match crate::pathrewrite::rewrite_arguments_str(
            &call.arguments,
            &self.options.path_rewrites,
        ) {
            Some(arguments) => ToolCall {
                arguments,
                ..call.clone()
            },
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
                Some(v @ serde_json::Value::Object(_)) => Ok(ToolCall {
                    arguments: v.to_string(),
                    ..call
                }),
                _ => Ok(call),
            },
            Ok(r) => {
                let reason = r
                    .reason
                    .unwrap_or_else(|| format!("Tool \"{}\" is blocked.", call.name));
                Err(tool_disabled_result(
                    &call.name,
                    &reason,
                    r.cause.as_deref(),
                ))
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
            let exempt = self.orch && orchestrator::tools::is_orchestrator_tool(&call.name);
            if !exempt && !allowed.iter().any(|n| n == &call.name) {
                return Err(format!(
                    "Tool '{}' is disabled for this run. Allowed tools: {}",
                    call.name,
                    if allowed.is_empty() {
                        "(none)".to_string()
                    } else {
                        allowed.join(", ")
                    }
                ));
            }
        }
        // Unattended turns have nobody to ask and must not search or fetch outside the working
        // folder (see `confine`). Interactive turns are not checked here.
        // Workers have nobody to ask either (their questions go to the orchestrator).
        let is_worker = self.state.meta.lock().unwrap().parent_session_id.is_some();
        if (self.options.unattended || is_worker) && call.name == "execute_command" {
            let parsed = serde_json::from_str::<serde_json::Value>(&call.arguments).ok();
            let command = parsed
                .as_ref()
                .and_then(|args| args.get("command")?.as_str().map(str::to_string));
            if let Some(command) = command {
                let folder = self.state.meta.lock().unwrap().project_folder.clone();
                let work_dir = folder.as_deref().map(std::path::Path::new);
                // The call's `cwd` (inside the folder): where a relative `..` starts.
                let cwd = parsed
                    .as_ref()
                    .and_then(|a| a.get("cwd")?.as_str().map(str::to_string))
                    .zip(work_dir)
                    .map(|(c, w)| w.join(c));
                let home = std::env::var_os("HOME");
                // The manifests are read only when the command can install something.
                let names = work_dir
                    .filter(|_| command.contains("pip"))
                    .map(crate::confine::project_names)
                    .unwrap_or_default();
                let ctx = crate::confine::Ctx {
                    work_dir,
                    home: home.as_deref().map(std::path::Path::new),
                    project_names: &names,
                    cwd: cwd.as_deref(),
                };
                if crate::confine::refusal(&command, &ctx).is_some() {
                    return Err(crate::confine::REFUSAL.to_string());
                }
            }
        }
        let (read_only, risk, group) = self
            .specs
            .iter()
            .find(|s| s.name == call.name)
            .map(|s| (s.read_only, s.risk, s.grant_group.clone()))
            .unwrap_or((false, RiskLevel::High, None));
        // What "allow for this session" grants: the tool's group (every tool of a plugin MCP
        // server up to medium risk) or the tool alone.
        let scope = match group {
            Some(g) if risk != RiskLevel::High => g,
            _ => call.name.clone(),
        };
        let mode = self.permission_mode();
        // `deny` refuses every call: no read-only shortcut, no session grants.
        if mode == PermissionMode::Deny {
            return Err(format!(
                "Permission denied: the user or policy refused to run tool '{}'.",
                call.name
            ));
        }
        // Destructive calls (deletions, force pushes, ...) are confirmed every
        // single time: no session grant, no read-only shortcut, and `allow-all`
        // does not skip it. With nobody to answer, the gate denies.
        let destructive = crate::destructive::reason(call);
        // Worker sessions have nobody to ask (their prompts would hang until the worker's
        // timeout), so a destructive call there is refused outright.
        if let Some(why) = &destructive {
            let is_worker = self.state.meta.lock().unwrap().parent_session_id.is_some();
            if is_worker {
                let hint = if call.name == "execute_command" {
                    " Run the other parts of the command without it."
                } else {
                    ""
                };
                return Err(format!(
                    "Refused: {why}. Worker agents cannot delete or discard data; report what should be removed instead.{hint}"
                ));
            }
        }
        if destructive.is_none() {
            // In read-only mode a session grant ("allow for this session", given earlier in
            // another mode) does not reach tools that change things: those are not offered and
            // must not run either.
            let grants_apply = mode != PermissionMode::AllowReadOnly || read_only;
            let grants = self.state.grants.lock().unwrap();
            if grants_apply && (grants.contains(&call.name) || grants.contains(&scope)) {
                return Ok(());
            }
            drop(grants);
            if read_only && risk == RiskLevel::Low {
                return Ok(());
            }
        }
        let risk = if destructive.is_some() {
            RiskLevel::High
        } else {
            risk
        };
        let request_id = uuid::Uuid::new_v4().to_string();
        let emitter = self.emitter.clone();
        let announced_call = call.clone();
        let rid = request_id.clone();
        let warn = destructive.clone();
        let suggested = scope.clone();
        let announce: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(why) = &warn {
                emitter.emit(Event::StatusUpdate {
                    message: format!("⚠ destructive: {why} — confirmation required every time"),
                });
            }
            emitter.emit(Event::PermissionRequest {
                request_id: rid.clone(),
                tool: announced_call.clone(),
                risk,
                // No "allow for the session" scope for destructive calls.
                suggested_scope: warn.is_none().then(|| suggested.clone()),
            });
        });
        let query = PermissionQuery {
            session_id: self.state.id.clone(),
            request_id,
            tool: call.clone(),
            read_only,
            risk,
            mode,
            destructive: destructive.clone(),
            announce,
        };
        let gate = self.deps().permissions.clone();
        match gate.decide(&query, &self.cancel).await {
            PermissionDecision::AllowOnce => Ok(()),
            PermissionDecision::AllowSession => {
                // A session grant never covers destructive calls.
                if destructive.is_none() {
                    self.state.grants.lock().unwrap().insert(scope);
                }
                Ok(())
            }
            PermissionDecision::Deny => {
                let mut msg = format!(
                    "Permission denied: the user or policy refused to run tool '{}'.",
                    call.name
                );
                if let Some(why) = &destructive {
                    msg.push_str(&format!(" Refused: {why}."));
                    if call.name == "execute_command" {
                        msg.push_str(" Run the other parts of the command without it.");
                    }
                }
                Err(msg)
            }
        }
    }
}

/// The steps of an `update_plan` call: (step, status).
fn plan_steps(arguments: &str) -> Option<Vec<(String, String)>> {
    let v: serde_json::Value = serde_json::from_str(arguments).ok()?;
    Some(
        v.get("steps")?
            .as_array()?
            .iter()
            .filter_map(|s| {
                Some((
                    s.get("step")?.as_str()?.to_string(),
                    s.get("status")?.as_str()?.to_string(),
                ))
            })
            .collect(),
    )
}

/// The final answer asks the user for something (no one can answer in an unattended run) and the
/// turn changed no file: the reminder to send (once), else `None`. Decided from the answer text alone.
pub fn unattended_check(answer: &str, changed_files: bool) -> Option<String> {
    if changed_files {
        return None;
    }
    // The closing lines only: a quoted error message earlier ("Please provide a valid email")
    // is not a request. A `GOAL BLOCKED:` verdict (run --goal) is a deliberate stop.
    let tail: Vec<&str> = answer
        .lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(6)
        .collect();
    if tail.iter().any(|l| {
        l.trim_start()
            .to_ascii_uppercase()
            .starts_with("GOAL BLOCKED")
    }) {
        return None;
    }
    let lower = tail.join("\n").to_ascii_lowercase();
    let asks = [
        "please share",
        "could you share",
        "can you share",
        "if you can share",
        "can you provide",
        "could you provide",
        "please provide",
        "let me know",
        "would you like me to",
        "do you want me to",
        "please send",
        "please paste",
    ]
    .iter()
    .any(|p| lower.contains(p));
    asks.then(|| UNATTENDED_REMINDER.to_string())
}

/// Whether one of the last few non-empty lines of an answer ends with a question mark.
pub fn ends_with_question(answer: &str) -> bool {
    answer
        .lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(6)
        .any(|l| l.trim_end().ends_with(['?', '？']))
}

/// The final answer claims a check passed although nothing ran after the last edit, or the
/// agent's own plan still has open steps: the reminder to send (once), else `None`. Decided from
/// the turn's tool calls alone, no model call.
pub fn finish_check(
    answer: &str,
    edited_since_command: bool,
    plan: &[(String, String)],
) -> Option<String> {
    let lower = answer.to_ascii_lowercase();
    let hedged = [
        "not verified",
        "unverified",
        "not been verified",
        "could not run",
        "couldn't run",
        "did not run",
        "didn't run",
        "have not run",
        "haven't run",
        "not run",
        "could not verify",
        "couldn't verify",
        "cannot verify",
        "can't verify",
        "did not verify",
        "didn't verify",
        "haven't verified",
        "have not verified",
        "untested",
        "not tested",
        "didn't test",
        "did not test",
        "haven't tested",
    ]
    .iter()
    .any(|h| lower.contains(h));
    let claims = [
        "tests pass",
        "test passes",
        "tests passed",
        "all tests pass",
        "tests are passing",
        "build passes",
        "build succeeds",
        "verified that",
        "verified it",
        "verified the fix",
        "works now",
        "now works",
        "all green",
    ]
    .iter()
    .any(|c| lower.contains(c));
    if edited_since_command && claims && !hedged {
        return Some("[pipishrimp check] Your answer says it passes or works, but nothing ran after your last edit. Run the relevant test or command now and report its real result (or say plainly that it is unverified). Then write your complete final answer again: it replaces the previous one.".into());
    }
    let open: Vec<&str> = plan
        .iter()
        .filter(|(_, st)| st != "completed")
        .map(|(s, _)| s.as_str())
        .collect();
    if !open.is_empty() {
        return Some(format!(
            "[pipishrimp check] Your plan still has unfinished steps: {}. Finish them, or say which you are skipping and why. Then write your complete final answer again: it replaces the previous one.",
            open.join("; ")
        ));
    }
    None
}

/// `status_update` when the finish check asked for one more step: the answer that follows
/// replaces the one before it.
/// End of the `status_update` that opens an orchestrator continuation turn ("2 agent result(s)
/// delivered to the orchestrator"); clients waiting for that turn key on it.
pub const AGENT_RESULTS_DELIVERED: &str = "delivered to the orchestrator";

/// Start of the `status_update` sent when the model is asked again (the reason follows): the text
/// shown since the last step belonged to the dropped attempt and is replaced by what follows.
pub const MODEL_RETRY_PREFIX: &str = "asking the model again (the text above is replaced): ";

pub const FINISH_CHECK_STATUS: &str = "checking the answer: one more step";

/// `status_update` when the reply shown ended early: it is not the whole answer.
pub const REPLY_CUT_STATUS: &str = "the reply was cut off at the output limit: it is incomplete";
pub const REPLY_BLOCKED_STATUS: &str =
    "the provider refused or filtered the reply: it may be incomplete";
/// `status_update` when a tool call was cut off and the model is told so.
pub const CUT_TOOL_CALL_STATUS: &str =
    "a tool call was cut off at the output limit: asking for smaller parts";
const CUT_TOOL_CALL_NOTE: &str = "[pipishrimp: your last tool call was cut off at the output limit and was not run. Do it in smaller parts: write a large file in several shorter calls.]";
/// Cut tool calls in a row before the turn gives up.
const MAX_CUT_TOOL_CALLS: u32 = 2;

/// `status_update` before the acceptance commands run ahead of a turn (the baseline).
pub const BASELINE_STATUS: &str = "checking the acceptance commands before starting";

/// `status_update` when a `turn.inject` message reached the model.
pub const INJECTED_STATUS: &str = "your message was passed to the agent";
/// `status_update` prefix for `turn.inject` messages the turn ended without: the text follows.
pub const NOT_INJECTED_PREFIX: &str = "not delivered (the turn ended first): ";

/// Starts what the core appends to a stored tool result for the model (messages the user sent
/// meanwhile; in history from older versions also the round-budget note, which is now a message of
/// its own). Clients that re-render stored results strip it with [`strip_round_note`].
pub const ROUND_NOTE_SEP: &str = "\n\n[pipishrimp: ";

/// A stored tool result without the round-budget note the core added for the model.
pub fn strip_round_note(content: &str) -> &str {
    match content.find(ROUND_NOTE_SEP) {
        Some(i) => &content[..i],
        None => content,
    }
}

/// The tool round after which the model is told its budget is running out: about the last fifth,
/// at least two rounds before the end. Short budgets (< 5) get no warning.
fn round_budget_warning_at(max_rounds: u32) -> Option<u32> {
    (max_rounds >= 5).then(|| max_rounds - (max_rounds / 5).max(2))
}

/// Arguments as compact JSON with sorted keys, so `{"a":1, "b":2}` and `{"b":2,"a":1}` match.
fn canonical_args(arguments: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(arguments) {
        Ok(v) => sorted_json(&v).to_string(),
        Err(_) => arguments.trim().to_string(),
    }
}

fn sorted_json(v: &serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Object(m) => {
            let mut keys: Vec<_> = m.keys().collect();
            keys.sort();
            serde_json::Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sorted_json(&m[k])))
                    .collect(),
            )
        }
        serde_json::Value::Array(a) => {
            serde_json::Value::Array(a.iter().map(sorted_json).collect())
        }
        other => other.clone(),
    }
}

/// What the model gets instead of running a call that failed the same way twice already.
fn repeated_failure_message(failures: u32, last_error: &str) -> String {
    let last: String = last_error.chars().take(600).collect();
    format!(
        "Not run: this exact call already failed {failures} times in this turn and nothing was changed since. \
         Last error:\n{last}\n\nDo something different: fix the cause first, change the arguments, or use another tool."
    )
}

#[cfg(test)]
mod guard_tests {
    use super::*;

    #[test]
    fn the_round_note_can_be_stripped_again() {
        let json = r#"{"exit_code":1,"stdout":""}"#;
        let noted = format!("{json}{ROUND_NOTE_SEP}2 tool rounds left in this turn.]");
        assert_eq!(strip_round_note(&noted), json);
        assert_eq!(strip_round_note(json), json);
        assert_eq!(
            strip_round_note("text [pipishrimp: x"),
            "text [pipishrimp: x"
        );
    }

    #[test]
    fn unattended_check_nudges_a_question_only_when_nothing_changed() {
        assert_eq!(
            unattended_check(
                "I could not reproduce it. Please share the failing input.",
                false
            )
            .as_deref(),
            Some(UNATTENDED_REMINDER)
        );
        assert!(
            unattended_check("Would you like me to also add tests?", true).is_none(),
            "a file changed: the question is not a stall"
        );
        assert!(unattended_check("Changed x; assumption: y. Done.", false).is_none());
        // A deliberate stop of a --goal run, and a quoted message far from the end, are not stalls.
        assert!(unattended_check(
            "I need the staging password to continue.\nGOAL BLOCKED: please provide the password",
            false
        )
        .is_none());
        let quoted = format!(
            "The validator says \"Please provide a valid email\".\n{}\nNo change was needed.",
            "Line of analysis.\n".repeat(8)
        );
        assert!(unattended_check(&quoted, false).is_none());
    }

    #[test]
    fn the_finish_check_catches_unrun_claims_and_open_plan_steps() {
        assert!(finish_check("Fixed. All tests pass.", true, &[]).is_some());
        assert!(
            finish_check("Fixed. All tests pass.", false, &[]).is_none(),
            "a command ran after the edit"
        );
        assert!(finish_check("Fixed; tests pass? I could not run them.", true, &[]).is_none());
        assert!(finish_check("Here is the explanation.", true, &[]).is_none());
        assert!(finish_check("Fixed. I haven't verified it.", true, &[]).is_none());
        assert!(
            finish_check(
                "Wrote AGENTS.md with only what I verified in the repo.",
                true,
                &[]
            )
            .is_none(),
            "a bare 'verified' is not a claim that something passes"
        );
        let plan = vec![
            ("read".to_string(), "completed".to_string()),
            ("fix".to_string(), "in_progress".to_string()),
        ];
        let r = finish_check("Done.", false, &plan).unwrap();
        assert!(r.contains("unfinished steps: fix"), "{r}");
        let done = vec![("read".to_string(), "completed".to_string())];
        assert!(finish_check("Done.", false, &done).is_none());
    }

    #[test]
    fn warning_round_is_near_the_end() {
        assert_eq!(round_budget_warning_at(50), Some(40));
        assert_eq!(round_budget_warning_at(10), Some(8));
        assert_eq!(round_budget_warning_at(5), Some(3));
        assert_eq!(round_budget_warning_at(4), None);
    }

    #[test]
    fn argument_order_and_spacing_do_not_matter() {
        assert_eq!(
            canonical_args(r#"{"b": 2, "a": {"y": 1, "x": [1, 2]}}"#),
            canonical_args(r#"{"a":{"x":[1,2],"y":1},"b":2}"#)
        );
        assert_ne!(canonical_args(r#"{"a":1}"#), canonical_args(r#"{"a":2}"#));
        assert_eq!(canonical_args(" not json "), "not json");
    }
}
