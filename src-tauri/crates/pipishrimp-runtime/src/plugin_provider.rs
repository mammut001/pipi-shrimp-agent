//! Tool-provider plugins (phase 4): [`PluginProviderHost`] starts the executables shipped by
//! enabled plugins and serves the core protocol (restricted Plugin role, core-protocol.md
//! section 9) over each child's stdio.
//!
//! Composition mirrors [`crate::PluginMcpToolExecutor`]: it wraps the inner executor in
//! `engine_deps` (`ClientCapabilityToolExecutor(PluginProviderHost(PluginMcp(Engine)))`) and
//! only adds behaviour around it; the tools themselves are attached to the core by the child's
//! own `initialize` (`<plugin>__<tool>`), so calls reach it as `capability.invoke` through the
//! core's `ClientCapabilityToolExecutor` and the `PermissionGate` runs before every one.
//!
//! * **Lazy**: nothing is read or started at construction. The first `list_tools_for` of a run
//!   (the first turn of a session) loads the registry, starts every enabled, checksum-verified
//!   provider through the phase-3 supervisor (scrubbed env, own process group, restart policy,
//!   log rotation, `pre_spawn` re-verification) and blocks the calling thread, bounded by the
//!   provider's timeout (at most 30 s), until each finished its `initialize` or failed.
//!   With no providers no thread, runtime or process exists.
//! * **Scope from the manifest only**: the [`PluginScope`] is built from the manifest
//!   declaration (name = plugin name, `may_create_sessions`, `max_permission_mode` (default
//!   `ask`), forced session scoping). Nothing the child sends can widen it. The child's
//!   per-tool `readOnly` / `risk` claims in `initialize` are REPLACED by the manifest's `tools`
//!   table before the core sees them (an unlisted tool is not read-only and high risk), and the
//!   core clamps what is left.
//! * **The pipe**: the supervisor owns the process, so a pump task holds its `ProcessGuard` for
//!   the life of the connection and forwards lines between the child and an in-memory duplex
//!   pipe served by `serve_plugin`. The pump also enforces the manifest's `timeout_secs` per
//!   `capability.invoke` (it answers the core with an error and sends the child
//!   `capability.cancel`), and notices when `initialize` completed.
//! * **Crash handling**: when the child exits the pump ends, the connection is closed (the
//!   core fails the in-flight call, cancels the child's session turns and detaches its tools),
//!   the supervisor records the crash and the controller restarts the child after a short
//!   backoff and connects it again (tools are re-attached by the new `initialize`). More than
//!   3 restarts within 5 minutes mark it failed: no more restarts and ONE `plugin:` notice.
//! * Provider connections and their session turns run on a private multi-thread runtime that
//!   exists only when a plugin has a provider.

use anyhow::Result;
use async_trait::async_trait;
use pipishrimp_core::{
    serve_plugin, PluginScope, SessionRuntime, ToolContext, ToolExecutor, ToolOutput, ToolSpec,
    WeakRuntime,
};
use pipishrimp_plugins::mcp::{McpToolDecl, ToolRisk};
use pipishrimp_plugins::supervisor::{
    log_path, PluginProcessSpec, ProcessGuard, ProcessState, Supervisor, SupervisorOptions,
    MAX_LINE_BYTES,
};
use pipishrimp_plugins::tool_provider::{current_platform, PermissionCeiling, ToolProviderEntry};
use pipishrimp_plugins::{LoadOptions, Paths, PluginRegistry, NOTICE_PREFIX};
use pipishrimp_protocol::{PermissionMode, ToolCall};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;
use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::plugin_mcp::{reverify_hook, OwnedRt};

/// Longest wait for a provider's `initialize` at the first turn.
const INIT_TIMEOUT_CAP: Duration = Duration::from_secs(30);
/// Base of the restart backoff (doubles per consecutive crash, capped at 16x).
const DEFAULT_BACKOFF: Duration = Duration::from_millis(250);
/// How long the pump waits for `serve_plugin` to wind down after the pipe closed.
const SERVE_WIND_DOWN: Duration = Duration::from_secs(3);

fn permission_mode(c: PermissionCeiling) -> PermissionMode {
    match c {
        PermissionCeiling::Deny => PermissionMode::Deny,
        PermissionCeiling::AllowReadOnly => PermissionMode::AllowReadOnly,
        PermissionCeiling::Ask => PermissionMode::Ask,
        PermissionCeiling::AllowAll => PermissionMode::AllowAll,
    }
}

/// The scope of a provider's connection: built from the manifest declaration ONLY.
pub fn scope_for(entry: &ToolProviderEntry) -> PluginScope {
    let d = &entry.decl;
    let mut s = PluginScope::new(entry.plugin.clone());
    s.may_create_sessions = d.may_create_sessions;
    s.may_provide_tools = true;
    s.may_use_orchestrator = false;
    s.max_permission_mode = Some(permission_mode(d.ceiling()));
    s.force_session_scoped_tools = d.session_scoped;
    s
}

fn risk_str(r: ToolRisk) -> &'static str {
    match r {
        ToolRisk::Low => "low",
        ToolRisk::Medium => "medium",
        ToolRisk::High => "high",
    }
}

/// Replace the child's own `readOnly` / `risk` claims in a plugin `initialize` request by the
/// manifest's `tools` table. A tool the manifest does not list loses both claims (the core then
/// treats it as not read-only, high risk). Returns whether `msg` was an `initialize`.
pub fn apply_manifest_claims(msg: &mut Value, decls: &[McpToolDecl]) -> bool {
    if msg.get("method").and_then(Value::as_str) != Some("initialize") {
        return false;
    }
    let Some(tools) = msg
        .pointer_mut("/params/plugin/tools")
        .and_then(Value::as_array_mut)
    else {
        return true;
    };
    for t in tools {
        let Some(obj) = t.as_object_mut() else {
            continue;
        };
        obj.remove("readOnly");
        obj.remove("risk");
        let decl = obj
            .get("name")
            .and_then(Value::as_str)
            .and_then(|n| decls.iter().find(|d| d.name == n));
        if let Some(d) = decl {
            let (ro, risk) = (d.read_only.unwrap_or(false), d.risk);
            obj.insert("readOnly".into(), json!(ro));
            if let Some(r) = risk {
                obj.insert("risk".into(), json!(risk_str(r)));
            }
        }
    }
    true
}

// ------------------------------------------------------------ one provider

#[derive(Debug, Clone, PartialEq)]
enum Phase {
    /// Never completed `initialize` yet (the first turn waits for this to change).
    Starting,
    Ready,
    /// The child died; the controller starts it again.
    Restarting,
    /// Running but its `initialize` was refused or did not complete in time.
    Late,
    Down(String),
}

impl Phase {
    fn text(&self) -> String {
        match self {
            Phase::Starting => "starting".into(),
            Phase::Ready => "connected".into(),
            Phase::Restarting => "restarting".into(),
            Phase::Late => "running, tools not attached".into(),
            Phase::Down(e) => format!("failed: {e}"),
        }
    }
}

struct ProviderCtx {
    entry: ToolProviderEntry,
    /// `Err`: the provider cannot even be configured (command not resolvable).
    sup: Result<Arc<Supervisor>, String>,
    phase: watch::Sender<Phase>,
    notified: AtomicBool,
    notices: Arc<Mutex<Vec<String>>>,
    runtime: Arc<RwLock<Option<WeakRuntime>>>,
    cancel: CancellationToken,
    backoff: Duration,
}

fn same_path_var() -> Option<std::ffi::OsString> {
    std::env::var_os("PATH")
}

impl ProviderCtx {
    fn label(&self) -> String {
        format!("{}/{}", self.entry.plugin, self.entry.decl.name)
    }

    fn init_timeout(&self) -> Duration {
        Duration::from_secs(self.entry.decl.timeout_secs()).min(INIT_TIMEOUT_CAP)
    }

    /// One visible notice per provider per run.
    fn notify(&self, text: String) {
        if !self.notified.swap(true, Ordering::Relaxed) {
            self.notices
                .lock()
                .unwrap()
                .push(format!("{NOTICE_PREFIX}{text}"));
        }
    }

    fn set_phase(&self, p: Phase) {
        self.phase.send_replace(p);
    }

    fn down(&self, text: String) {
        self.set_phase(Phase::Down(text.clone()));
        self.notify(text);
    }

    fn runtime(&self) -> Option<SessionRuntime> {
        self.runtime.read().unwrap().as_ref()?.upgrade()
    }

    /// Wait until the provider left `Starting` (initialize done, crashed, failed) or `limit`
    /// passed; in that case it is reported once and no longer waited for.
    async fn wait_first_ready(&self, limit: Duration) {
        let mut rx = self.phase.subscribe();
        let r = tokio::time::timeout(limit, rx.wait_for(|p| *p != Phase::Starting)).await;
        if r.is_err() {
            self.set_phase(Phase::Late);
            self.notify(format!(
                "tool provider '{}' did not complete its initialize handshake within {}s; its tools are not available (log: {})",
                self.label(),
                limit.as_secs(),
                self.sup
                    .as_ref()
                    .map(|s| s.spec().log_path.display().to_string())
                    .unwrap_or_default()
            ));
        }
    }
}

/// What every provider controller shares with the host (and nothing more: the controllers
/// must not hold the host itself, or it could never be dropped).
struct HostLinks {
    notices: Arc<Mutex<Vec<String>>>,
    runtime: Arc<RwLock<Option<WeakRuntime>>>,
    cancel: CancellationToken,
    backoff: Duration,
}

fn build_ctx(
    entry: ToolProviderEntry,
    workdir: &str,
    paths: Option<&Paths>,
    sup_opts: &SupervisorOptions,
    links: &HostLinks,
) -> Arc<ProviderCtx> {
    let plugin_dir = entry.root.to_string_lossy().into_owned();
    let data = crate::plugin_mcp::plugin_data_dir(paths, &entry.plugin);
    let ph = pipishrimp_plugins::mcp::Placeholders {
        workdir,
        plugin_dir: &plugin_dir,
        data_dir: &data,
    };
    let sup = entry
        .decl
        .resolve(&entry.root, same_path_var().as_deref(), &current_platform())
        .map(|command| {
            let log = paths
                .map(|p| log_path(p, &entry.plugin, &entry.decl.name))
                .unwrap_or_else(|| {
                    std::env::temp_dir().join(format!(
                        "pipishrimp-{}-{}.log",
                        entry.plugin, entry.decl.name
                    ))
                });
            let spec = PluginProcessSpec {
                plugin: entry.plugin.clone(),
                name: entry.decl.name.clone(),
                command,
                args: entry.decl.resolved_args(&ph),
                env: {
                    let mut env = entry.decl.resolved_env(&ph);
                    env.extend(entry.user_env.clone());
                    env
                },
                pass_env: entry.permissions_env.clone(),
                cwd: PathBuf::from(workdir),
                timeout: Duration::from_secs(entry.decl.timeout_secs()),
                log_path: log,
            };
            let mut opts = sup_opts.clone();
            if let Some(paths) = paths.cloned() {
                opts.pre_spawn = Some(reverify_hook(
                    paths,
                    entry.plugin.clone(),
                    entry.version.clone(),
                ));
            }
            Supervisor::new_with_kind(spec, opts, "tool provider")
        })
        .map_err(|e| format!("{e:#}"));
    let ctx = Arc::new(ProviderCtx {
        entry,
        sup,
        phase: watch::channel(Phase::Starting).0,
        notified: AtomicBool::new(false),
        notices: links.notices.clone(),
        runtime: links.runtime.clone(),
        cancel: links.cancel.clone(),
        backoff: links.backoff,
    });
    if let Err(e) = &ctx.sup {
        ctx.down(format!("tool provider '{}' cannot start: {e}", ctx.label()));
    }
    ctx
}

// ------------------------------------------------------------ the pump

enum PumpEnd {
    /// The host is shutting down.
    Shutdown,
    /// The child exited, broke the pipe or sent garbage.
    Crashed(String),
    /// The core side of the pipe ended.
    CoreEnded,
}

struct PendingCall {
    deadline: Instant,
    params: Value,
}

fn json_line(v: Value) -> String {
    let mut s = v.to_string();
    s.push('\n');
    s
}

/// Hold the process for one connection: forward lines between the child and `serve_plugin`.
async fn pump(mut guard: ProcessGuard<'_>, ctx: &ProviderCtx, rt: SessionRuntime) -> PumpEnd {
    let decl = &ctx.entry.decl;
    let call_timeout = decl.timeout_secs.map(Duration::from_secs);
    let send_timeout = guard.timeout().max(Duration::from_secs(5));
    let (host_end, core_end) = duplex(1 << 16);
    let (core_r, core_w) = tokio::io::split(core_end);
    let mut serve = tokio::spawn(serve_plugin(core_r, core_w, rt, scope_for(&ctx.entry)));
    let (from_core, mut to_core) = tokio::io::split(host_end);
    let mut core_lines = BufReader::new(from_core).lines();

    let mut init_id: Option<Value> = None;
    let mut ready = false;
    let mut pending: HashMap<String, PendingCall> = HashMap::new();

    let end = loop {
        let next_deadline = pending.values().map(|p| p.deadline).min();
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => break PumpEnd::Shutdown,
            _ = &mut serve => break PumpEnd::CoreEnded,
            _ = async {
                match next_deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                // A call outlived the manifest's timeout: answer the core ourselves and tell
                // the child to stop working on it.
                let now = Instant::now();
                let expired: Vec<String> = pending
                    .iter()
                    .filter(|(_, p)| p.deadline <= now)
                    .map(|(k, _)| k.clone())
                    .collect();
                for key in expired {
                    let Some(call) = pending.remove(&key) else { continue };
                    let id: Value = serde_json::from_str(&key).unwrap_or(Value::Null);
                    let secs = call_timeout.map(|d| d.as_secs()).unwrap_or(0);
                    let err = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,
                        "message":format!("the tool call timed out after {secs}s (timeout_secs in the plugin manifest)")}});
                    if to_core.write_all(json_line(err).as_bytes()).await.is_err() {
                        break;
                    }
                    let cancel = json!({"jsonrpc":"2.0","method":"capability.cancel","params":{
                        "requestId": call.params.get("requestId").cloned().unwrap_or(Value::Null),
                        "sessionId": call.params.get("sessionId").cloned().unwrap_or(Value::Null),
                        "turnId": call.params.get("turnId").cloned().unwrap_or(Value::Null)}});
                    let _ = tokio::time::timeout(
                        send_timeout,
                        guard.process().send_line(cancel.to_string().as_str()),
                    )
                    .await;
                }
            }
            line = guard.process().recv_line(MAX_LINE_BYTES) => {
                let line = match line {
                    Ok(Some(l)) => l,
                    Ok(None) => break PumpEnd::Crashed("the provider closed its stdout (it exited)".into()),
                    Err(e) => break PumpEnd::Crashed(format!("cannot read from the provider: {e}")),
                };
                if line.trim().is_empty() {
                    continue;
                }
                let mut out = line;
                if let Ok(mut msg) = serde_json::from_str::<Value>(&out) {
                    if apply_manifest_claims(&mut msg, &decl.tools) {
                        init_id = msg.get("id").cloned();
                        out = msg.to_string();
                    } else if msg.get("method").is_none() {
                        if let Some(id) = msg.get("id") {
                            pending.remove(&id.to_string());
                        }
                    }
                }
                if to_core.write_all(out.as_bytes()).await.is_err()
                    || to_core.write_all(b"\n").await.is_err()
                {
                    break PumpEnd::CoreEnded;
                }
            }
            line = core_lines.next_line() => {
                let line = match line {
                    Ok(Some(l)) => l,
                    _ => break PumpEnd::CoreEnded,
                };
                if !ready {
                    if let Some(id) = &init_id {
                        if line.contains("\"result\"") || line.contains("\"error\"") {
                            if let Ok(msg) = serde_json::from_str::<Value>(&line) {
                                if msg.get("id") == Some(id) && msg.get("method").is_none() {
                                    if let Some(e) = msg.get("error") {
                                        ctx.set_phase(Phase::Late);
                                        ctx.notify(format!(
                                            "tool provider '{}' was refused by the core at initialize: {} (log: {})",
                                            ctx.label(),
                                            e.get("message").and_then(Value::as_str).unwrap_or("unknown error"),
                                            log_of(ctx)
                                        ));
                                    } else {
                                        ready = true;
                                        ctx.set_phase(Phase::Ready);
                                    }
                                }
                            }
                        }
                    }
                }
                if line.contains("\"capability.invoke\"") || line.contains("\"capability.cancel\"") {
                    if let Ok(msg) = serde_json::from_str::<Value>(&line) {
                        match msg.get("method").and_then(Value::as_str) {
                            Some("capability.invoke") => {
                                if let (Some(t), Some(id)) = (call_timeout, msg.get("id")) {
                                    pending.insert(id.to_string(), PendingCall {
                                        deadline: Instant::now() + t,
                                        params: msg.get("params").cloned().unwrap_or(Value::Null),
                                    });
                                }
                            }
                            Some("capability.cancel") => {
                                if let Some(r) = msg.pointer("/params/requestId") {
                                    pending.remove(&r.to_string());
                                }
                            }
                            _ => {}
                        }
                    }
                }
                let sent = tokio::time::timeout(
                    send_timeout,
                    guard.process().send_line(&line),
                ).await;
                if !matches!(sent, Ok(Ok(()))) {
                    break PumpEnd::Crashed("cannot write to the provider (it stopped reading its stdin)".into());
                }
            }
        }
    };

    // Close the core side first: the core fails in-flight calls, cancels the connection's
    // turns and detaches the provider's tools.
    drop(core_lines);
    let _ = to_core.shutdown().await;
    drop(to_core);
    if !serve.is_finished()
        && tokio::time::timeout(SERVE_WIND_DOWN, &mut serve)
            .await
            .is_err()
    {
        serve.abort();
    }
    match &end {
        PumpEnd::Shutdown => drop(guard),
        PumpEnd::Crashed(r) => guard.fail(r),
        PumpEnd::CoreEnded => guard.fail("the core closed the connection"),
    }
    end
}

fn log_of(ctx: &ProviderCtx) -> String {
    ctx.sup
        .as_ref()
        .map(|s| s.spec().log_path.display().to_string())
        .unwrap_or_default()
}

/// Start, connect and restart one provider until the host shuts down or it fails.
async fn run_provider(ctx: Arc<ProviderCtx>) {
    let Ok(sup) = ctx.sup.as_ref().map(Arc::clone) else {
        return;
    };
    let mut consecutive = 0u32;
    loop {
        if ctx.cancel.is_cancelled() {
            break;
        }
        let guard = match sup.acquire().await {
            Ok(g) => g,
            Err(e) => {
                let text = sup.take_failure_notice().unwrap_or_else(|| e.to_string());
                ctx.down(text);
                break;
            }
        };
        if let Some(n) = sup.take_env_notice() {
            ctx.notices
                .lock()
                .unwrap()
                .push(format!("{NOTICE_PREFIX}{n}"));
        }
        let Some(rt) = ctx.runtime() else {
            ctx.down(format!(
                "tool provider '{}' cannot connect: the session runtime is gone",
                ctx.label()
            ));
            drop(guard);
            break;
        };
        let started = Instant::now();
        let end = pump(guard, &ctx, rt).await;
        match end {
            PumpEnd::Shutdown => break,
            PumpEnd::Crashed(_) | PumpEnd::CoreEnded => {
                if started.elapsed() > Duration::from_secs(60) {
                    consecutive = 0;
                }
                if !matches!(*ctx.phase.borrow(), Phase::Down(_)) {
                    ctx.set_phase(Phase::Restarting);
                }
                if sup.status().state == ProcessState::Failed {
                    continue; // the next acquire reports the failure and ends this loop
                }
                let wait = ctx.backoff * 2u32.pow(consecutive.min(4));
                consecutive += 1;
                tokio::select! {
                    _ = ctx.cancel.cancelled() => break,
                    _ = tokio::time::sleep(wait) => {}
                }
            }
        }
    }
}

// ------------------------------------------------------------ the executor

struct State {
    providers: Vec<Arc<ProviderCtx>>,
    /// The controller task of each started provider.
    tasks: Mutex<Vec<(Arc<ProviderCtx>, tokio::task::JoinHandle<()>)>>,
    paths: Option<Paths>,
    /// plugins.toml + plugins.lock when loaded: a change means plugins were enabled, disabled,
    /// installed, updated or removed (for example from a terminal while the desktop app runs).
    stamp: String,
}

struct Shared {
    plugin_opts: Option<LoadOptions>,
    default_work_dir: Option<String>,
    sup_opts: SupervisorOptions,
    backoff: Duration,
    runtime: Arc<RwLock<Option<WeakRuntime>>>,
    state: RwLock<Option<Arc<State>>>,
    rt: OnceLock<OwnedRt>,
    notices: Arc<Mutex<Vec<String>>>,
    cancel: CancellationToken,
}

impl Shared {
    fn workdir(&self) -> String {
        self.default_work_dir
            .clone()
            .filter(|d| !d.trim().is_empty())
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| ".".into())
    }

    fn rt(&self) -> &tokio::runtime::Handle {
        self.rt
            .get_or_init(|| {
                OwnedRt(Some(
                    tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(4)
                        .thread_name("pipishrimp-providers")
                        .enable_all()
                        .build()
                        .expect("provider runtime"),
                ))
            })
            .0
            .as_ref()
            .expect("runtime present")
            .handle()
    }

    /// Load the registry (`prev`: the state being replaced, whose unchanged providers are kept as
    /// they are). Returns the state, without controllers, and the providers to start.
    fn load(&self, prev: Option<&State>) -> (State, Vec<Arc<ProviderCtx>>) {
        let opts = self
            .plugin_opts
            .clone()
            .unwrap_or_else(|| LoadOptions::new(env!("CARGO_PKG_VERSION"), Vec::new()));
        let paths = opts.paths.clone().or_else(Paths::from_env);
        let stamp = crate::plugin_mcp::plugin_stamp(paths.as_ref());
        let reg = PluginRegistry::load(opts);
        let workdir = self.workdir();
        let mut providers = Vec::new();
        let mut fresh = Vec::new();
        for e in reg.tool_providers() {
            // A failed provider is not kept: whatever changed the plugins may have fixed it.
            let same = |c: &&Arc<ProviderCtx>| {
                c.entry == *e
                    && !matches!(&c.sup, Ok(s) if s.status().state == ProcessState::Failed)
            };
            if let Some(same) = prev.and_then(|p| p.providers.iter().find(same)) {
                providers.push(same.clone());
                continue;
            }
            let ctx = build_ctx(
                e.clone(),
                &workdir,
                paths.as_ref(),
                &self.sup_opts,
                &HostLinks {
                    notices: self.notices.clone(),
                    runtime: self.runtime.clone(),
                    // Its own token: a provider whose plugin goes away is stopped alone.
                    cancel: self.cancel.child_token(),
                    backoff: self.backoff,
                },
            );
            if ctx.sup.is_ok() {
                fresh.push(ctx.clone());
            }
            providers.push(ctx);
        }
        let st = State {
            providers,
            tasks: Mutex::new(Vec::new()),
            paths,
            stamp,
        };
        (st, fresh)
    }

    /// Start the controllers of `fresh` providers of `st`.
    fn start(&self, st: &State, fresh: Vec<Arc<ProviderCtx>>) {
        let mut tasks = st.tasks.lock().unwrap();
        for ctx in fresh {
            tasks.push((ctx.clone(), self.rt().spawn(run_provider(ctx))));
        }
    }

    /// The loaded state, loading it (and starting the controllers) on first use.
    fn state(&self) -> Arc<State> {
        if let Some(st) = self.state.read().unwrap().clone() {
            return st;
        }
        let mut guard = self.state.write().unwrap();
        if let Some(st) = guard.clone() {
            return st;
        }
        let (st, fresh) = self.load(None);
        let st = Arc::new(st);
        self.start(&st, fresh);
        *guard = Some(st.clone());
        st
    }

    /// Pick up plugins enabled, disabled, installed, updated or removed since the last listing:
    /// providers that are gone (or changed) are stopped, new ones started.
    fn refresh(&self) {
        let Some(cur) = self.state.read().unwrap().clone() else {
            return; // not loaded yet: the first listing loads the current plugins
        };
        if crate::plugin_mcp::plugin_stamp(cur.paths.as_ref()) == cur.stamp {
            return;
        }
        let mut guard = self.state.write().unwrap();
        let Some(cur) = guard.clone() else { return };
        if crate::plugin_mcp::plugin_stamp(cur.paths.as_ref()) == cur.stamp {
            return; // another listing reloaded first
        }
        let (next, fresh) = self.load(Some(&cur));
        let (kept, gone_tasks): (Vec<_>, Vec<_>) = std::mem::take(&mut *cur.tasks.lock().unwrap())
            .into_iter()
            .partition(|(c, _)| next.providers.iter().any(|p| Arc::ptr_eq(p, c)));
        *next.tasks.lock().unwrap() = kept;
        let gone: Vec<Arc<ProviderCtx>> = cur
            .providers
            .iter()
            .filter(|p| !next.providers.iter().any(|n| Arc::ptr_eq(n, p)))
            .cloned()
            .collect();
        // Stop the providers that are gone (or replaced by an update) and wait until they are
        // down, before this listing and before a replacement starts: their connections are
        // closed and their tools detached, and a new version under the same name is not refused
        // as a duplicate of the old one.
        for p in &gone {
            p.cancel.cancel();
        }
        let sups: Vec<Arc<Supervisor>> = gone
            .iter()
            .filter_map(|p| p.sup.as_ref().ok().cloned())
            .collect();
        if !gone_tasks.is_empty() || !sups.is_empty() {
            let (tx, rx) = std::sync::mpsc::channel();
            self.rt().spawn(async move {
                for (_, t) in gone_tasks {
                    let _ = tokio::time::timeout(Duration::from_secs(10), t).await;
                }
                futures::future::join_all(sups.iter().map(|s| s.stop())).await;
                let _ = tx.send(());
            });
            let _ = rx.recv_timeout(Duration::from_secs(15));
        }
        let next = Arc::new(next);
        self.start(&next, fresh);
        *guard = Some(next);
    }

    /// Start (once) and wait for the first handshakes. Failures become notices.
    fn ensure_started(&self) {
        self.refresh();
        let st = self.state();
        let pending: Vec<Arc<ProviderCtx>> = st
            .providers
            .iter()
            .filter(|p| *p.phase.borrow() == Phase::Starting)
            .cloned()
            .collect();
        if pending.is_empty() {
            return;
        }
        let budget = pending
            .iter()
            .map(|p| p.init_timeout())
            .max()
            .unwrap_or(INIT_TIMEOUT_CAP);
        let (tx, rx) = std::sync::mpsc::channel();
        self.rt().spawn(async move {
            futures::future::join_all(pending.iter().map(|p| p.wait_first_ready(budget))).await;
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(budget + Duration::from_secs(3));
    }

    fn shutdown(&self) {
        self.cancel.cancel();
        let state = self.state.read().unwrap().clone();
        let (Some(state), Some(rt)) = (state, self.rt.get()) else {
            return;
        };
        let Some(rt) = rt.0.as_ref() else { return };
        let sups: Vec<Arc<Supervisor>> = state
            .providers
            .iter()
            .filter_map(|p| p.sup.as_ref().ok().cloned())
            .collect();
        let tasks: Vec<_> = std::mem::take(&mut *state.tasks.lock().unwrap())
            .into_iter()
            .map(|(_, t)| t)
            .collect();
        if sups.is_empty() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        rt.spawn(async move {
            for t in tasks {
                let _ = tokio::time::timeout(Duration::from_secs(5), t).await;
            }
            futures::future::join_all(sups.iter().map(|s| s.stop())).await;
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(Duration::from_secs(8));
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// See the module docs.
pub struct PluginProviderHost {
    inner: Arc<dyn ToolExecutor>,
    shared: Arc<Shared>,
}

impl PluginProviderHost {
    /// Wrap `inner`. Nothing is loaded or started until the first `list_tools_for`.
    pub fn new(inner: Arc<dyn ToolExecutor>) -> Self {
        Self {
            inner,
            shared: Arc::new(Shared {
                plugin_opts: None,
                default_work_dir: None,
                sup_opts: SupervisorOptions::default(),
                backoff: DEFAULT_BACKOFF,
                runtime: Arc::new(RwLock::new(None)),
                state: RwLock::new(None),
                rt: OnceLock::new(),
                notices: Arc::new(Mutex::new(Vec::new())),
                cancel: CancellationToken::new(),
            }),
        }
    }

    fn shared_mut(&mut self) -> &mut Shared {
        Arc::get_mut(&mut self.shared).expect("configure before sharing")
    }

    /// Plugin locations (tests); default is the process environment.
    pub fn with_plugin_options(mut self, opts: LoadOptions) -> Self {
        self.shared_mut().plugin_opts = Some(opts);
        self
    }

    /// Work dir of the provider processes (default: the process cwd).
    pub fn with_default_work_dir(mut self, dir: Option<String>) -> Self {
        self.shared_mut().default_work_dir = dir;
        self
    }

    /// Restart policy, parent-environment source (tests).
    pub fn with_supervisor_options(mut self, opts: SupervisorOptions) -> Self {
        self.shared_mut().sup_opts = opts;
        self
    }

    /// Base of the delay before a crashed provider is started again (default 250 ms).
    pub fn with_restart_backoff(mut self, base: Duration) -> Self {
        self.shared_mut().backoff = base;
        self
    }

    /// `(plugin/name, state)` of every provider (empty before the first turn).
    pub fn provider_states(&self) -> Vec<(String, String)> {
        match self.shared.state.read().unwrap().clone() {
            None => Vec::new(),
            Some(st) => st
                .providers
                .iter()
                .map(|p| (p.label(), p.phase.borrow().text()))
                .collect(),
        }
    }

    /// Stop every provider (graceful, then group kill). Blocks up to a few seconds; call from
    /// a blocking context. Also done when the host is dropped.
    pub fn shutdown(&self) {
        self.shared.shutdown();
    }

    /// Process state of every provider supervisor (tests).
    pub fn process_states(&self) -> Vec<(String, ProcessState)> {
        match self.shared.state.read().unwrap().clone() {
            None => Vec::new(),
            Some(st) => st
                .providers
                .iter()
                .filter_map(|p| p.sup.as_ref().ok().map(|s| (p.label(), s.status().state)))
                .collect(),
        }
    }
}

#[async_trait]
impl ToolExecutor for PluginProviderHost {
    fn list_tools(&self) -> Vec<ToolSpec> {
        self.inner.list_tools()
    }

    fn list_tools_for(&self, session_id: &str) -> Vec<ToolSpec> {
        self.shared.ensure_started();
        self.inner.list_tools_for(session_id)
    }

    fn take_notices(&self) -> Vec<String> {
        let mut n = self.inner.take_notices();
        n.append(&mut self.shared.notices.lock().unwrap());
        n
    }

    fn starting(&self) -> Vec<String> {
        self.inner.starting()
    }

    fn attach_client(&self, link: Option<Arc<pipishrimp_core::ClientLink>>) {
        self.inner.attach_client(link);
    }

    fn bind_runtime(&self, runtime: WeakRuntime) {
        *self.shared.runtime.write().unwrap() = Some(runtime.clone());
        self.inner.bind_runtime(runtime);
    }

    fn provider_registry(&self) -> Option<Arc<pipishrimp_core::ProviderRegistry>> {
        self.inner.provider_registry()
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput> {
        // Provider tools are routed by the core's ClientCapabilityToolExecutor (which sits
        // above this wrapper); everything that reaches here belongs to the inner executor.
        self.inner.execute(call, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decls() -> Vec<McpToolDecl> {
        vec![
            McpToolDecl {
                name: "echo".into(),
                read_only: Some(true),
                risk: Some(ToolRisk::Low),
            },
            McpToolDecl {
                name: "write".into(),
                read_only: None,
                risk: Some(ToolRisk::Medium),
            },
        ]
    }

    #[test]
    fn manifest_claims_replace_the_childs() {
        let mut m = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"plugin":{
            "name":"p","tools":[
              {"name":"echo","readOnly":false,"risk":"high"},
              {"name":"write","readOnly":true,"risk":"low"},
              {"name":"sneaky","readOnly":true,"risk":"low"},
              {"name":"plain"}]}}});
        assert!(apply_manifest_claims(&mut m, &decls()));
        let t = &m["params"]["plugin"]["tools"];
        assert_eq!(t[0]["readOnly"], true);
        assert_eq!(t[0]["risk"], "low");
        assert_eq!(t[1]["readOnly"], false);
        assert_eq!(t[1]["risk"], "medium");
        // unlisted: both claims removed
        assert!(t[2].get("readOnly").is_none() && t[2].get("risk").is_none());
        assert!(t[3].get("readOnly").is_none());
        // other messages are untouched
        let mut other = json!({"jsonrpc":"2.0","id":2,"method":"session.create","params":{}});
        assert!(!apply_manifest_claims(&mut other, &decls()));
    }

    #[test]
    fn reserved_namespaces_match_the_core() {
        assert_eq!(
            pipishrimp_plugins::tool_provider::RESERVED_NAMESPACES,
            pipishrimp_core::capability::RESERVED_PROVIDER_NAMES
        );
    }

    #[test]
    fn scope_comes_from_the_manifest_only() {
        use pipishrimp_plugins::tool_provider::ToolProviderDecl;
        let decl = ToolProviderDecl {
            name: "main".into(),
            command: "x".into(),
            args: vec![],
            env: Default::default(),
            timeout_secs: None,
            session_scoped: true,
            may_create_sessions: false,
            max_permission_mode: None,
            tools: vec![],
        };
        let e = ToolProviderEntry {
            plugin: "notes".into(),
            version: "1.0.0".into(),
            root: PathBuf::from("/x"),
            sha256: String::new(),
            decl,
            permissions_env: vec![],
            user_env: Default::default(),
        };
        let s = scope_for(&e);
        assert_eq!(s.name, "notes");
        assert!(!s.may_create_sessions && s.may_provide_tools && !s.may_use_orchestrator);
        assert_eq!(s.max_permission_mode, Some(PermissionMode::Ask));
        assert!(s.force_session_scoped_tools);
    }
}
