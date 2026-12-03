//! NDJSON JSON-RPC 2.0 protocol server over any `AsyncRead` / `AsyncWrite`
//! pair (stdio, Unix socket, `tokio::io::duplex` in tests).
//!
//! Core -> client events are notifications `{"method":"event","params":<EventEnvelope>}`.
//! Extension beyond the protocol constants: `events.replay`
//! `{sessionId, afterSeq}` -> `{events, truncated}` for reconnecting clients,
//! and the `events.lagged` notification `{skipped}` when a slow client missed
//! live events (follow up with `events.replay`).

use crate::completion::CompletionContract;
use crate::runtime::{RuntimeConfig, RuntimeDeps, RuntimeError, SessionRuntime, TurnOptions};
use pipishrimp_protocol::{
    error_code, method, InitializeParams, InitializeResult, Notification, PermissionRespondParams,
    Request, RequestId, SessionCreateParams, SessionRef, TurnCancelParams, TurnSendParams,
    TurnSendResult, PROTOCOL_VERSION,
};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc};

pub const EVENTS_REPLAY: &str = "events.replay";
pub const EVENTS_LAGGED: &str = "events.lagged";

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

/// Serve one client connection on an existing runtime. Returns when the
/// reader hits EOF; running turns are cancelled at that point.
pub async fn serve_with_runtime<R, W>(
    reader: R,
    mut writer: W,
    runtime: SessionRuntime,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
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
                    params: json!({ "skipped": n }),
                },
                Err(broadcast::error::RecvError::Closed) => break,
            };
            if ev_out.send(serde_json::to_string(&note).unwrap()).is_err() {
                break;
            }
        }
    });

    let mut lines = BufReader::new(reader).lines();
    let mut initialized = false;
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let reply = handle_line(&runtime, &line, &mut initialized).await;
        if let Some(r) = reply {
            if out_tx.send(r.to_string()).is_err() {
                break;
            }
        }
    }

    runtime.cancel_all();
    event_task.abort();
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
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
            RuntimeError::SessionNotFound(_) => error_code::INVALID_PARAMS,
            RuntimeError::SessionBusy(_) => error_code::SESSION_BUSY,
            RuntimeError::Store(_) => error_code::INTERNAL_ERROR,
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
    match dispatch(runtime, &req, initialized).await {
        Ok(result) => Some(ok_response(&req.id, result)),
        Err(RpcFail(code, msg)) => Some(err_response(Some(&req.id), code, msg)),
    }
}

async fn dispatch(
    runtime: &SessionRuntime,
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
            let meta = runtime.create_session(cp).await?;
            Ok(json!({ "sessionId": meta.id, "session": meta }))
        }
        method::SESSION_RESUME => {
            let r: SessionRef = params(p)?;
            let (meta, count, last_seq) = runtime.resume_session(&r.session_id).await?;
            Ok(
                json!({ "sessionId": meta.id, "session": meta, "messageCount": count, "lastSeq": last_seq }),
            )
        }
        method::SESSION_LIST => {
            let sessions = runtime.list_sessions().await?;
            Ok(json!({ "sessions": sessions }))
        }
        method::TURN_SEND => {
            let t: TurnSendParams = params(p)?;
            let completion = (!t.accept_commands.is_empty())
                .then(|| CompletionContract::from_accept_commands(&t.accept_commands));
            let turn_id = runtime
                .send_turn(
                    &t.session_id,
                    &t.text,
                    TurnOptions {
                        model: t.model,
                        permission_mode: t.permission_mode,
                        completion,
                    },
                )
                .await?;
            Ok(serde_json::to_value(TurnSendResult { turn_id }).unwrap())
        }
        method::TURN_CANCEL => {
            let c: TurnCancelParams = params(p)?;
            let cancelled = runtime.cancel_turn(&c.session_id, c.turn_id.as_deref());
            Ok(json!({ "cancelled": cancelled }))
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
        EVENTS_REPLAY => {
            #[derive(serde::Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                session_id: String,
                #[serde(default)]
                after_seq: u64,
            }
            let r: P = params(p)?;
            let replay = runtime.replay(&r.session_id, r.after_seq)?;
            Ok(json!({ "events": replay.events, "truncated": replay.truncated }))
        }
        other => Err(RpcFail(
            error_code::METHOD_NOT_FOUND,
            format!("method not found: {other}"),
        )),
    }
}
