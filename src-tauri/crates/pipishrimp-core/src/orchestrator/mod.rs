//! Orchestrator mode (design: docs/design/orchestrator-mode.md).
//!
//! The [`Orchestrator`] hub lives inside the `SessionRuntime`. It owns, per
//! orchestrator session, the worker registry, the advisory write-lock registry,
//! the queue of finished-but-undelivered worker results and the cost ledger.
//! A worker is a child core session (`SessionMeta::parent_session_id`) driven
//! by its own tokio task with its own cancellation token; its events flow under
//! its own session id while `agent_*` / `cost_update` events are delivered under
//! the orchestrator's session id (and therefore live in its replay buffer).
//!
//! * `tools`: [`OrchestratorToolExecutor`], the executor wrapper adding
//!   `spawn_agent` / `wait_agents` / `agent_status` / `cancel_agent`.
//! * `locks`: per-path write locks.
//! * `prompts`: role prompts, allowlists, the `<agent-result>` wrapper.
//! * `pricing`: [`PricingProvider`].

pub mod locks;
pub mod pricing;
pub mod prompts;
pub mod tools;

use crate::external::{self, Found, TaskStatus};
use crate::runtime::{RuntimeError, SessionRuntime, TurnOptions, WeakRuntime};
use crate::traits::SessionMeta;
use locks::{LockRegistry, WorkerLocks};
use pipishrimp_protocol::{
    AgentActivityKind, AgentRole, AgentStatus, AgentSummary, Event, OrchestratorConfig, TokenUsage,
};
pub use pricing::{ModelPrice, PricingProvider, StaticPricing};
use prompts::{cap_summary, result_block, results_message, role_allowlist, role_name};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
pub use tools::OrchestratorToolExecutor;

/// Minimum spacing of `agent_activity` events per agent (<= 4 per second).
pub const ACTIVITY_MIN_INTERVAL: Duration = Duration::from_millis(250);
/// Default cap on automatic continuation turns per user turn.
pub const DEFAULT_MAX_AUTO_CONTINUATIONS: u32 = 8;
/// Default delay that batches near-simultaneous worker finishes into one continuation.
pub const DEFAULT_CONTINUE_DEBOUNCE: Duration = Duration::from_millis(250);
/// Spawns allowed per user turn = `maxConcurrent * SPAWN_FACTOR`.
pub const SPAWN_FACTOR: u32 = 4;
/// How long a cancelled/timed-out worker gets to wind its turn down.
const WIND_DOWN: Duration = Duration::from_secs(5);

struct PendingResult {
    id: String,
    role: AgentRole,
    status: AgentStatus,
    summary: String,
}

struct WState {
    status: AgentStatus,
    finished: bool,
    started_at: Option<Instant>,
    elapsed_ms: u64,
    usage: Option<TokenUsage>,
    cost_usd: Option<f64>,
    last_activity: Option<String>,
    summary: Option<String>,
}

pub(crate) struct Worker {
    id: String,
    role: AgentRole,
    profile: Option<String>,
    model: String,
    task: String,
    session_id: String,
    parent: String,
    cancel: CancellationToken,
    state: Mutex<WState>,
}

impl Worker {
    fn summary(&self) -> AgentSummary {
        let s = self.state.lock().unwrap();
        let elapsed_ms = if s.finished {
            s.elapsed_ms
        } else {
            s.started_at
                .map(|t| t.elapsed().as_millis() as u64)
                .unwrap_or(0)
        };
        AgentSummary {
            agent_id: self.id.clone(),
            parent_session_id: self.parent.clone(),
            session_id: self.session_id.clone(),
            role: self.role,
            model: self.model.clone(),
            task: self.task.clone(),
            profile: self.profile.clone(),
            status: s.status,
            elapsed_ms,
            usage: s.usage.clone(),
            cost_usd: s.cost_usd,
            last_activity: s.last_activity.clone(),
            summary: s.summary.clone(),
        }
    }
    fn is_finished(&self) -> bool {
        self.state.lock().unwrap().finished
    }
}

struct SlotPoolState {
    limit: usize,
    running: usize,
    queue: VecDeque<u64>,
    next_ticket: u64,
}

/// Dynamic FIFO concurrency limiter. Raising the limit wakes queued waiters at
/// once; lowering it lets running holders finish and blocks queued waiters until
/// `running < limit`.
struct SlotPool {
    state: Mutex<SlotPoolState>,
    tick: watch::Sender<u64>,
}

struct SlotPermit {
    pool: Arc<SlotPool>,
}

impl Drop for SlotPermit {
    fn drop(&mut self) {
        let wake = {
            let mut s = self.pool.state.lock().unwrap();
            s.running = s.running.saturating_sub(1);
            s.running < s.limit && !s.queue.is_empty()
        };
        if wake {
            self.pool.notify();
        }
    }
}

struct SlotTicket {
    pool: Arc<SlotPool>,
    ticket: u64,
    armed: bool,
}

impl Drop for SlotTicket {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let wake = {
            let mut s = self.pool.state.lock().unwrap();
            let was_front = s.queue.front() == Some(&self.ticket);
            s.queue.retain(|&t| t != self.ticket);
            was_front && s.running < s.limit && !s.queue.is_empty()
        };
        if wake {
            self.pool.notify();
        }
    }
}

enum SlotGrant {
    Permit(SlotPermit),
    Ticket(SlotTicket),
}

impl SlotPool {
    fn new(limit: usize) -> Arc<Self> {
        let (tick, _) = watch::channel(0);
        Arc::new(Self {
            state: Mutex::new(SlotPoolState {
                limit,
                running: 0,
                queue: VecDeque::new(),
                next_ticket: 0,
            }),
            tick,
        })
    }

    fn notify(&self) {
        self.tick.send_modify(|v| *v = v.wrapping_add(1));
    }

    fn set_limit(&self, limit: usize) {
        let wake = {
            let mut s = self.state.lock().unwrap();
            s.limit = limit;
            s.running < s.limit && !s.queue.is_empty()
        };
        if wake {
            self.notify();
        }
    }

    fn reserve(self: &Arc<Self>) -> SlotGrant {
        let mut s = self.state.lock().unwrap();
        if s.running < s.limit && s.queue.is_empty() {
            s.running += 1;
            SlotGrant::Permit(SlotPermit { pool: self.clone() })
        } else {
            let ticket = s.next_ticket;
            s.next_ticket = s.next_ticket.wrapping_add(1);
            s.queue.push_back(ticket);
            SlotGrant::Ticket(SlotTicket {
                pool: self.clone(),
                ticket,
                armed: true,
            })
        }
    }

    async fn wait(mut ticket: SlotTicket, cancel: &CancellationToken) -> Option<SlotPermit> {
        let pool = ticket.pool.clone();
        let mut rx = pool.tick.subscribe();
        loop {
            // Mark the current tick before checking state so no update is missed.
            rx.borrow_and_update();
            let acquired = {
                let mut s = pool.state.lock().unwrap();
                if s.running < s.limit && s.queue.front() == Some(&ticket.ticket) {
                    s.queue.pop_front();
                    s.running += 1;
                    ticket.armed = false;
                    Some(s.running < s.limit && !s.queue.is_empty())
                } else {
                    None
                }
            };
            if let Some(wake) = acquired {
                if wake {
                    pool.notify();
                }
                return Some(SlotPermit { pool });
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return None,
                r = rx.changed() => {
                    if r.is_err() {
                        return None;
                    }
                }
            }
        }
    }
}

struct OrchSession {
    enabled: bool,
    config: OrchestratorConfig,
    /// Options of the latest user turn: workers and continuation turns inherit them.
    options: TurnOptions,
    orch_model: Option<String>,
    base_system: Option<String>,
    pool: Arc<SlotPool>,
    locks: Arc<LockRegistry>,
    agents: Vec<String>,
    pending: VecDeque<PendingResult>,
    spawned_this_user_turn: u32,
    continuations: u32,
    limit_notified: bool,
    cancelled: bool,
    orchestrator_usd: f64,
    workers_usd: f64,
    saved_usd: f64,
    saved_priced: u32,
    saved_unknown: u32,
}

#[derive(Default)]
struct HubState {
    sessions: HashMap<String, OrchSession>,
    workers: HashMap<String, Arc<Worker>>,
    by_session: HashMap<String, Arc<Worker>>,
    next_id: u64,
}

/// Result of a `wait_agents` call.
pub(crate) struct WaitOutcome {
    pub finished: Vec<(String, AgentRole, AgentStatus, String)>,
    pub still_running: Vec<String>,
    pub timed_out: bool,
    pub cancelled: bool,
}

pub struct Orchestrator {
    rt: OnceLock<WeakRuntime>,
    state: Mutex<HubState>,
    pricing: RwLock<Option<Arc<dyn PricingProvider>>>,
    tick: watch::Sender<u64>,
    max_auto_continuations: Mutex<u32>,
    debounce: Mutex<Duration>,
}

pub(crate) struct SpawnArgs {
    /// Explicit role argument; `None` only when `profile` supplies it.
    pub role: Option<AgentRole>,
    pub profile: Option<String>,
    pub task: String,
    pub context: Vec<String>,
    pub model: Option<String>,
}

impl Orchestrator {
    pub(crate) fn new(max_auto_continuations: u32, debounce: Duration) -> Arc<Self> {
        let (tick, _) = watch::channel(0);
        Arc::new(Self {
            rt: OnceLock::new(),
            state: Mutex::new(HubState::default()),
            pricing: RwLock::new(None),
            tick,
            max_auto_continuations: Mutex::new(max_auto_continuations),
            debounce: Mutex::new(debounce),
        })
    }

    pub(crate) fn bind(&self, rt: WeakRuntime) {
        let _ = self.rt.set(rt);
    }

    fn rt(&self) -> Option<SessionRuntime> {
        self.rt.get().and_then(|w| w.upgrade())
    }

    pub fn set_pricing(&self, p: Arc<dyn PricingProvider>) {
        *self.pricing.write().unwrap() = Some(p);
    }

    fn price(&self, model: Option<&str>) -> Option<ModelPrice> {
        let model = model.filter(|m| !m.is_empty())?;
        self.pricing.read().unwrap().as_ref()?.price(model)
    }

    fn bump(&self) {
        self.tick.send_modify(|v| *v += 1);
    }

    // ------------------------------------------------------------ queries

    pub(crate) fn is_enabled(&self, sid: &str) -> bool {
        let st = self.state.lock().unwrap();
        !st.by_session.contains_key(sid) && st.sessions.get(sid).is_some_and(|s| s.enabled)
    }

    pub(crate) fn is_worker(&self, sid: &str) -> bool {
        self.state.lock().unwrap().by_session.contains_key(sid)
    }

    pub(crate) fn worker_for_session(&self, sid: &str) -> Option<Arc<Worker>> {
        self.state.lock().unwrap().by_session.get(sid).cloned()
    }

    /// The orchestrator session a worker session belongs to.
    pub(crate) fn parent_of(&self, sid: &str) -> Option<String> {
        self.worker_for_session(sid).map(|w| w.parent.clone())
    }

    pub(crate) fn locks_for(&self, parent: &str) -> Option<Arc<LockRegistry>> {
        self.state
            .lock()
            .unwrap()
            .sessions
            .get(parent)
            .map(|s| s.locks.clone())
    }

    /// Snapshots of the workers spawned by `sid`, in spawn order.
    pub fn list(&self, sid: &str) -> Vec<AgentSummary> {
        let st = self.state.lock().unwrap();
        st.sessions
            .get(sid)
            .map(|s| {
                s.agents
                    .iter()
                    .filter_map(|id| st.workers.get(id))
                    .map(|w| w.summary())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn summary_of(&self, sid: &str, agent_id: &str) -> Option<AgentSummary> {
        let st = self.state.lock().unwrap();
        st.workers
            .get(agent_id)
            .filter(|w| w.parent == sid)
            .map(|w| w.summary())
    }

    // -------------------------------------------------------- turn hooks

    /// Called at the start of every turn. Returns whether orchestrator mode is
    /// active for it (never for worker sessions).
    pub(crate) fn begin_turn(
        &self,
        sid: &str,
        options: &TurnOptions,
        orch_model: Option<String>,
        base_system: Option<String>,
    ) -> bool {
        let mut st = self.state.lock().unwrap();
        if st.by_session.contains_key(sid) {
            return false;
        }
        let Some(cfg) = options.orchestrator.clone().filter(|c| c.enabled) else {
            if let Some(s) = st.sessions.get_mut(sid) {
                s.enabled = false;
            }
            return false;
        };
        let s = st
            .sessions
            .entry(sid.to_string())
            .or_insert_with(|| OrchSession {
                enabled: true,
                config: cfg.clone(),
                options: options.clone(),
                orch_model: None,
                base_system: None,
                pool: SlotPool::new(cfg.max_concurrent as usize),
                locks: LockRegistry::new(),
                agents: vec![],
                pending: VecDeque::new(),
                spawned_this_user_turn: 0,
                continuations: 0,
                limit_notified: false,
                cancelled: false,
                orchestrator_usd: 0.0,
                workers_usd: 0.0,
                saved_usd: 0.0,
                saved_priced: 0,
                saved_unknown: 0,
            });
        s.enabled = true;
        if s.config.max_concurrent != cfg.max_concurrent {
            // Update the shared pool in place so running and queued workers follow the new limit.
            s.pool.set_limit(cfg.max_concurrent as usize);
        }
        s.config = cfg;
        s.orch_model = orch_model;
        s.base_system = base_system;
        if !options.continuation {
            let mut o = options.clone();
            o.completion = None;
            o.images.clear();
            s.options = o;
            s.spawned_this_user_turn = 0;
            s.continuations = 0;
            s.limit_notified = false;
            s.cancelled = false;
        }
        true
    }

    /// Wait until no worker of `sid` is running. `false`: `cancel` fired first.
    pub(crate) async fn wait_idle(&self, sid: &str, cancel: &CancellationToken) -> bool {
        let mut rx = self.tick.subscribe();
        loop {
            rx.borrow_and_update();
            if self
                .list(sid)
                .iter()
                .all(|a| a.status != AgentStatus::Running)
            {
                return true;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return false,
                r = rx.changed() => {
                    if r.is_err() {
                        return false;
                    }
                }
            }
        }
    }

    /// Drain undelivered worker results into one model-facing message.
    pub(crate) fn take_results_message(&self, sid: &str) -> Option<(String, usize)> {
        let mut st = self.state.lock().unwrap();
        let s = st.sessions.get_mut(sid)?;
        if s.pending.is_empty() {
            return None;
        }
        let blocks: Vec<String> = s
            .pending
            .drain(..)
            .map(|p| result_block(&p.id, p.role, p.status, &p.summary))
            .collect();
        Some((results_message(&blocks), blocks.len()))
    }

    /// Orchestrator turn finished: account its spend and emit `cost_update`.
    pub(crate) fn record_orchestrator_turn(
        &self,
        sid: &str,
        usage: &TokenUsage,
        resolved_model: Option<&str>,
    ) {
        let price = self
            .price(usage.model.as_deref())
            .or_else(|| self.price(resolved_model));
        {
            let mut st = self.state.lock().unwrap();
            let Some(s) = st.sessions.get_mut(sid) else {
                return;
            };
            if let Some(p) = price {
                s.orchestrator_usd += p.usage_cost_usd(usage);
            }
        }
        self.emit_cost(sid);
    }

    fn emit_cost(&self, sid: &str) {
        let Some(rt) = self.rt() else { return };
        let ev = {
            let st = self.state.lock().unwrap();
            let Some(s) = st.sessions.get(sid) else {
                return;
            };
            Event::CostUpdate {
                orchestrator_usd: s.orchestrator_usd,
                workers_usd: s.workers_usd,
                saved_estimate_usd: (s.saved_unknown == 0 && s.saved_priced > 0)
                    .then_some(s.saved_usd),
            }
        };
        rt.emit_to(sid, None, ev);
    }

    // ------------------------------------------------------- continuation

    /// Orchestrator mode was switched off: running workers carry on, but their results wait for
    /// the next message. The next turn with the mode on restores the setting.
    pub(crate) fn stop_auto_continue(&self) {
        for s in self.state.lock().unwrap().sessions.values_mut() {
            s.config.auto_continue = false;
        }
    }

    /// After an orchestrator turn: start a continuation turn when results are
    /// waiting, the loop guard allows it and the session was not cancelled.
    pub(crate) async fn maybe_continue(&self, sid: &str) {
        let Some(rt) = self.rt() else { return };
        let max = *self.max_auto_continuations.lock().unwrap();
        let opts = {
            let mut st = self.state.lock().unwrap();
            let Some(s) = st.sessions.get_mut(sid) else {
                return;
            };
            if !s.enabled || !s.config.auto_continue || s.cancelled || s.pending.is_empty() {
                return;
            }
            if s.continuations >= max {
                if !s.limit_notified {
                    s.limit_notified = true;
                    drop(st);
                    rt.emit_to(
                        sid,
                        None,
                        Event::StatusUpdate {
                            message: format!(
                                "agent results are waiting but the automatic continuation limit ({max}) for this turn was reached; they will be delivered with your next message"
                            ),
                        },
                    );
                }
                return;
            }
            let mut o = s.options.clone();
            o.continuation = true;
            o.completion = None;
            o.images.clear();
            s.continuations += 1;
            o
        };
        match rt.send_turn(sid, "", opts).await {
            Ok(_) => {}
            Err(_) => {
                // Busy (a turn, compaction or undo holds the slot and will call
                // maybe_continue when done) or failed/gone: undo the count.
                let mut st = self.state.lock().unwrap();
                if let Some(s) = st.sessions.get_mut(sid) {
                    s.continuations = s.continuations.saturating_sub(1);
                }
            }
        }
    }

    fn schedule_continue(self: &Arc<Self>, sid: String) {
        let hub = self.clone();
        let delay = *self.debounce.lock().unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            hub.maybe_continue(&sid).await;
        });
    }

    // ------------------------------------------------------- cancellation

    /// Cancel every unfinished worker of `sid`. `user` = the user cancelled the
    /// orchestrator: also suppresses auto-continuation until the next user turn.
    pub(crate) fn cancel_session(&self, sid: &str, user: bool) -> usize {
        let mut st = self.state.lock().unwrap();
        let ids: Vec<String> = match st.sessions.get_mut(sid) {
            Some(s) => {
                if user {
                    s.cancelled = true;
                }
                s.agents.clone()
            }
            None => return 0,
        };
        let mut n = 0;
        for id in ids {
            if let Some(w) = st.workers.get(&id) {
                if !w.is_finished() {
                    w.cancel.cancel();
                    n += 1;
                }
            }
        }
        n
    }

    pub(crate) fn cancel_all(&self) {
        let sids: Vec<String> = self
            .state
            .lock()
            .unwrap()
            .sessions
            .keys()
            .cloned()
            .collect();
        for sid in sids {
            self.cancel_session(&sid, true);
        }
    }

    /// Cancel one worker. `owner`: only if it belongs to that session.
    pub fn cancel_agent(&self, agent_id: &str, owner: Option<&str>) -> bool {
        let st = self.state.lock().unwrap();
        match st.workers.get(agent_id) {
            Some(w) if owner.is_none_or(|o| o == w.parent) && !w.is_finished() => {
                w.cancel.cancel();
                true
            }
            _ => false,
        }
    }

    // --------------------------------------------------------------- spawn

    pub(crate) async fn spawn(
        self: &Arc<Self>,
        parent: &str,
        turn_id: &str,
        work_dir: Option<String>,
        turn_cancel: &CancellationToken,
        args: SpawnArgs,
    ) -> Result<(String, bool), String> {
        let rt = self.rt().ok_or("runtime is shutting down")?;
        // Reserve under the lock: caps, id, model, inherited options.
        let (
            id,
            cfg,
            options,
            orch_model,
            base_system,
            pool,
            locks,
            model_str,
            role,
            profile_prompt,
            profile_agent,
        ) = {
            let mut guard = self.state.lock().unwrap();
            let st = &mut *guard;
            let s = st
                .sessions
                .get_mut(parent)
                .filter(|s| s.enabled)
                .ok_or("orchestrator mode is not enabled for this session")?;
            let limit = s.config.max_concurrent * SPAWN_FACTOR;
            if s.spawned_this_user_turn >= limit {
                return Err(format!(
                    "spawn limit reached: at most {limit} workers (maxConcurrent x {SPAWN_FACTOR}) per user turn. Wait for the running workers (their results arrive automatically, or call wait_agents) and synthesize instead of spawning more."
                ));
            }
            let profile = match args.profile.as_deref() {
                None => None,
                Some(name) => Some(s.config.worker_profiles.get(name).ok_or_else(|| {
                    let names: Vec<&str> = s
                        .config
                        .worker_profiles
                        .keys()
                        .map(|k| k.as_str())
                        .collect();
                    if names.is_empty() {
                        format!(
                            "spawn_agent: unknown profile '{name}' (no profiles are configured)"
                        )
                    } else {
                        format!(
                            "spawn_agent: unknown profile '{name}' (valid profiles: {})",
                            names.join(", ")
                        )
                    }
                })?),
            };
            let role = match (args.role, profile) {
                (Some(r), Some(p)) if r != p.role => {
                    return Err(format!(
                        "spawn_agent: profile '{}' has role {}, which conflicts with the role argument {}; omit 'role' when using a profile",
                        args.profile.as_deref().unwrap_or_default(),
                        role_name(p.role),
                        role_name(r)
                    ))
                }
                (_, Some(p)) => p.role,
                (Some(r), None) => r,
                (None, None) => return Err("spawn_agent: 'role' is required (or pass 'profile')".into()),
            };
            let profile_model = profile.and_then(|p| p.model.clone());
            let profile_prompt = profile.and_then(|p| p.prompt.clone());
            let model = args
                .model
                .clone()
                .filter(|m| !m.trim().is_empty())
                .or(profile_model)
                .or_else(|| s.config.worker_models.get(role_name(role)).cloned())
                .or_else(|| s.config.default_worker_model.clone())
                .or_else(|| s.orch_model.clone());
            // The worker is another coding agent when the profile says so (`agent`), or when the
            // model chosen for it reads `agent:<name>` (the panel and `workerModels` write that).
            // Whether a worker is an external agent is the user's choice (`/orchestrate`, config),
            // never the main agent's: it would start a tool with no permission limits.
            if args
                .model
                .as_deref()
                .is_some_and(|m| external::parse_agent_model(m.trim()).is_some())
            {
                return Err(
                    "spawn_agent: external agents (agent:<name>) are chosen by the user in /orchestrate, not with the model argument; omit model to use what the user configured"
                        .to_string(),
                );
            }
            // `agent:<name>:<model>`, or a profile's `model` next to its `agent`, is the model the
            // tool itself runs with; without one it uses its own default. The main agent's model
            // argument names one of our models, so it is never passed on to an external tool.
            let agent_choice: Option<(String, Option<String>)> =
                match profile.and_then(|p| p.agent.clone()) {
                    Some(name) => Some((name, profile.and_then(|p| p.model.clone()))),
                    None => model
                        .as_deref()
                        .and_then(external::parse_agent_model)
                        .map(|(name, m)| (name.to_string(), m.map(str::to_string))),
                };
            let profile_agent = match agent_choice {
                None => None,
                Some((name, agent_model)) => {
                    let path = std::env::var_os("PATH").unwrap_or_default();
                    Some(
                        external::scan(&path)
                            .into_iter()
                            .find(|f| f.agent.binary == name)
                            .filter(|f| f.agent.unattended.is_some())
                            .ok_or_else(|| {
                                format!(
                                    "spawn_agent: the external agent '{name}' is not installed here or has no verified unattended mode (see `pipishrimp agents`)"
                                )
                            })
                            .map(|f| (f, agent_model))?,
                    )
                }
            };
            let model = if profile_agent.is_some() { None } else { model };
            s.spawned_this_user_turn += 1;
            let cfg = s.config.clone();
            let options = s.options.clone();
            let orch_model = s.orch_model.clone();
            let base_system = s.base_system.clone();
            let pool = s.pool.clone();
            let locks = s.locks.clone();
            st.next_id += 1;
            let id = format!("a{}", st.next_id);
            (
                id,
                cfg,
                options,
                orch_model,
                base_system,
                pool,
                locks,
                model,
                role,
                profile_prompt,
                profile_agent,
            )
        };

        let title = format!(
            "agent {id} ({}): {}",
            args.profile.as_deref().unwrap_or_else(|| role_name(role)),
            first_line(&args.task, 60)
        );
        let meta: SessionMeta = rt
            .create_child_session(parent, title, work_dir.clone(), model_str.clone())
            .await
            .map_err(|e: RuntimeError| format!("could not create worker session: {e}"))?;
        if turn_cancel.is_cancelled() {
            return Err("the orchestrator turn was cancelled".into());
        }
        let worker = Arc::new(Worker {
            id: id.clone(),
            role,
            profile: args.profile.clone(),
            model: match &profile_agent {
                Some((f, Some(m))) => format!("external: {} · {m}", f.agent.binary),
                Some((f, None)) => format!("external: {}", f.agent.binary),
                None => model_str
                    .clone()
                    .or(orch_model.clone())
                    .unwrap_or_else(|| "default".into()),
            },
            task: args.task.clone(),
            session_id: meta.id.clone(),
            parent: parent.to_string(),
            cancel: CancellationToken::new(),
            state: Mutex::new(WState {
                status: AgentStatus::Running,
                finished: false,
                started_at: None,
                elapsed_ms: 0,
                usage: None,
                cost_usd: None,
                last_activity: None,
                summary: None,
            }),
        });
        {
            let mut st = self.state.lock().unwrap();
            if st.sessions.get(parent).is_none_or(|s| s.cancelled) {
                return Err("the orchestrator session was cancelled".into());
            }
            st.workers.insert(id.clone(), worker.clone());
            st.by_session.insert(meta.id.clone(), worker.clone());
            if let Some(s) = st.sessions.get_mut(parent) {
                s.agents.push(id.clone());
            }
        }
        rt.emit_to(
            parent,
            Some(turn_id.to_string()),
            Event::AgentStarted {
                agent_id: id.clone(),
                parent_session_id: parent.to_string(),
                agent_session_id: meta.id.clone(),
                role,
                model: worker.model.clone(),
                task: args.task.clone(),
                profile: args.profile.clone(),
            },
        );
        // Reserve a slot or FIFO queue ticket now so slots go out in spawn order.
        let slot = pool.reserve();
        let queued_hint = matches!(slot, SlotGrant::Ticket(_));
        let hub = self.clone();
        let job = WorkerJob {
            slot,
            worker,
            cfg,
            options,
            base_system,
            model: model_str,
            profile_prompt,
            context: args.context,
            locks,
            external: profile_agent,
            work_dir,
        };
        tokio::spawn(async move { hub.supervise(rt, job).await });
        Ok((id, queued_hint))
    }

    // -------------------------------------------------------------- worker

    /// Runs the worker in a child task so a panic still ends in a clean
    /// `failed` result (and, via RAII, released locks).
    async fn supervise(self: Arc<Self>, rt: SessionRuntime, job: WorkerJob) {
        let worker = job.worker.clone();
        let hub = self.clone();
        let handle = tokio::spawn(async move { hub.run_worker(rt, job).await });
        let (status, summary) = match handle.await {
            Ok(r) => r,
            Err(e) => (AgentStatus::Failed, format!("worker crashed: {e}")),
        };
        self.finish(&worker, status, summary);
    }

    async fn run_worker(&self, rt: SessionRuntime, job: WorkerJob) -> (AgentStatus, String) {
        let WorkerJob {
            slot,
            worker,
            cfg,
            options,
            base_system,
            model,
            profile_prompt,
            context,
            locks,
            external,
            work_dir,
        } = job;
        let w = worker.clone();
        let mut throttle = Throttle::new(&rt, &w);
        let _permit = match slot {
            SlotGrant::Permit(p) => p,
            SlotGrant::Ticket(ticket) => {
                throttle.force(AgentActivityKind::Status, "queued");
                match SlotPool::wait(ticket, &w.cancel).await {
                    Some(p) => p,
                    None => return (AgentStatus::Cancelled, "cancelled before it started".into()),
                }
            }
        };
        let _locks = WorkerLocks::new(locks, w.id.clone());
        w.state.lock().unwrap().started_at = Some(Instant::now());
        throttle.offer(AgentActivityKind::Status, "started".into());

        if let Some((found, agent_model)) = external {
            let mut message = prompts::worker_user_message(&w.task, &context);
            if let Some(extra) = profile_prompt.as_deref().filter(|t| !t.trim().is_empty()) {
                message = format!("{}\n\n{message}", extra.trim());
            }
            throttle.force(
                AgentActivityKind::Status,
                &format!("running {} in an isolated worktree", found.agent.binary),
            );
            return self
                .run_external(
                    &w,
                    found,
                    agent_model,
                    message,
                    work_dir,
                    Duration::from_secs(cfg.worker_timeout_secs),
                )
                .await;
        }

        let mut rx = rt.subscribe();
        let topts = TurnOptions {
            model,
            permission_mode: Some(
                options
                    .permission_mode
                    .unwrap_or(rt.config().default_permission_mode),
            ),
            completion: None,
            system_prompt: Some(prompts::worker_system_prompt(
                w.role,
                base_system.as_deref(),
                w.profile.as_deref().zip(profile_prompt.as_deref()),
            )),
            // The suffix (the desktop's persona, `run --append-system-prompt`) is the main
            // agent's alone, by design.
            system_prompt_suffix: None,
            allowed_tools: role_allowlist(w.role),
            max_tool_rounds: Some(cfg.worker_max_tool_rounds),
            provider: options.provider.clone(),
            path_rewrites: options.path_rewrites.clone(),
            tool_gate: options.tool_gate,
            context_window: options.context_window,
            effort: options.effort.clone(),
            orchestrator: None,
            continuation: false,
            images: vec![],
            unattended: false,
        };
        let message = prompts::worker_user_message(&w.task, &context);
        if let Err(e) = rt.send_turn(&w.session_id, &message, topts).await {
            return (
                AgentStatus::Failed,
                format!("could not start the worker turn: {e}"),
            );
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(cfg.worker_timeout_secs);
        let mut grace_deadline = deadline;
        let mut ticker = tokio::time::interval(ACTIVITY_MIN_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut fold = Fold::default();
        let mut forced: Option<AgentStatus> = None;
        let outcome: Option<Terminal> = loop {
            tokio::select! {
                _ = w.cancel.cancelled(), if forced.is_none() => {
                    forced = Some(AgentStatus::Cancelled);
                    rt.cancel_turn(&w.session_id, None);
                    grace_deadline = tokio::time::Instant::now() + WIND_DOWN;
                }
                _ = tokio::time::sleep_until(deadline), if forced.is_none() => {
                    forced = Some(AgentStatus::TimedOut);
                    rt.cancel_turn(&w.session_id, None);
                    grace_deadline = tokio::time::Instant::now() + WIND_DOWN;
                }
                _ = tokio::time::sleep_until(grace_deadline), if forced.is_some() => break None,
                _ = ticker.tick() => throttle.flush(),
                ev = rx.recv() => match ev {
                    Ok(env) if env.session_id == w.session_id => {
                        if let Some(line) = fold.feed(&env.event) {
                            throttle.offer(line.0, line.1);
                        }
                        if let Some(t) = fold.terminal.clone() { break Some(t); }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        fold = Fold::default();
                        if let Ok(rep) = rt.replay(&w.session_id, 0) {
                            for e in &rep.events { fold.feed(&e.event); }
                        }
                        if let Some(t) = fold.terminal.clone() { break Some(t); }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break None,
                },
            }
        };
        throttle.flush_final();

        let usage = rt.last_turn_usage(&w.session_id);
        self.set_usage(&w, usage);
        let partial = fold.final_text();
        // A cancelled turn still ends with `turn_complete`. When the cancel reached the turn before
        // the worker's own cancel branch was polled (both are ready at the same time and `select!`
        // picks randomly), the cancel announcement in the stream is the reliable signal.
        let forced = match (forced, &outcome) {
            (None, Some(Terminal::Done)) if fold.saw_cancelled || w.cancel.is_cancelled() => {
                Some(AgentStatus::Cancelled)
            }
            (f, _) => f,
        };
        match (forced, outcome) {
            (Some(AgentStatus::TimedOut), _) => (
                AgentStatus::TimedOut,
                with_partial(
                    &format!(
                        "Timed out after {}s and was stopped.",
                        cfg.worker_timeout_secs
                    ),
                    &partial,
                ),
            ),
            (Some(_), _) => (AgentStatus::Cancelled, with_partial("Cancelled.", &partial)),
            (None, Some(Terminal::Done)) => {
                let mut report = if partial.trim().is_empty() {
                    "(the worker finished without a final message)".to_string()
                } else {
                    partial
                };
                // In front: a long summary loses its end.
                if let Some(why) = fold.stopped {
                    report = format!("[pipishrimp: {why}]\n{report}");
                }
                (AgentStatus::Done, report)
            }
            (None, Some(Terminal::Failed(e))) => (
                AgentStatus::Failed,
                with_partial(&format!("Worker failed: {e}"), &partial),
            ),
            (None, None) => (
                AgentStatus::Failed,
                with_partial("Worker ended unexpectedly (event stream closed).", &partial),
            ),
        }
    }

    /// A worker that is another coding agent (`claude`, `agy`, ...): started as a child process in a
    /// git worktree of the working folder, stopped on cancel or timeout. Its final words and where
    /// its changes are (a branch) come back as the summary; its cost is unknown (it may be a
    /// subscription), so no usage is recorded.
    async fn run_external(
        &self,
        w: &Arc<Worker>,
        found: Found,
        agent_model: Option<String>,
        message: String,
        work_dir: Option<String>,
        limit: Duration,
    ) -> (AgentStatus, String) {
        let dir = work_dir
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let mut handle = tokio::task::spawn_blocking(move || {
            external::run_task(&found, &message, agent_model.as_deref(), &dir, limit, &flag)
        });
        let joined = tokio::select! {
            r = &mut handle => r,
            _ = w.cancel.cancelled() => {
                stop.store(true, AtomicOrdering::Relaxed);
                (&mut handle).await
            }
        };
        match joined {
            Ok(r) => {
                let status = match r.status {
                    TaskStatus::Done => AgentStatus::Done,
                    TaskStatus::Failed => AgentStatus::Failed,
                    TaskStatus::TimedOut => AgentStatus::TimedOut,
                    TaskStatus::Cancelled => AgentStatus::Cancelled,
                };
                (status, r.summary)
            }
            Err(e) => (
                AgentStatus::Failed,
                format!("the external agent runner crashed: {e}"),
            ),
        }
    }

    fn set_usage(&self, w: &Worker, usage: TokenUsage) {
        let tokens = usage.input_tokens + usage.output_tokens;
        let price = self
            .price(usage.model.as_deref())
            .or_else(|| self.price(Some(&w.model)));
        let mut s = w.state.lock().unwrap();
        if tokens > 0 {
            s.cost_usd = price.map(|p| p.usage_cost_usd(&usage));
            s.usage = Some(usage);
        }
    }

    /// Terminal bookkeeping: status, summary, `agent_finished`, queued result,
    /// cost ledger + `cost_update`, waiter wake-up, auto-continuation.
    fn finish(self: &Arc<Self>, w: &Arc<Worker>, status: AgentStatus, summary: String) {
        let summary = cap_summary(&summary);
        let parent = w.parent.clone();
        // Take the hub lock before the worker lock (the order `list`, `cancel_session`
        // and `wait` use) so observers never see `finished` without the pending result.
        let (usage, cost, elapsed_ms) = {
            let mut st = self.state.lock().unwrap();
            let orch_price = st
                .sessions
                .get(&parent)
                .and_then(|s| s.orch_model.clone())
                .and_then(|m| self.price(Some(&m)));
            let mut ws = w.state.lock().unwrap();
            if ws.finished {
                return;
            }
            ws.finished = true;
            ws.status = status;
            ws.summary = Some(summary.clone());
            ws.elapsed_ms = ws
                .started_at
                .map(|t| t.elapsed().as_millis() as u64)
                .unwrap_or(0);
            let out = (ws.usage.clone(), ws.cost_usd, ws.elapsed_ms);
            if let Some(s) = st.sessions.get_mut(&parent) {
                s.pending.push_back(PendingResult {
                    id: w.id.clone(),
                    role: w.role,
                    status,
                    summary: summary.clone(),
                });
                if let Some(u) = &out.0 {
                    match (out.1, orch_price) {
                        (Some(c), Some(op)) => {
                            s.workers_usd += c;
                            s.saved_usd += op.usage_cost_usd(u) - c;
                            s.saved_priced += 1;
                        }
                        (c, _) => {
                            s.workers_usd += c.unwrap_or(0.0);
                            s.saved_unknown += 1;
                        }
                    }
                }
            }
            out
        };
        if let Some(rt) = self.rt() {
            rt.emit_to(
                &parent,
                None,
                Event::AgentFinished {
                    agent_id: w.id.clone(),
                    status,
                    summary,
                    usage,
                    cost_usd: cost,
                    elapsed_ms,
                },
            );
        }
        self.emit_cost(&parent);
        self.bump();
        self.schedule_continue(parent);
    }

    // ---------------------------------------------------------------- wait

    /// Block until the requested workers (default: all of the session's
    /// unfinished ones) finished, `timeout` elapsed or `cancel` fired. Delivered
    /// summaries are removed from the pending queue so they are not injected twice.
    pub(crate) async fn wait(
        &self,
        sid: &str,
        ids: Option<Vec<String>>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<WaitOutcome, String> {
        let targets: Vec<Arc<Worker>> = {
            let st = self.state.lock().unwrap();
            let s = st
                .sessions
                .get(sid)
                .ok_or("no agents were spawned in this session")?;
            match &ids {
                Some(list) => {
                    let mut v = vec![];
                    for id in list {
                        match st.workers.get(id).filter(|w| w.parent == sid) {
                            Some(w) => v.push(w.clone()),
                            None => return Err(format!("unknown agent id '{id}'")),
                        }
                    }
                    v
                }
                None => s
                    .agents
                    .iter()
                    .filter_map(|id| st.workers.get(id))
                    .filter(|w| !w.is_finished() || s.pending.iter().any(|p| p.id == w.id))
                    .cloned()
                    .collect(),
            }
        };
        let mut rx = self.tick.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        let mut timed_out = false;
        let mut cancelled = false;
        loop {
            rx.borrow_and_update();
            if targets.iter().all(|w| w.is_finished()) {
                break;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => { cancelled = true; break; }
                _ = tokio::time::sleep_until(deadline) => { timed_out = true; break; }
                r = rx.changed() => { if r.is_err() { break; } }
            }
        }
        let (finished, still) = {
            let mut st = self.state.lock().unwrap();
            let mut finished = vec![];
            let mut still = vec![];
            for w in &targets {
                let s = w.state.lock().unwrap();
                if s.finished {
                    finished.push((
                        w.id.clone(),
                        w.role,
                        s.status,
                        s.summary.clone().unwrap_or_default(),
                    ));
                } else {
                    still.push(w.id.clone());
                }
            }
            if !finished.is_empty() {
                if let Some(s) = st.sessions.get_mut(sid) {
                    s.pending.retain(|p| !finished.iter().any(|f| f.0 == p.id));
                }
            }
            (finished, still)
        };
        Ok(WaitOutcome {
            finished,
            still_running: still,
            timed_out,
            cancelled,
        })
    }
}

struct WorkerJob {
    slot: SlotGrant,
    worker: Arc<Worker>,
    cfg: OrchestratorConfig,
    options: TurnOptions,
    base_system: Option<String>,
    model: Option<String>,
    profile_prompt: Option<String>,
    context: Vec<String>,
    locks: Arc<LockRegistry>,
    /// Set when the worker is another coding agent instead of a model (and the model it runs with).
    external: Option<(Found, Option<String>)>,
    work_dir: Option<String>,
}

fn first_line(s: &str, max: usize) -> String {
    let l = s.lines().next().unwrap_or("").trim();
    if l.chars().count() <= max {
        l.to_string()
    } else {
        format!("{}…", l.chars().take(max).collect::<String>())
    }
}

fn with_partial(head: &str, partial: &str) -> String {
    if partial.trim().is_empty() {
        head.to_string()
    } else {
        format!("{head}\nLast message before it ended:\n{partial}")
    }
}

// ------------------------------------------------------------- event folding

#[derive(Clone, Debug)]
enum Terminal {
    Done,
    Failed(String),
}

/// Folds a worker session's events into its final text, a one-line activity
/// feed and the terminal outcome.
#[derive(Default)]
struct Fold {
    buf: String,
    terminal: Option<Terminal>,
    /// The turn announced it was cancelled (the status precedes its `turn_complete`).
    saw_cancelled: bool,
    /// Why the latest reply ended early, if it did.
    stopped: Option<&'static str>,
}

impl Fold {
    fn feed(&mut self, ev: &Event) -> Option<(AgentActivityKind, String)> {
        match ev {
            Event::TextDelta { content } => {
                self.buf.push_str(content);
                let line = self.buf.trim_end().lines().last().unwrap_or("").trim();
                if line.is_empty() {
                    None
                } else {
                    Some((AgentActivityKind::Text, snippet(line, 80)))
                }
            }
            Event::ToolCall { tool } => {
                self.buf.clear();
                self.stopped = None;
                Some((
                    AgentActivityKind::Tool,
                    tool_line(&tool.name, &tool.arguments),
                ))
            }
            Event::ToolResult { .. } => {
                self.buf.clear();
                self.stopped = None;
                None
            }
            Event::StatusUpdate { message } => {
                if message == crate::runtime::TURN_CANCELLED_MESSAGE {
                    self.saw_cancelled = true;
                }
                // The model was asked again, or the finish check asked for a new final answer:
                // the text since the last step is replaced by what follows.
                if message.starts_with(crate::runtime::MODEL_RETRY_PREFIX)
                    || message == crate::runtime::FINISH_CHECK_STATUS
                    || message == crate::runtime::CUT_TOOL_CALL_STATUS
                {
                    self.buf.clear();
                    self.stopped = None;
                }
                for status in [
                    crate::runtime::REPLY_CUT_STATUS,
                    crate::runtime::REPLY_BLOCKED_STATUS,
                ] {
                    if message == status {
                        self.stopped = Some(status);
                    }
                }
                None
            }
            Event::TurnComplete { .. } => {
                self.terminal = Some(Terminal::Done);
                None
            }
            Event::Error { error, .. } => {
                self.terminal = Some(Terminal::Failed(error.clone()));
                None
            }
            _ => None,
        }
    }
    fn final_text(&self) -> String {
        self.buf.trim().to_string()
    }
}

fn snippet(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        // Show the tail: the freshest words.
        format!("…{}", chars[chars.len() - max..].iter().collect::<String>())
    }
}

/// `tool_name arg-summary` (one line).
pub fn tool_line(name: &str, arguments: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(arguments).unwrap_or_default();
    let arg = [
        "path",
        "file_path",
        "command",
        "pattern",
        "query",
        "directory",
        "glob",
    ]
    .iter()
    .find_map(|k| v.get(*k).and_then(|x| x.as_str()))
    .map(|s| s.replace('\n', " "))
    .unwrap_or_default();
    if arg.is_empty() {
        name.to_string()
    } else {
        format!("{name} {}", snippet(&arg, 60))
    }
}

/// Emits `agent_activity` at most every [`ACTIVITY_MIN_INTERVAL`]; lines that
/// arrive faster are coalesced (the latest one wins and is flushed by the ticker).
struct Throttle<'a> {
    rt: &'a SessionRuntime,
    w: &'a Worker,
    last_emit: Option<Instant>,
    last_line: Option<String>,
    pending: Option<(AgentActivityKind, String)>,
}

impl<'a> Throttle<'a> {
    fn new(rt: &'a SessionRuntime, w: &'a Worker) -> Self {
        Self {
            rt,
            w,
            last_emit: None,
            last_line: None,
            pending: None,
        }
    }
    fn emit(&mut self, kind: AgentActivityKind, line: String) {
        if self.last_line.as_deref() == Some(&line) {
            return;
        }
        self.last_emit = Some(Instant::now());
        self.last_line = Some(line.clone());
        self.w.state.lock().unwrap().last_activity = Some(line.clone());
        self.rt.emit_to(
            &self.w.parent,
            None,
            Event::AgentActivity {
                agent_id: self.w.id.clone(),
                kind,
                summary: line,
            },
        );
    }
    fn due(&self) -> bool {
        self.last_emit
            .is_none_or(|t| t.elapsed() >= ACTIVITY_MIN_INTERVAL)
    }
    fn force(&mut self, kind: AgentActivityKind, line: &str) {
        self.pending = None;
        self.emit(kind, line.to_string());
    }
    fn offer(&mut self, kind: AgentActivityKind, line: String) {
        self.w.state.lock().unwrap().last_activity = Some(line.clone());
        if self.due() {
            self.pending = None;
            self.emit(kind, line);
        } else {
            self.pending = Some((kind, line));
        }
    }
    /// The worker's last line, whatever the spacing: nothing comes after it to carry it (a
    /// reply streamed in one burst used to leave its first fragment as the last activity).
    fn flush_final(&mut self) {
        if let Some((k, l)) = self.pending.take() {
            self.emit(k, l);
        }
    }
    fn flush(&mut self) {
        if self.pending.is_some() && self.due() {
            if let Some((k, l)) = self.pending.take() {
                self.emit(k, l);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_waits_for_hub_lock_before_marking_worker_finished() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let hub = Orchestrator::new(DEFAULT_MAX_AUTO_CONTINUATIONS, Duration::from_secs(10));
        let worker = Arc::new(Worker {
            id: "a1".into(),
            role: AgentRole::Explore,
            profile: None,
            model: "m".into(),
            task: "t".into(),
            session_id: "w1".into(),
            parent: "s1".into(),
            cancel: CancellationToken::new(),
            state: Mutex::new(WState {
                status: AgentStatus::Running,
                finished: false,
                started_at: Some(Instant::now()),
                elapsed_ms: 0,
                usage: None,
                cost_usd: None,
                last_activity: None,
                summary: None,
            }),
        });
        {
            let mut st = hub.state.lock().unwrap();
            st.sessions.insert(
                "s1".into(),
                OrchSession {
                    enabled: true,
                    config: OrchestratorConfig {
                        auto_continue: false,
                        ..Default::default()
                    },
                    options: TurnOptions::default(),
                    orch_model: None,
                    base_system: None,
                    pool: SlotPool::new(1),
                    locks: LockRegistry::new(),
                    agents: vec!["a1".into()],
                    pending: VecDeque::new(),
                    spawned_this_user_turn: 0,
                    continuations: 0,
                    limit_notified: false,
                    cancelled: false,
                    orchestrator_usd: 0.0,
                    workers_usd: 0.0,
                    saved_usd: 0.0,
                    saved_priced: 0,
                    saved_unknown: 0,
                },
            );
            st.workers.insert("a1".into(), worker.clone());
            st.by_session.insert("w1".into(), worker.clone());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let hub_t = hub.clone();
        let worker_t = worker.clone();
        let rt_handle = rt.handle().clone();
        let st = hub.state.lock().unwrap();
        let handle = std::thread::spawn(move || {
            let _enter = rt_handle.enter();
            tx.send(()).unwrap();
            hub_t.finish(&worker_t, AgentStatus::Done, "result".into());
        });
        rx.recv().unwrap();
        // Let the spawned thread reach the first lock inside `finish`.
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            !worker.is_finished(),
            "worker must not appear finished before pending is pushed under the hub lock"
        );
        drop(st);
        handle.join().unwrap();
        assert!(worker.is_finished());
        assert_eq!(hub.take_results_message("s1").map(|(_, n)| n), Some(1));
    }
}
