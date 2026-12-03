//! NDJSON JSON-RPC 2.0 protocol server over any `AsyncRead` / `AsyncWrite`
//! pair (stdio, Unix socket, `tokio::io::duplex` in tests).
//!
//! Core -> client events are notifications `{"method":"event","params":<EventEnvelope>}`.
//! `events.replay` serves reconnecting clients; `events.lagged` tells a slow
//! client it missed live events. Method reference: docs/design/core-protocol.md.

use crate::capability::ClientLink;
use crate::completion::CompletionContract;
use crate::config::{redact_value, ServeOptions};
use crate::runtime::{RuntimeConfig, RuntimeDeps, RuntimeError, SessionRuntime, TurnOptions};
use pipishrimp_protocol::{
    error_code, method, AgentCancelParams, AgentCancelResult, AgentListParams, AgentListResult,
    ConfigGetParams, ConfigGetResult, ConfigSetParams, ConfigSetResult, EventsLaggedParams,
    EventsReplayParams, EventsReplayResult, InitializeParams, InitializeResult, Notification,
    OrchestratorConfig, PermissionRespondParams, ProviderConfig, Request, RequestId,
    RunStartParams, SessionCompactParams, SessionCompactResult, SessionCreateParams,
    SessionCreateResult, SessionListResult, SessionRef, SessionResumeResult, SessionSummary,
    TurnCancelParams, TurnCancelResult, TurnSendParams, TurnSendResult, CONFIG_KEY_ORCHESTRATOR,
    CONFIG_KEY_PROVIDER, PROTOCOL_VERSION,
};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc};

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
    let event_task = tokio::spawn(async move {
        loop {
            let note = match events.recv().await {
                Ok(env) => Notification {
                    jsonrpc: "2.0".into(),
                    method: method::EVENT.into(),
                    params: serde_json::to_value(&env).unwrap_or(Value::Null),
                },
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

    let link = ClientLink::new(out_tx.clone());
    let mut lines = BufReader::new(reader).lines();
    let mut initialized = false;
    let mut read_err = None;
    loop {
        let line = match lines.next_line().await {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(e) => {
                read_err = Some(e);
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let reply = handle_line(&runtime, &options, &out_tx, &link, &line, &mut initialized).await;
        if let Some(r) = reply {
            if out_tx.send(r.to_string()).is_err() {
                break;
            }
        }
    }

    // Fail in-flight capability calls first so turns unblock with a clear error.
    link.close();
    runtime.deps().tools.attach_client(None);
    runtime.attach_client(None);
    runtime.cancel_all();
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
            RuntimeError::SessionBusy(_) => error_code::SESSION_BUSY,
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
    value.get("id")?;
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
        let runtime = runtime.clone();
        let out = out_tx.clone();
        let id = req.id.clone();
        tokio::spawn(async move {
            let reply = match crate::run::run_start(&runtime, rp).await {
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
    match dispatch(runtime, options, link, &req, initialized).await {
        Ok(result) => Some(ok_response(&req.id, result)),
        Err(RpcFail(code, msg)) => Some(err_response(Some(&req.id), code, msg)),
    }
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

fn internal(e: impl std::fmt::Display) -> RpcFail {
    RpcFail(error_code::INTERNAL_ERROR, e.to_string())
}

fn to_json<T: serde::Serialize>(v: T) -> Result<Value, RpcFail> {
    serde_json::to_value(v).map_err(internal)
}

fn summary(meta: crate::traits::SessionMeta) -> SessionSummary {
    meta.into()
}

async fn dispatch(
    runtime: &SessionRuntime,
    options: &ServeOptions,
    link: &Arc<ClientLink>,
    req: &Request,
    initialized: &mut bool,
) -> Result<Value, RpcFail> {
    let p = req.params.clone();
    match req.method.as_str() {
        method::INITIALIZE => {
            let ip: InitializeParams = params(p)?;
            if ip.protocol_version != PROTOCOL_VERSION {
                return Err(RpcFail(
                    error_code::INVALID_PARAMS,
                    format!(
                        "unsupported protocol version {} (core speaks {PROTOCOL_VERSION})",
                        ip.protocol_version
                    ),
                ));
            }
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
            Ok(serde_json::to_value(InitializeResult {
                protocol_version: PROTOCOL_VERSION,
                core_version: env!("CARGO_PKG_VERSION").to_string(),
                tools,
            })
            .unwrap())
        }
        method::SESSION_CREATE => {
            let cp: SessionCreateParams = if p.is_null() {
                Default::default()
            } else {
                params(p)?
            };
            let meta = summary(runtime.create_session(cp).await?);
            to_json(SessionCreateResult {
                session_id: meta.session_id.clone(),
                session: meta,
            })
        }
        method::SESSION_RESUME => {
            let r: SessionRef = params(p)?;
            let (meta, count, last_seq) = runtime.resume_session(&r.session_id).await?;
            let meta = summary(meta);
            to_json(SessionResumeResult {
                session_id: meta.session_id.clone(),
                session: meta,
                message_count: count as u64,
                last_seq,
            })
        }
        method::SESSION_LIST => {
            // Worker sessions of orchestrator mode are listed through `agent.list`.
            let sessions = runtime.list_sessions().await?;
            to_json(SessionListResult {
                sessions: sessions
                    .into_iter()
                    .filter(|m| m.parent_session_id.is_none())
                    .map(summary)
                    .collect(),
            })
        }
        method::TURN_SEND => {
            let t: TurnSendParams = params(p)?;
            require_tool_gate(runtime, t.overrides.tool_gate)?;
            // Per-turn override wins; otherwise the persisted `config.set "orchestrator"`.
            let orchestrator = match t.overrides.orchestrator.clone() {
                Some(o) => Some(o),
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
                        permission_mode: t.permission_mode,
                        completion,
                        system_prompt: t.overrides.system_prompt,
                        allowed_tools: t.overrides.allowed_tools,
                        max_tool_rounds: t.overrides.max_tool_rounds,
                        provider: t.overrides.provider,
                        path_rewrites: t.overrides.path_rewrites,
                        tool_gate: t.overrides.tool_gate.unwrap_or(false),
                        context_window: t.overrides.context_window,
                        orchestrator,
                        continuation: false,
                    },
                )
                .await?;
            Ok(serde_json::to_value(TurnSendResult { turn_id }).unwrap())
        }
        method::SESSION_COMPACT => {
            let c: SessionCompactParams = params(p)?;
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
        method::TURN_CANCEL => {
            let c: TurnCancelParams = params(p)?;
            let cancelled = runtime.cancel_turn(&c.session_id, c.turn_id.as_deref());
            to_json(TurnCancelResult { cancelled })
        }
        method::AGENT_LIST => {
            let a: AgentListParams = params(p)?;
            to_json(AgentListResult {
                agents: runtime.agents(&a.session_id),
            })
        }
        method::AGENT_CANCEL => {
            let a: AgentCancelParams = params(p)?;
            to_json(AgentCancelResult {
                cancelled: runtime.cancel_agent(&a.agent_id),
            })
        }
        method::PERMISSION_RESPOND => {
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
            let replay = runtime.replay(&r.session_id, r.after_seq)?;
            to_json(EventsReplayResult {
                events: replay.events,
                truncated: replay.truncated,
            })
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
