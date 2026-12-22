//! NDJSON JSON-RPC 2.0 protocol server over any `AsyncRead` / `AsyncWrite`
//! pair (stdio, Unix socket, `tokio::io::duplex` in tests).
//!
//! Core -> client events are notifications `{"method":"event","params":<EventEnvelope>}`.
//! `events.replay` serves reconnecting clients; `events.lagged` tells a slow
//! client it missed live events. Method reference: docs/design/core-protocol.md.

use crate::capability::{ClientLink, ProviderHandle, ProviderOptions};
use crate::completion::CompletionContract;
use crate::config::{redact_value, CatalogError, ServeOptions};
use crate::runtime::{
    RuntimeConfig, RuntimeDeps, RuntimeError, SessionRuntime, TurnOptions, TURN_CANCELLED_MESSAGE,
};
use crate::scope::{
    clamp_mode, valid_plugin_name, Access, ConnectionRole, PluginScope, TokenBucket,
};
use pipishrimp_protocol::{
    error_code, method, negotiate_protocol, AgentCancelParams, AgentCancelResult, AgentListParams,
    AgentListResult, CompletionState, ConfigGetParams, ConfigGetResult, ConfigSetParams,
    ConfigSetResult, Event, EventEnvelope, EventsLaggedParams, EventsReplayParams,
    EventsReplayResult, InitializeParams, InitializeResult, ModelsListParams, ModelsListResult,
    Notification, OrchestratorConfig, PermissionRespondParams, PluginInitializeParams,
    ProviderConfig, Request, RequestId, RunResult, RunStartParams, RunState, SessionCompactParams,
    SessionCompactResult, SessionCreateParams, SessionCreateResult, SessionDeleteResult,
    SessionListParams, SessionListResult, SessionRef, SessionRenameParams, SessionResumeResult,
    SessionSummary, TurnCancelParams, TurnCancelResult, TurnSendParams, TurnSendResult,
    CONFIG_KEY_ORCHESTRATOR, CONFIG_KEY_PROVIDER, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION,
};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

pub const EVENTS_REPLAY: &str = method::EVENTS_REPLAY;
pub const EVENTS_LAGGED: &str = method::EVENTS_LAGGED;

/// Serve one client connection with a fresh runtime built from `deps`.
pub async fn serve<R, W>(reader: R, writer: W, deps: RuntimeDeps) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_with_runtime(
        reader,
        writer,
        SessionRuntime::new(deps, RuntimeConfig::default()),
    )
    .await
}

/// Like [`serve`], with explicit [`ServeOptions`] (config store, provider hook).
pub async fn serve_with_options<R, W>(
    reader: R,
    writer: W,
    deps: RuntimeDeps,
    options: ServeOptions,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_runtime_with_options(
        reader,
        writer,
        SessionRuntime::new(deps, RuntimeConfig::default()),
        options,
    )
    .await
}

/// Serve one client connection on an existing runtime. Returns when the
/// reader hits EOF; running turns are cancelled at that point.
pub async fn serve_with_runtime<R, W>(
    reader: R,
    writer: W,
    runtime: SessionRuntime,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_runtime_with_options(reader, writer, runtime, ServeOptions::default()).await
}

/// Serve a plugin child's stdio on the shared `runtime` with a restricted
/// [`PluginScope`] (shorthand for [`serve_runtime_with_options`] with
/// `ConnectionRole::Plugin`). Returns when the plugin closes its stdout; the
/// plugin's turns are cancelled, its provider tools detached and its sessions
/// marked detached at that point. The primary connection is not affected.
pub async fn serve_plugin<R, W>(
    reader: R,
    writer: W,
    runtime: SessionRuntime,
    scope: PluginScope,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_runtime_with_options(
        reader,
        writer,
        runtime,
        ServeOptions::default().with_role(ConnectionRole::Plugin(scope)),
    )
    .await
}

static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

/// Per-connection state.
struct Conn {
    id: u64,
    /// `Some` for a plugin connection.
    scope: Option<PluginScope>,
    bucket: Option<Mutex<TokenBucket>>,
    /// Provider tools this connection attached (dropped on disconnect).
    provider: Mutex<Option<ProviderHandle>>,
    /// Compactions a plugin may run at once (its turn limit; they are model requests too).
    compactions: Option<Arc<tokio::sync::Semaphore>>,
    /// Cancelled at EOF before `cancel_all` so spawned tasks do not start or outlive cleanup.
    closed: CancellationToken,
}

impl Conn {
    fn new(role: &ConnectionRole) -> std::io::Result<Self> {
        let scope = match role {
            ConnectionRole::Primary => None,
            ConnectionRole::Plugin(s) => {
                if !valid_plugin_name(&s.name) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("invalid plugin name '{}'", s.name),
                    ));
                }
                Some(s.clone())
            }
        };
        Ok(Self {
            id: NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed),
            bucket: scope.as_ref().map(|s| {
                Mutex::new(TokenBucket::new(
                    s.limits.rate_burst.max(1),
                    s.limits.rate_per_sec,
                ))
            }),
            compactions: scope.as_ref().map(|s| {
                Arc::new(tokio::sync::Semaphore::new(
                    s.limits.max_concurrent_turns as usize,
                ))
            }),
            scope,
            provider: Mutex::new(None),
            closed: CancellationToken::new(),
        })
    }
}

/// One line read from the peer.
enum Line {
    Ok(String),
    /// Longer than the limit; the rest of it was discarded. Holds the start and the end of the
    /// line (where the id of an answer is).
    TooLong(String, String),
    /// A complete line that is not valid UTF-8: answered with a parse error, the connection stays.
    NotUtf8,
    Eof,
}

/// `read_line` with a size cap: a line over `max` bytes is skipped without
/// buffering it. Like `lines()`, a final unterminated line is returned.
/// The string id of a JSON-RPC answer from the start or the end of its line: the top-level `id`
/// comes before `result`/`error` (`{"jsonrpc":"2.0","id":"cap-3","result":...`) or after them
/// (`...,"id":"cap-3"}`). Never for a line with a `method` (a request, not an answer).
fn answer_id(head: &str, tail: &str) -> Option<String> {
    let id_at = |s: &str, at: usize| -> Option<String> {
        let rest = s[at + 4..].trim_start().strip_prefix(':')?.trim_start();
        let rest = rest.strip_prefix('"')?;
        let end = rest.find('"')?;
        let id = &rest[..end];
        (!id.is_empty() && !id.contains('\\')).then(|| id.to_string())
    };
    if let Some(at) = head.find("\"id\"") {
        let before = &head[..at];
        if before.contains("\"method\"") {
            return None;
        }
        if !before.contains("\"result\"") && !before.contains("\"error\"") {
            return id_at(head, at);
        }
    }
    // After the payload: the last `"id"` of the line, followed only by the closing brace.
    let at = tail.rfind("\"id\"")?;
    let after = &tail[at..];
    let id = id_at(tail, at)?;
    let close = after.find(&format!("\"{id}\""))? + id.len() + 2;
    (after[close..].trim() == "}").then_some(id)
}

async fn read_line_bounded<R: AsyncBufRead + Unpin>(
    r: &mut R,
    max: usize,
) -> std::io::Result<Line> {
    const HEAD: usize = 512;
    let mut buf: Vec<u8> = Vec::new();
    let mut head: Vec<u8> = Vec::new();
    let mut tail: std::collections::VecDeque<u8> = std::collections::VecDeque::new();
    let mut overflow = false;
    let mut any = false;
    let too_long = |head: &[u8], tail: &std::collections::VecDeque<u8>| {
        let t: Vec<u8> = tail.iter().copied().collect();
        Line::TooLong(
            String::from_utf8_lossy(head).into_owned(),
            String::from_utf8_lossy(&t).into_owned(),
        )
    };
    loop {
        let chunk = r.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(match (any, overflow) {
                (false, _) => Line::Eof,
                (true, true) => too_long(&head, &tail),
                (true, false) => finish_line(buf),
            });
        }
        any = true;
        let (take, done) = match chunk.iter().position(|b| *b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        if head.len() < HEAD {
            let n = (HEAD - head.len()).min(take);
            head.extend_from_slice(&chunk[..n]);
        }
        for b in &chunk[..take] {
            if *b != b'\n' {
                tail.push_back(*b);
                if tail.len() > HEAD {
                    tail.pop_front();
                }
            }
        }
        if !overflow {
            if buf.len() + take > max.saturating_add(1) {
                overflow = true;
                buf = Vec::new();
            } else {
                buf.extend_from_slice(&chunk[..take]);
            }
        }
        r.consume(take);
        if done {
            return Ok(if overflow {
                too_long(&head, &tail)
            } else {
                finish_line(buf)
            });
        }
    }
}

fn finish_line(mut buf: Vec<u8>) -> Line {
    if buf.last() == Some(&b'\n') {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
    }
    match String::from_utf8(buf) {
        Ok(s) => Line::Ok(s),
        Err(_) => Line::NotUtf8,
    }
}

/// [`serve_with_runtime`] with explicit [`ServeOptions`].
pub async fn serve_runtime_with_options<R, W>(
    reader: R,
    mut writer: W,
    runtime: SessionRuntime,
    options: ServeOptions,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let conn = Arc::new(Conn::new(&options.role)?);
    let options = Arc::new(options);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();

    let writer_task = tokio::spawn(async move {
        while let Some(line) = out_rx.recv().await {
            if writer.write_all(line.as_bytes()).await.is_err()
                || writer.write_all(b"\n").await.is_err()
                || writer.flush().await.is_err()
            {
                break;
            }
        }
    });

    let mut events = runtime.subscribe();
    let ev_out = out_tx.clone();
    let ev_runtime = runtime.clone();
    let ev_conn = conn.clone();
    let event_task = tokio::spawn(async move {
        loop {
            let note = match events.recv().await {
                Ok(env) => {
                    // A plugin connection only ever sees its own sessions.
                    if let Some(scope) = &ev_conn.scope {
                        if ev_runtime
                            .owners()
                            .access(&env.session_id, &scope.name, ev_conn.id)
                            != Access::Owned
                        {
                            continue;
                        }
                    }
                    Notification {
                        jsonrpc: "2.0".into(),
                        method: method::EVENT.into(),
                        params: serde_json::to_value(&env).unwrap_or(Value::Null),
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => Notification {
                    jsonrpc: "2.0".into(),
                    method: EVENTS_LAGGED.into(),
                    params: serde_json::to_value(EventsLaggedParams { skipped: n })
                        .unwrap_or(Value::Null),
                },
                Err(broadcast::error::RecvError::Closed) => break,
            };
            if ev_out.send(serde_json::to_string(&note).unwrap()).is_err() {
                break;
            }
        }
    });

    let max_line = conn
        .scope
        .as_ref()
        .map_or(usize::MAX, |s| s.limits.max_request_bytes);
    let link = ClientLink::new(out_tx.clone());
    let mut reader = BufReader::new(reader);
    let mut initialized = false;
    let mut read_err = None;
    loop {
        let line = match read_line_bounded(&mut reader, max_line).await {
            Ok(Line::Ok(l)) => l,
            Ok(Line::TooLong(head, tail)) => {
                // An answer to one of our calls (`capability.invoke`) that is too large: fail that
                // call now, or it waits for its full timeout for an answer that never comes.
                let handled = answer_id(&head, &tail).is_some_and(|id| {
                    link.handle_response(&json!({
                        "id": id,
                        "error": {
                            "code": error_code::LIMIT_EXCEEDED,
                            "message": format!("the answer was larger than {max_line} bytes and was discarded"),
                        }
                    }))
                });
                if !handled {
                    let r = err_response(
                        None,
                        error_code::LIMIT_EXCEEDED,
                        format!("request larger than {max_line} bytes was discarded"),
                    );
                    if out_tx.send(r.to_string()).is_err() {
                        break;
                    }
                }
                continue;
            }
            Ok(Line::NotUtf8) => {
                // One garbage line must not end the connection (that would also cancel every
                // running turn): answer like any other unparsable request and carry on.
                let r = err_response(
                    None,
                    error_code::PARSE_ERROR,
                    "parse error: request is not valid UTF-8",
                );
                if out_tx.send(r.to_string()).is_err() {
                    break;
                }
                continue;
            }
            Ok(Line::Eof) => break,
            Err(e) => {
                read_err = Some(e);
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let reply = handle_line(
            &runtime,
            &options,
            &conn,
            &out_tx,
            &link,
            &line,
            &mut initialized,
        )
        .await;
        if let Some(r) = reply {
            if out_tx.send(r.to_string()).is_err() {
                break;
            }
        }
    }

    // Stop spawned tasks (run.start, session.compact) before cancel_all so none can
    // start a turn after cleanup has already run.
    conn.closed.cancel();
    // Fail in-flight capability calls first so turns unblock with a clear error.
    link.close();
    if conn.scope.is_some() {
        // A plugin leaving must not disturb the primary client or other plugins.
        runtime.detach_connection(conn.id);
    } else {
        runtime.deps().tools.attach_client(None);
        runtime.attach_client(None);
        runtime.cancel_all();
    }
    conn.provider.lock().unwrap().take();
    event_task.abort();
    drop(link);
    drop(out_tx);
    let _ = writer_task.await;
    read_err.map_or(Ok(()), Err)
}

fn err_response(id: Option<&RequestId>, code: i32, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.map(|i| serde_json::to_value(i).unwrap()).unwrap_or(Value::Null),
        "error": { "code": code, "message": message.into() },
    })
}

fn ok_response(id: &RequestId, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

struct RpcFail(i32, String);

impl From<RuntimeError> for RpcFail {
    fn from(e: RuntimeError) -> Self {
        let code = match &e {
            RuntimeError::SessionNotFound(_) | RuntimeError::InvalidOptions(_) => {
                error_code::INVALID_PARAMS
            }
            RuntimeError::SessionBusy(_)
            | RuntimeError::SessionInUse(_)
            | RuntimeError::WorkersRunning(_) => error_code::SESSION_BUSY,
            RuntimeError::SessionLimit(_) => error_code::LIMIT_EXCEEDED,
            RuntimeError::Store(_) | RuntimeError::Compaction(_) => error_code::INTERNAL_ERROR,
        };
        RpcFail(code, e.to_string())
    }
}

fn params<T: DeserializeOwned>(v: Value) -> Result<T, RpcFail> {
    serde_json::from_value(v)
        .map_err(|e| RpcFail(error_code::INVALID_PARAMS, format!("invalid params: {e}")))
}

async fn handle_line(
    runtime: &SessionRuntime,
    options: &Arc<ServeOptions>,
    conn: &Arc<Conn>,
    out_tx: &mpsc::UnboundedSender<String>,
    link: &Arc<ClientLink>,
    line: &str,
    initialized: &mut bool,
) -> Option<Value> {
    let value: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return Some(err_response(
                None,
                error_code::PARSE_ERROR,
                format!("parse error: {e}"),
            ))
        }
    };
    // Responses to our own core -> client requests (`capability.invoke`):
    // an id plus result/error and no method.
    if value.get("method").is_none()
        && value.get("id").is_some()
        && (value.get("result").is_some() || value.get("error").is_some())
    {
        link.handle_response(&value);
        return None;
    }
    // Notifications from the client (no id) get no reply.
    let raw_id = value.get("id")?.clone();
    if let Some(bucket) = &conn.bucket {
        if !bucket.lock().unwrap().try_take() {
            let id = serde_json::from_value::<RequestId>(raw_id).ok();
            return Some(err_response(
                id.as_ref(),
                error_code::RATE_LIMITED,
                "request rate limit exceeded; retry later",
            ));
        }
    }
    let req: Request = match serde_json::from_value(value) {
        Ok(r) => r,
        Err(e) => {
            return Some(err_response(
                None,
                error_code::INVALID_REQUEST,
                format!("invalid request: {e}"),
            ))
        }
    };
    if req.method != method::INITIALIZE && !*initialized {
        return Some(err_response(
            Some(&req.id),
            error_code::INVALID_REQUEST,
            "not initialized: call `initialize` first",
        ));
    }
    if let Some(scope) = &conn.scope {
        if !plugin_allows(&req.method) {
            // Known protocol methods are denied; unknown ones do not exist.
            let (code, msg) = if pipishrimp_protocol::method_all::ALL.contains(&req.method.as_str())
            {
                (
                    error_code::SCOPE_DENIED,
                    format!(
                        "method {} is not available to plugin '{}'",
                        req.method, scope.name
                    ),
                )
            } else {
                (
                    error_code::METHOD_NOT_FOUND,
                    format!("method not found: {}", req.method),
                )
            };
            return Some(err_response(Some(&req.id), code, msg));
        }
    }
    // `run.start` can take minutes: answer it from a task so the read loop keeps
    // serving `permission.respond` / `turn.cancel` meanwhile.
    if req.method == method::RUN_START {
        let rp: RunStartParams = match params(req.params.clone()) {
            Ok(p) => p,
            Err(RpcFail(code, msg)) => return Some(err_response(Some(&req.id), code, msg)),
        };
        if let Err(RpcFail(code, msg)) = require_tool_gate(runtime, rp.overrides.tool_gate) {
            return Some(err_response(Some(&req.id), code, msg));
        }
        if let Err(m) = rp.overrides.validate() {
            return Some(err_response(Some(&req.id), error_code::INVALID_PARAMS, m));
        }
        let runtime = runtime.clone();
        let out = out_tx.clone();
        let id = req.id.clone();
        let closed = conn.closed.clone();
        tokio::spawn(async move {
            let Some(res) = run_start_for_conn(&runtime, rp, &closed).await else {
                return;
            };
            let reply = match res {
                Ok(r) => ok_response(&id, serde_json::to_value(r).unwrap()),
                Err(e) => {
                    let RpcFail(code, msg) = e.into();
                    err_response(Some(&id), code, msg)
                }
            };
            let _ = out.send(reply.to_string());
        });
        return None;
    }
    // `session.compact` (a model request on the whole history) and `models.list` (a provider
    // request) are answered from a task too: meanwhile the read loop keeps reading this client's
    // `turn.cancel` (which can stop the compaction), answers to our calls, and its disconnect.
    if req.method == method::SESSION_COMPACT {
        let c: SessionCompactParams = match params(req.params.clone()) {
            Ok(c) => c,
            Err(RpcFail(code, msg)) => return Some(err_response(Some(&req.id), code, msg)),
        };
        if let Err(RpcFail(code, msg)) = require_owned(runtime, conn, &c.session_id) {
            return Some(err_response(Some(&req.id), code, msg));
        }
        // A plugin's compactions count against its turn limit, with its running turns (and a
        // running compaction marks its session busy, so turns count it too).
        let at_limit = conn.scope.as_ref().is_some_and(|s| {
            runtime.running_turns_of(conn.id) >= s.limits.max_concurrent_turns as usize
        });
        let permit = match &conn.compactions {
            None => None,
            Some(_) if at_limit => {
                return Some(err_response(
                    Some(&req.id),
                    error_code::LIMIT_EXCEEDED,
                    "too many turns or compactions at once for this plugin".to_string(),
                ))
            }
            Some(sem) => match sem.clone().try_acquire_owned() {
                Ok(p) => Some(p),
                Err(_) => {
                    return Some(err_response(
                        Some(&req.id),
                        error_code::LIMIT_EXCEEDED,
                        "too many compactions at once for this plugin".to_string(),
                    ))
                }
            },
        };
        let runtime = runtime.clone();
        let out = out_tx.clone();
        let id = req.id.clone();
        let closed = conn.closed.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if closed.is_cancelled() {
                return;
            }
            let reply = tokio::select! {
                biased;
                _ = closed.cancelled() => {
                    runtime.cancel_turn(&c.session_id, None);
                    return;
                }
                res = runtime.compact_session(&c.session_id, c.instructions) => match res {
                    Ok(o) => ok_response(
                        &id,
                        serde_json::to_value(SessionCompactResult {
                            compacted: o.compacted,
                            before_tokens: o.before_tokens,
                            after_tokens: o.after_tokens,
                            summarized_messages: o.summarized_messages as u64,
                            reason: o.reason,
                        })
                        .unwrap(),
                    ),
                    Err(e) => {
                        let RpcFail(code, msg) = e.into();
                        err_response(Some(&id), code, msg)
                    }
                }
            };
            let _ = out.send(reply.to_string());
        });
        return None;
    }
    if req.method == method::MODELS_LIST {
        if let Some(catalog) = options.models.clone() {
            let m: ModelsListParams = if req.params.is_null() {
                Default::default()
            } else {
                match params(req.params.clone()) {
                    Ok(m) => m,
                    Err(RpcFail(code, msg)) => return Some(err_response(Some(&req.id), code, msg)),
                }
            };
            let out = out_tx.clone();
            let id = req.id.clone();
            tokio::spawn(async move {
                let reply = match catalog.list(m.provider_id.as_deref()).await {
                    Ok((provider, models)) => ok_response(
                        &id,
                        serde_json::to_value(ModelsListResult { models, provider }).unwrap(),
                    ),
                    Err(CatalogError::NotConfigured(msg)) => {
                        err_response(Some(&id), error_code::PROVIDER_NOT_CONFIGURED, msg)
                    }
                    Err(CatalogError::Failed(msg)) => {
                        err_response(Some(&id), error_code::INTERNAL_ERROR, msg)
                    }
                };
                let _ = out.send(reply.to_string());
            });
            return None;
        }
    }
    match dispatch(runtime, options, conn, link, &req, initialized).await {
        Ok(result) => Some(ok_response(&req.id, result)),
        Err(RpcFail(code, msg)) => Some(err_response(Some(&req.id), code, msg)),
    }
}

/// Like `crate::run::run_start`, but stops cleanly when the connection closes:
/// checks `closed` before creating the session, after it exists, and again right
/// after starting the turn so EOF cannot leave an uncancelled turn running.
async fn run_start_for_conn(
    runtime: &SessionRuntime,
    p: RunStartParams,
    closed: &CancellationToken,
) -> Option<Result<RunResult, RuntimeError>> {
    if closed.is_cancelled() {
        return None;
    }
    let meta = match runtime
        .create_session(SessionCreateParams {
            title: p.title,
            project_folder: p.project_folder,
            model: p.model.clone(),
        })
        .await
    {
        Ok(m) => m,
        Err(e) => return Some(Err(e)),
    };
    if closed.is_cancelled() {
        return None;
    }
    let session_id = meta.id;
    let completion = CompletionContract::from_request(
        &p.accept_commands,
        &p.overrides.acceptance_commands,
        p.max_repair_turns,
        p.overrides.require_delivery_report,
    );
    let has_contract = completion.is_some();
    // Subscribe before sending so the terminal event cannot be missed.
    let mut rx = runtime.subscribe();
    let turn_id = match runtime
        .send_turn(
            &session_id,
            &p.text,
            TurnOptions {
                model: p.model,
                permission_mode: p.permission_mode,
                completion,
                system_prompt: p.overrides.system_prompt,
                system_prompt_suffix: p.overrides.system_prompt_suffix,
                allowed_tools: p.overrides.allowed_tools,
                max_tool_rounds: p.overrides.max_tool_rounds,
                provider: p.overrides.provider,
                path_rewrites: p.overrides.path_rewrites,
                tool_gate: p.overrides.tool_gate.unwrap_or(false),
                context_window: p.overrides.context_window,
                effort: p.overrides.effort,
                orchestrator: p.overrides.orchestrator,
                continuation: false,
                images: vec![],
                unattended: p.overrides.unattended,
            },
        )
        .await
    {
        Ok(id) => id,
        Err(e) => return Some(Err(e)),
    };
    if closed.is_cancelled() {
        runtime.cancel_turn(&session_id, Some(&turn_id));
        return None;
    }

    let mine =
        |e: &EventEnvelope| e.session_id == session_id && e.turn_id.as_deref() == Some(&turn_id);
    let mut completion_state: Option<(CompletionState, Option<String>)> = None;
    let mut cancelled = false;
    let fold = |completion_state: &mut Option<(CompletionState, Option<String>)>,
                cancelled: &mut bool,
                ev: &Event|
     -> Option<(RunState, Option<String>)> {
        match ev {
            Event::StatusUpdate { message } if message == TURN_CANCELLED_MESSAGE => {
                *cancelled = true;
                None
            }
            Event::CompletionUpdate { state, detail } => {
                *completion_state = Some((*state, detail.clone()));
                None
            }
            Event::TurnComplete { .. } => Some(if *cancelled {
                (RunState::Error, Some("cancelled".to_string()))
            } else if !has_contract {
                (RunState::Complete, None)
            } else if matches!(*completion_state, Some((CompletionState::Accepted, _))) {
                (RunState::Accepted, None)
            } else {
                (
                    RunState::Error,
                    Some("turn ended without an acceptance verdict".to_string()),
                )
            }),
            Event::Error { error, .. } => Some(match completion_state {
                Some((CompletionState::Rejected, detail)) => (
                    RunState::Rejected,
                    detail.clone().or_else(|| Some(error.clone())),
                ),
                _ => (RunState::Error, Some(error.clone())),
            }),
            _ => None,
        }
    };
    let (state, detail) = loop {
        let recv = tokio::select! {
            biased;
            _ = closed.cancelled() => {
                runtime.cancel_turn(&session_id, Some(&turn_id));
                return None;
            }
            r = rx.recv() => r,
        };
        match recv {
            Ok(env) if mine(&env) => {
                if let Some(done) = fold(&mut completion_state, &mut cancelled, &env.event) {
                    break done;
                }
            }
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => {
                completion_state = None;
                cancelled = false;
                let replay = match runtime.replay(&session_id, 0) {
                    Ok(r) => r,
                    Err(e) => return Some(Err(e)),
                };
                let mut done = None;
                for env in replay.events.iter().filter(|e| mine(e)) {
                    if let Some(d) = fold(&mut completion_state, &mut cancelled, &env.event) {
                        done = Some(d);
                        break;
                    }
                }
                if let Some(d) = done {
                    break d;
                }
            }
            Err(broadcast::error::RecvError::Closed) => {
                break (RunState::Error, Some("event stream closed".to_string()))
            }
        }
    };
    Some(Ok(RunResult {
        session_id,
        turn_id,
        state,
        detail,
    }))
}

/// `toolGate: true` is only accepted when the client advertised `tool_gate`:
/// refusing up front beats denying every call later.
fn require_tool_gate(runtime: &SessionRuntime, tool_gate: Option<bool>) -> Result<(), RpcFail> {
    if tool_gate == Some(true) && !runtime.client_has(pipishrimp_protocol::capability::TOOL_GATE) {
        return Err(RpcFail(
            error_code::INVALID_PARAMS,
            "toolGate requires the client to advertise the `tool_gate` capability in `initialize`"
                .into(),
        ));
    }
    Ok(())
}

/// Methods a plugin connection may call (on sessions it owns).
fn plugin_allows(m: &str) -> bool {
    matches!(
        m,
        method::INITIALIZE
            | method::SESSION_CREATE
            | method::SESSION_RESUME
            | method::SESSION_LIST
            | method::SESSION_MESSAGES
            | method::SESSION_COMPACT
            | method::TURN_SEND
            | method::TURN_CANCEL
            | method::TURN_INJECT
            | method::SESSION_UNDO
            | method::AGENT_LIST
            | method::AGENT_CANCEL
            | method::EVENTS_REPLAY
    )
}

fn scope_denied(msg: impl Into<String>) -> RpcFail {
    RpcFail(error_code::SCOPE_DENIED, msg.into())
}

/// Plugin connections: `session_id` must be a session this connection owns.
/// The error is the same whether the session exists or not.
fn require_owned(runtime: &SessionRuntime, conn: &Conn, session_id: &str) -> Result<(), RpcFail> {
    let Some(scope) = &conn.scope else {
        return Ok(());
    };
    match runtime.owners().access(session_id, &scope.name, conn.id) {
        Access::Owned => Ok(()),
        _ => Err(scope_denied("session not accessible to this connection")),
    }
}

fn internal(e: impl std::fmt::Display) -> RpcFail {
    RpcFail(error_code::INTERNAL_ERROR, e.to_string())
}

fn to_json<T: serde::Serialize>(v: T) -> Result<Value, RpcFail> {
    serde_json::to_value(v).map_err(internal)
}

/// Sessions of `pipishrimp research` experiment agents run in git worktrees under
/// `<repo>/.pipishrimp/research/wt/<name>`: automation noise. They stay in storage and reachable
/// by id (resume, rename, delete) but are not listed. Kept out of `SessionStore::list_sessions`
/// on purpose: internal callers (the delete cascade over a session's workers) need the full set.
fn is_research_experiment_session(meta: &crate::traits::SessionMeta) -> bool {
    meta.project_folder
        .as_deref()
        .map(|f| f.replace('\\', "/"))
        .and_then(|f| {
            f.split_once("/.pipishrimp/research/wt/")
                .map(|(_, rest)| !rest.is_empty())
        })
        .unwrap_or(false)
}

fn summary(runtime: &SessionRuntime, meta: crate::traits::SessionMeta) -> SessionSummary {
    runtime.summarize(meta)
}

async fn dispatch(
    runtime: &SessionRuntime,
    options: &ServeOptions,
    conn: &Conn,
    link: &Arc<ClientLink>,
    req: &Request,
    initialized: &mut bool,
) -> Result<Value, RpcFail> {
    let p = req.params.clone();
    match req.method.as_str() {
        method::INITIALIZE if conn.scope.is_some() => {
            plugin_initialize(runtime, options, conn, link, p, initialized)
        }
        method::INITIALIZE => {
            let ip: InitializeParams = params(p)?;
            let version = negotiate_protocol(
                ip.min_protocol_version.unwrap_or(ip.protocol_version),
                ip.protocol_version,
            )
            .map_err(|m| RpcFail(error_code::INVALID_PARAMS, m))?;
            *initialized = true;
            // Capability negotiation: tools backed by what the client advertised
            // show up in `list_tools` from now on.
            link.set_capabilities(ip.capabilities.clone());
            runtime.deps().tools.attach_client(Some(link.clone()));
            runtime.attach_client(Some(link.clone()));
            let tools = runtime
                .deps()
                .tools
                .list_tools()
                .into_iter()
                .map(|t| t.name)
                .collect();
            to_json(initialize_result(version, options, tools))
        }
        method::SESSION_CREATE => {
            let cp: SessionCreateParams = if p.is_null() {
                Default::default()
            } else {
                params(p)?
            };
            let created = match &conn.scope {
                None => runtime.create_session(cp).await?,
                Some(scope) => {
                    if !scope.may_create_sessions {
                        return Err(scope_denied("this plugin may not create sessions"));
                    }
                    runtime
                        .create_session_for_plugin(cp, &scope.name, conn.id, scope.max_sessions)
                        .await?
                }
            };
            let meta = summary(runtime, created);
            to_json(SessionCreateResult {
                session_id: meta.session_id.clone(),
                session: meta,
            })
        }
        method::SESSION_RESUME => {
            let r: SessionRef = params(p)?;
            if let Some(scope) = &conn.scope {
                match runtime.owners().access(&r.session_id, &scope.name, conn.id) {
                    Access::Owned => {}
                    // The plugin reconnected: take its own detached session back.
                    Access::Detached => {
                        let adopted = runtime.adopt_session(
                            &r.session_id,
                            &scope.name,
                            conn.id,
                            scope.max_sessions,
                        )?;
                        if !adopted {
                            return Err(scope_denied("session not accessible to this connection"));
                        }
                    }
                    Access::Denied => {
                        return Err(scope_denied("session not accessible to this connection"))
                    }
                }
            }
            let (meta, count, last_seq) = runtime.resume_session(&r.session_id).await?;
            let meta = summary(runtime, meta);
            let recent = runtime
                .recent_messages(&r.session_id, 6, 800)
                .await?
                .into_iter()
                .map(|(role, text)| pipishrimp_protocol::RecentMessage {
                    role: if role == crate::traits::Role::User {
                        "user"
                    } else {
                        "assistant"
                    }
                    .into(),
                    text,
                })
                .collect();
            to_json(SessionResumeResult {
                session_id: meta.session_id.clone(),
                session: meta,
                message_count: count as u64,
                last_seq,
                recent,
            })
        }
        method::SESSION_LIST => {
            let lp: SessionListParams = if p.is_null() {
                Default::default()
            } else {
                params(p)?
            };
            // Worker sessions of orchestrator mode are listed through `agent.list`.
            // Plugin-created sessions are hidden from the primary client unless asked for;
            // a plugin sees only its own.
            let sessions = runtime.list_sessions().await?;
            to_json(SessionListResult {
                sessions: sessions
                    .into_iter()
                    .filter(|m| m.parent_session_id.is_none())
                    .filter(|m| !is_research_experiment_session(m))
                    .filter(|m| match &conn.scope {
                        None => {
                            lp.include_plugin_sessions
                                || runtime.owners().plugin_of(&m.id).is_none()
                        }
                        Some(scope) => {
                            runtime.owners().access(&m.id, &scope.name, conn.id) == Access::Owned
                        }
                    })
                    .map(|m| summary(runtime, m))
                    .collect(),
            })
        }
        method::TURN_SEND => {
            let t: TurnSendParams = params(p)?;
            require_tool_gate(runtime, t.overrides.tool_gate)?;
            t.overrides
                .validate()
                .map_err(|m| RpcFail(error_code::INVALID_PARAMS, m))?;
            let mut permission_mode = t.permission_mode;
            if let Some(scope) = &conn.scope {
                require_owned(runtime, conn, &t.session_id)?;
                // Things a plugin must not reach through a turn: shell acceptance
                // commands (no permission gate), a custom LLM endpoint/key, and
                // orchestrator mode unless granted.
                if !t.accept_commands.is_empty() || !t.overrides.acceptance_commands.is_empty() {
                    return Err(scope_denied("plugins may not run acceptance commands"));
                }
                if t.overrides.provider.is_some() {
                    return Err(scope_denied("plugins may not override the LLM provider"));
                }
                if t.overrides.orchestrator.is_some() && !scope.may_use_orchestrator {
                    return Err(scope_denied("this plugin may not use orchestrator mode"));
                }
                if !runtime.is_busy(&t.session_id)
                    && runtime.running_turns_of(conn.id)
                        >= scope.limits.max_concurrent_turns as usize
                {
                    return Err(RpcFail(
                        error_code::LIMIT_EXCEEDED,
                        format!(
                            "at most {} concurrent running turns per plugin connection",
                            scope.limits.max_concurrent_turns
                        ),
                    ));
                }
                // The scope's ceiling applies to the requested mode and to the
                // runtime default used when none is requested.
                if scope.max_permission_mode.is_some() {
                    let wanted =
                        permission_mode.unwrap_or(runtime.config().default_permission_mode);
                    permission_mode = Some(clamp_mode(wanted, scope.max_permission_mode));
                }
            }
            // Per-turn override wins; otherwise the persisted `config.set "orchestrator"`
            // (never for a plugin without orchestrator rights).
            let orchestrator = match t.overrides.orchestrator.clone() {
                Some(o) => Some(o),
                None if conn.scope.as_ref().is_some_and(|s| !s.may_use_orchestrator) => None,
                None => options
                    .config
                    .get(CONFIG_KEY_ORCHESTRATOR)
                    .map_err(internal)?
                    .and_then(|v| serde_json::from_value::<OrchestratorConfig>(v).ok()),
            };
            let completion = CompletionContract::from_request(
                &t.accept_commands,
                &t.overrides.acceptance_commands,
                t.max_repair_turns,
                t.overrides.require_delivery_report,
            );
            let turn_id = runtime
                .send_turn(
                    &t.session_id,
                    &t.text,
                    TurnOptions {
                        model: t.model,
                        permission_mode,
                        completion,
                        system_prompt: t.overrides.system_prompt,
                        system_prompt_suffix: t.overrides.system_prompt_suffix,
                        allowed_tools: t.overrides.allowed_tools,
                        max_tool_rounds: t.overrides.max_tool_rounds,
                        provider: t.overrides.provider,
                        path_rewrites: t.overrides.path_rewrites,
                        tool_gate: t.overrides.tool_gate.unwrap_or(false),
                        context_window: t.overrides.context_window,
                        effort: t.overrides.effort,
                        orchestrator,
                        continuation: false,
                        images: t.images,
                        unattended: t.overrides.unattended,
                    },
                )
                .await?;
            Ok(serde_json::to_value(TurnSendResult { turn_id }).unwrap())
        }
        method::SESSION_COMPACT => {
            let c: SessionCompactParams = params(p)?;
            require_owned(runtime, conn, &c.session_id)?;
            let o = runtime
                .compact_session(&c.session_id, c.instructions)
                .await?;
            to_json(SessionCompactResult {
                compacted: o.compacted,
                before_tokens: o.before_tokens,
                after_tokens: o.after_tokens,
                summarized_messages: o.summarized_messages as u64,
                reason: o.reason,
            })
        }
        method::SESSION_UNDO => {
            let r: SessionRef = params(p)?;
            require_owned(runtime, conn, &r.session_id)?;
            let out = runtime.undo_last_turn(&r.session_id).await?;
            let s = |p: &std::path::PathBuf| p.to_string_lossy().into_owned();
            to_json(match out {
                None => pipishrimp_protocol::SessionUndoResult::default(),
                Some(u) => pipishrimp_protocol::SessionUndoResult {
                    undone: true,
                    turn_id: Some(u.turn_id),
                    restored: u.restored.iter().map(s).collect(),
                    removed: u.removed.iter().map(s).collect(),
                    failed: u
                        .failed
                        .iter()
                        .map(|(p, why)| format!("{}: {why}", p.display()))
                        .collect(),
                    changed: u.changed_since.iter().map(s).collect(),
                },
            })
        }
        method::SESSION_MESSAGES => {
            let r: SessionRef = params(p)?;
            require_owned(runtime, conn, &r.session_id)?;
            let messages = runtime
                .history(&r.session_id)
                .await?
                .into_iter()
                .filter(|m| m.role != crate::traits::Role::System)
                .map(|m| pipishrimp_protocol::HistoryMessage {
                    role: match m.role {
                        crate::traits::Role::Assistant => "assistant",
                        crate::traits::Role::Tool => "tool",
                        _ => "user",
                    }
                    .into(),
                    content: m.content,
                    tool_calls: m.tool_calls,
                    tool_call_id: m.tool_call_id,
                    is_error: m.is_error,
                    images: m.images,
                })
                .collect();
            to_json(pipishrimp_protocol::SessionMessagesResult { messages })
        }
        method::SESSION_RENAME => {
            let r: SessionRenameParams = params(p)?;
            runtime.rename_session(&r.session_id, &r.title).await?;
            Ok(serde_json::json!({}))
        }
        method::SESSION_DELETE => {
            let r: SessionRef = params(p)?;
            runtime.delete_session(&r.session_id).await?;
            to_json(SessionDeleteResult { deleted: true })
        }
        method::TURN_INJECT => {
            let c: pipishrimp_protocol::TurnInjectParams = params(p)?;
            require_owned(runtime, conn, &c.session_id)?;
            to_json(pipishrimp_protocol::TurnInjectResult {
                accepted: runtime.inject(&c.session_id, &c.text),
            })
        }
        method::TURN_CANCEL => {
            let c: TurnCancelParams = params(p)?;
            require_owned(runtime, conn, &c.session_id)?;
            let cancelled = runtime.cancel_turn(&c.session_id, c.turn_id.as_deref());
            to_json(TurnCancelResult { cancelled })
        }
        method::AGENT_LIST => {
            let a: AgentListParams = params(p)?;
            require_owned(runtime, conn, &a.session_id)?;
            to_json(AgentListResult {
                agents: runtime.agents(&a.session_id),
            })
        }
        method::AGENT_CANCEL => {
            let a: AgentCancelParams = params(p)?;
            if conn.scope.is_some() {
                // Only agents of sessions this connection owns; unknown ids look the same.
                let mine = runtime.owners().sessions_of(conn.id).iter().any(|sid| {
                    runtime
                        .agents(sid)
                        .iter()
                        .any(|ag| ag.agent_id == a.agent_id)
                });
                if !mine {
                    return Err(scope_denied("agent not accessible to this connection"));
                }
            }
            to_json(AgentCancelResult {
                cancelled: runtime.cancel_agent(&a.agent_id),
            })
        }
        method::PERMISSION_RESPOND => {
            if conn.scope.is_some() {
                return Err(scope_denied("plugins cannot answer permission requests"));
            }
            let r: PermissionRespondParams = params(p)?;
            if runtime.respond_permission(&r.request_id, r.decision) {
                Ok(json!({}))
            } else {
                Err(RpcFail(
                    error_code::INVALID_PARAMS,
                    format!("unknown permission request {}", r.request_id),
                ))
            }
        }
        method::EVENTS_REPLAY => {
            let r: EventsReplayParams = params(p)?;
            require_owned(runtime, conn, &r.session_id)?;
            let replay = runtime.replay(&r.session_id, r.after_seq)?;
            to_json(EventsReplayResult {
                events: replay.events,
                truncated: replay.truncated,
            })
        }
        method::MODELS_LIST if conn.scope.is_some() => {
            Err(scope_denied("plugins cannot list models"))
        }
        method::MODELS_LIST => {
            let m: ModelsListParams = if p.is_null() {
                Default::default()
            } else {
                params(p)?
            };
            let catalog = options.models.as_ref().ok_or_else(|| {
                RpcFail(
                    error_code::PROVIDER_NOT_CONFIGURED,
                    "this core cannot list models".into(),
                )
            })?;
            match catalog.list(m.provider_id.as_deref()).await {
                Ok((provider, models)) => to_json(ModelsListResult { models, provider }),
                Err(CatalogError::NotConfigured(msg)) => {
                    Err(RpcFail(error_code::PROVIDER_NOT_CONFIGURED, msg))
                }
                Err(CatalogError::Failed(msg)) => Err(RpcFail(error_code::INTERNAL_ERROR, msg)),
            }
        }
        method::CONFIG_GET | method::CONFIG_SET if conn.scope.is_some() => {
            Err(scope_denied("plugins cannot access config"))
        }
        method::CONFIG_GET => {
            let g: ConfigGetParams = params(p)?;
            let value = match options.config.get(&g.key).map_err(internal)? {
                None => Value::Null,
                Some(v) if g.key == CONFIG_KEY_PROVIDER => {
                    match serde_json::from_value::<ProviderConfig>(v.clone()) {
                        Ok(pc) => to_json(pc.redacted())?,
                        Err(_) => redact_value(&v),
                    }
                }
                // The orchestrator config holds no secrets (models, role and profile names, prompts), and
                // its profile names are user-chosen: a name like "token-counter" must not be masked.
                Some(v) if g.key == CONFIG_KEY_ORCHESTRATOR => v,
                Some(v) => redact_value(&v),
            };
            to_json(ConfigGetResult { key: g.key, value })
        }
        method::CONFIG_SET => {
            let s: ConfigSetParams = params(p)?;
            if s.key == CONFIG_KEY_PROVIDER {
                // Deliberately generic error: serde's message could echo the apiKey.
                let pc: ProviderConfig = serde_json::from_value(s.value.clone()).map_err(|_| {
                    RpcFail(
                        error_code::INVALID_PARAMS,
                        "invalid provider config: expected {id, style, baseUrl?, model?, apiKey?}"
                            .into(),
                    )
                })?;
                if pc.id.trim().is_empty() || pc.style.trim().is_empty() {
                    return Err(RpcFail(
                        error_code::INVALID_PARAMS,
                        "invalid provider config: id and style must be non-empty".into(),
                    ));
                }
                options
                    .config
                    .set(&s.key, to_json(&pc)?)
                    .map_err(internal)?;
                if let Some(l) = &options.provider_listener {
                    l.provider_changed(&pc);
                }
            } else if s.key == CONFIG_KEY_ORCHESTRATOR {
                let oc: OrchestratorConfig =
                    serde_json::from_value(s.value.clone()).map_err(|e| {
                        RpcFail(
                            error_code::INVALID_PARAMS,
                            format!("invalid orchestrator config: {e}"),
                        )
                    })?;
                oc.validate().map_err(|e| {
                    RpcFail(
                        error_code::INVALID_PARAMS,
                        format!("invalid orchestrator config: {e}"),
                    )
                })?;
                options
                    .config
                    .set(&s.key, to_json(&oc)?)
                    .map_err(internal)?;
            } else {
                options.config.set(&s.key, s.value).map_err(internal)?;
            }
            to_json(ConfigSetResult { key: s.key })
        }
        other => Err(RpcFail(
            error_code::METHOD_NOT_FOUND,
            format!("method not found: {other}"),
        )),
    }
}

/// `initialize` of a plugin connection: version check, identity, and the
/// provider tools it offers (attached for the lifetime of the connection).
fn plugin_initialize(
    runtime: &SessionRuntime,
    options: &ServeOptions,
    conn: &Conn,
    link: &Arc<ClientLink>,
    p: Value,
    initialized: &mut bool,
) -> Result<Value, RpcFail> {
    let scope = conn.scope.as_ref().expect("plugin connection");
    if *initialized {
        return Err(RpcFail(
            error_code::INVALID_REQUEST,
            "already initialized".into(),
        ));
    }
    let ip: PluginInitializeParams = params(p)?;
    let version = negotiate_protocol(ip.protocol_version, ip.protocol_version)
        .map_err(|m| RpcFail(error_code::INVALID_PARAMS, m))?;
    if let Some(d) = &ip.plugin {
        if d.name != scope.name {
            return Err(RpcFail(
                error_code::INVALID_PARAMS,
                format!(
                    "plugin name '{}' does not match the name this connection was started for",
                    d.name
                ),
            ));
        }
        if !d.tools.is_empty() {
            if !scope.may_provide_tools {
                return Err(scope_denied("this plugin may not provide tools"));
            }
            let handle = runtime
                .attach_provider_with(
                    &scope.name,
                    link.clone(),
                    &d.tools,
                    ProviderOptions {
                        session_scoped: d.session_scoped_tools || scope.force_session_scoped_tools,
                        owner: Some(scope.name.clone()),
                    },
                )
                .map_err(|e| RpcFail(error_code::INVALID_PARAMS, e.to_string()))?;
            *conn.provider.lock().unwrap() = Some(handle);
        }
    }
    *initialized = true;
    // The primary client's link and capabilities are deliberately left alone.
    let tools = runtime
        .deps()
        .tools
        .list_tools()
        .into_iter()
        .map(|t| t.name)
        .collect();
    to_json(initialize_result(version, options, tools))
}

fn initialize_result(version: u32, options: &ServeOptions, tools: Vec<String>) -> InitializeResult {
    InitializeResult {
        protocol_version: version,
        min_protocol_version: Some(MIN_PROTOCOL_VERSION),
        max_protocol_version: Some(PROTOCOL_VERSION),
        schema_version: options.schema_version,
        core_version: env!("CARGO_PKG_VERSION").to_string(),
        tools,
    }
}
