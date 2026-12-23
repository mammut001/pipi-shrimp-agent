//! NDJSON JSON-RPC client for the pipishrimp core protocol.

use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use pipishrimp_protocol::{
    method, AgentCancelParams, AgentCancelResult, AgentListParams, AgentListResult, AgentSummary,
    ClientKind, EventEnvelope, InitializeParams, InitializeResult, OrchestratorConfig,
    PermissionDecision, PermissionMode, PermissionRespondParams, RequestId, RpcError,
    SessionCreateParams, SessionRef, TurnCancelParams, TurnSendParams, TurnSendResult,
    MIN_PROTOCOL_VERSION, PROTOCOL_VERSION,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, Mutex};

pub type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
pub type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

/// A bidirectional NDJSON byte channel to a core. `guard` keeps any owned
/// resource (e.g. a child process) alive for as long as the client lives.
pub struct TransportIo {
    pub reader: BoxRead,
    pub writer: BoxWrite,
    pub guard: Option<Box<dyn Any + Send>>,
}

pub trait Transport: Send {
    fn into_io(self: Box<Self>) -> TransportIo;
}

/// Core running as a child process, speaking NDJSON over its stdio.
pub struct ChildTransport {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
}

impl ChildTransport {
    pub fn spawn(program: &str, args: &[String]) -> std::io::Result<Self> {
        let mut child = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }
}

impl Transport for ChildTransport {
    fn into_io(self: Box<Self>) -> TransportIo {
        let Self {
            child,
            stdin,
            stdout,
        } = *self;
        TransportIo {
            reader: Box::new(stdout),
            writer: Box::new(stdin),
            guard: Some(Box::new(child)),
        }
    }
}

/// In-memory transport (tests, in-process cores).
pub struct DuplexTransport {
    io: tokio::io::DuplexStream,
}

impl DuplexTransport {
    /// Returns (client end, server end).
    pub fn pair() -> (Self, tokio::io::DuplexStream) {
        let (a, b) = tokio::io::duplex(1 << 16);
        (Self { io: a }, b)
    }
    pub fn from_stream(io: tokio::io::DuplexStream) -> Self {
        Self { io }
    }
}

impl Transport for DuplexTransport {
    fn into_io(self: Box<Self>) -> TransportIo {
        let (r, w) = tokio::io::split(self.io);
        TransportIo {
            reader: Box::new(r),
            writer: Box::new(w),
            guard: None,
        }
    }
}

#[derive(Debug)]
pub enum ClientError {
    /// The core closed the connection.
    Closed,
    Rpc(RpcError),
    Io(std::io::Error),
    Json(serde_json::Error),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => write!(f, "connection to core closed"),
            Self::Rpc(e) => write!(f, "rpc error {}: {}", e.code, e.message),
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::Json(e) => write!(f, "invalid json: {e}"),
        }
    }
}
impl std::error::Error for ClientError {}
impl From<std::io::Error> for ClientError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
impl From<serde_json::Error> for ClientError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

type Pending = Arc<StdMutex<HashMap<i64, oneshot::Sender<Result<Value, ClientError>>>>>;

/// One entry of `session.list`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub session_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
    #[serde(default)]
    pub project_folder: Option<String>,
}

/// What `session.resume` tells a client (tolerant: older cores send only the id).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ResumeInfo {
    pub session_id: String,
    #[serde(default)]
    pub message_count: u64,
    /// The last few user/assistant messages, oldest first.
    #[serde(default)]
    pub recent: Vec<pipishrimp_protocol::RecentMessage>,
    #[serde(default)]
    pub session: Option<SessionSummary>,
}

struct Inner {
    writer: Mutex<BoxWrite>,
    pending: Pending,
    next_id: AtomicI64,
    _guard: StdMutex<Option<Box<dyn Any + Send>>>,
}

/// Cheaply cloneable JSON-RPC client. Events arrive on the receiver returned
/// by [`Client::connect`].
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

pub type EventRx = mpsc::UnboundedReceiver<EventEnvelope>;

impl Client {
    pub fn connect(transport: Box<dyn Transport>) -> (Client, EventRx) {
        let io = transport.into_io();
        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(read_loop(io.reader, pending.clone(), tx));
        let inner = Inner {
            writer: Mutex::new(io.writer),
            pending,
            next_id: AtomicI64::new(1),
            _guard: StdMutex::new(io.guard),
        };
        (
            Client {
                inner: Arc::new(inner),
            },
            rx,
        )
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().unwrap().insert(id, tx);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let mut line = serde_json::to_string(&msg)?;
        line.push('\n');
        {
            let mut w = self.inner.writer.lock().await;
            let res = async {
                w.write_all(line.as_bytes()).await?;
                w.flush().await
            }
            .await;
            if let Err(e) = res {
                self.inner.pending.lock().unwrap().remove(&id);
                return Err(e.into());
            }
        }
        rx.await.map_err(|_| ClientError::Closed)?
    }

    async fn call_typed<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<T, ClientError> {
        Ok(serde_json::from_value(self.call(method, params).await?)?)
    }

    pub async fn initialize(
        &self,
        client: ClientKind,
        capabilities: Vec<String>,
    ) -> Result<InitializeResult, ClientError> {
        let p = InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: Some(MIN_PROTOCOL_VERSION),
            client,
            capabilities,
        };
        self.call_typed(method::INITIALIZE, serde_json::to_value(p)?)
            .await
    }

    pub async fn session_create(
        &self,
        params: SessionCreateParams,
    ) -> Result<SessionRef, ClientError> {
        self.call_typed(method::SESSION_CREATE, serde_json::to_value(params)?)
            .await
    }

    /// Resume by full id, or by the start of one (the footer shows the first 8 characters).
    pub async fn session_resume(&self, session_id: &str) -> Result<ResumeInfo, ClientError> {
        let resume = |id: String| {
            self.call_typed::<ResumeInfo>(method::SESSION_RESUME, json!({ "sessionId": id }))
        };
        let err = match resume(session_id.to_string()).await {
            Err(ClientError::Rpc(e)) if e.message.starts_with("session not found") => e,
            other => return other,
        };
        if session_id.len() < 4 {
            return Err(ClientError::Rpc(err));
        }
        let mut ids: Vec<String> = self
            .session_list()
            .await?
            .into_iter()
            .map(|s| s.session_id)
            .filter(|id| id.starts_with(session_id))
            .collect();
        match ids.len() {
            0 => Err(ClientError::Rpc(err)),
            1 => resume(ids.remove(0)).await,
            n => Err(ClientError::Rpc(RpcError {
                message: format!(
                    "{n} sessions start with {session_id}: type more of the id (see /sessions)"
                ),
                ..err
            })),
        }
    }

    /// Accepts either a bare array or `{ "sessions": [...] }`.
    pub async fn session_list(&self) -> Result<Vec<SessionSummary>, ClientError> {
        let v = self.call(method::SESSION_LIST, json!({})).await?;
        let arr = match v {
            Value::Array(_) => v,
            Value::Object(mut m) => m.remove("sessions").unwrap_or(Value::Array(vec![])),
            _ => Value::Array(vec![]),
        };
        Ok(serde_json::from_value(arr)?)
    }

    /// `session.messages`: the whole stored conversation, oldest first.
    pub async fn session_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<pipishrimp_protocol::HistoryMessage>, ClientError> {
        let r: pipishrimp_protocol::SessionMessagesResult = self
            .call_typed(method::SESSION_MESSAGES, json!({ "sessionId": session_id }))
            .await?;
        Ok(r.messages)
    }

    /// `config.set` { key, value }. Cores that do not implement it answer
    /// method-not-found; callers may ignore that.
    pub async fn config_set(&self, key: &str, value: Value) -> Result<(), ClientError> {
        self.call(method::CONFIG_SET, json!({"key": key, "value": value}))
            .await
            .map(|_| ())
    }

    /// `session.rename`.
    pub async fn session_rename(&self, session_id: &str, title: &str) -> Result<(), ClientError> {
        self.call(
            method::SESSION_RENAME,
            json!({"sessionId": session_id, "title": title}),
        )
        .await
        .map(|_| ())
    }

    /// `session.delete` (removes the session and its messages for good).
    pub async fn session_delete(&self, session_id: &str) -> Result<(), ClientError> {
        self.call(method::SESSION_DELETE, json!({"sessionId": session_id}))
            .await
            .map(|_| ())
    }

    /// `session.delete` with `onlyIfEmpty`: a session with messages is left alone.
    pub async fn session_delete_if_empty(&self, session_id: &str) -> Result<(), ClientError> {
        let p = pipishrimp_protocol::SessionDeleteParams {
            session_id: session_id.to_string(),
            only_if_empty: true,
        };
        self.call(method::SESSION_DELETE, serde_json::to_value(p)?)
            .await
            .map(|_| ())
    }

    /// `session.compact`: summarise the older part of the session's context.
    pub async fn session_compact(
        &self,
        session_id: &str,
        instructions: Option<String>,
        model: Option<String>,
    ) -> Result<pipishrimp_protocol::SessionCompactResult, ClientError> {
        let p = pipishrimp_protocol::SessionCompactParams {
            session_id: session_id.to_string(),
            instructions,
            model,
        };
        self.call_typed(method::SESSION_COMPACT, serde_json::to_value(p)?)
            .await
    }

    /// Hand a message to the running turn; `false` when none is running.
    pub async fn turn_inject(&self, session_id: &str, text: &str) -> Result<bool, ClientError> {
        let r: pipishrimp_protocol::TurnInjectResult = self
            .call_typed(
                method::TURN_INJECT,
                serde_json::json!({ "sessionId": session_id, "text": text }),
            )
            .await?;
        Ok(r.accepted)
    }

    pub async fn session_undo(
        &self,
        session_id: &str,
    ) -> Result<pipishrimp_protocol::SessionUndoResult, ClientError> {
        self.call_typed(
            method::SESSION_UNDO,
            serde_json::json!({ "sessionId": session_id }),
        )
        .await
    }

    pub async fn turn_send(&self, params: TurnSendParams) -> Result<TurnSendResult, ClientError> {
        self.call_typed(method::TURN_SEND, serde_json::to_value(params)?)
            .await
    }

    /// `turn_send` for a turn that follows one that just ended: the core emits `turn_complete`
    /// a moment before the session counts as idle, so an immediate send can be refused with
    /// "already has a running turn". Retry that, and only that, for up to ~3 seconds.
    pub async fn turn_send_after_turn(
        &self,
        params: TurnSendParams,
    ) -> Result<TurnSendResult, ClientError> {
        let mut tries = 0;
        loop {
            match self.turn_send(params.clone()).await {
                Err(e) if tries < 30 && e.to_string().contains("already has a running turn") => {
                    tries += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                other => return other,
            }
        }
    }

    pub async fn turn_cancel(
        &self,

        session_id: &str,
        turn_id: Option<String>,
    ) -> Result<(), ClientError> {
        let p = TurnCancelParams {
            session_id: session_id.to_string(),
            turn_id,
        };
        self.call(method::TURN_CANCEL, serde_json::to_value(p)?)
            .await
            .map(|_| ())
    }

    /// `agent.list`: the workers spawned by an orchestrator session.
    pub async fn agent_list(&self, session_id: &str) -> Result<Vec<AgentSummary>, ClientError> {
        let p = AgentListParams {
            session_id: session_id.to_string(),
        };
        let r: AgentListResult = self
            .call_typed(method::AGENT_LIST, serde_json::to_value(p)?)
            .await?;
        Ok(r.agents)
    }

    /// `agent.cancel`: true when a running worker was cancelled.
    pub async fn agent_cancel(&self, agent_id: &str) -> Result<bool, ClientError> {
        let p = AgentCancelParams {
            agent_id: agent_id.to_string(),
        };
        let r: AgentCancelResult = self
            .call_typed(method::AGENT_CANCEL, serde_json::to_value(p)?)
            .await?;
        Ok(r.cancelled)
    }

    /// `config.set "orchestrator"`.
    pub async fn config_set_orchestrator(
        &self,
        cfg: &OrchestratorConfig,
    ) -> Result<(), ClientError> {
        self.config_set("orchestrator", serde_json::to_value(cfg)?)
            .await
    }

    pub async fn permission_respond(
        &self,
        request_id: &str,
        decision: PermissionDecision,
    ) -> Result<(), ClientError> {
        let p = PermissionRespondParams {
            request_id: request_id.to_string(),
            decision,
        };
        self.call(method::PERMISSION_RESPOND, serde_json::to_value(p)?)
            .await
            .map(|_| ())
    }
}

/// Convenience for building turn params.
pub fn turn_params(
    session_id: &str,
    text: &str,
    permission_mode: Option<PermissionMode>,
    accept: Vec<String>,
) -> TurnSendParams {
    TurnSendParams {
        session_id: session_id.to_string(),
        text: text.to_string(),
        model: None,
        execution_mode: None,
        permission_mode,
        accept_commands: accept,
        max_repair_turns: None,
        overrides: Default::default(),
        images: vec![],
    }
}

/// Per-turn orchestrator override (`TurnOverrides.orchestrator`); `None` leaves the params alone.
pub fn with_orchestrator(mut p: TurnSendParams, cfg: Option<OrchestratorConfig>) -> TurnSendParams {
    if cfg.is_some() {
        p.overrides.orchestrator = cfg;
    }
    p
}

async fn read_loop(
    reader: BoxRead,
    pending: Pending,
    events: mpsc::UnboundedSender<EventEnvelope>,
) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v.get("method").and_then(Value::as_str) == Some(method::EVENT) {
            if let Some(p) = v.get("params") {
                if let Ok(env) = serde_json::from_value::<EventEnvelope>(p.clone()) {
                    let _ = events.send(env);
                }
            }
            continue;
        }
        let Some(id) = v
            .get("id")
            .and_then(|i| serde_json::from_value::<RequestId>(i.clone()).ok())
        else {
            continue;
        };
        let RequestId::Num(id) = id else { continue };
        let tx = pending.lock().unwrap().remove(&id);
        if let Some(tx) = tx {
            let res = match v.get("error") {
                Some(e) if !e.is_null() => match serde_json::from_value::<RpcError>(e.clone()) {
                    Ok(e) => Err(ClientError::Rpc(e)),
                    Err(e) => Err(e.into()),
                },
                _ => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = tx.send(res);
        }
    }
    // EOF: fail everything still waiting; dropping `events` closes the stream.
    let drained: Vec<_> = pending.lock().unwrap().drain().collect();
    for (_, tx) in drained {
        let _ = tx.send(Err(ClientError::Closed));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// A scripted server end: reads one request line at a time.
    struct Server {
        lines: tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        w: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    }

    impl Server {
        async fn request(&mut self) -> Value {
            let line = self.lines.next_line().await.unwrap().expect("a request");
            serde_json::from_str(&line).unwrap()
        }
        async fn send(&mut self, v: Value) {
            self.w.write_all(format!("{v}\n").as_bytes()).await.unwrap();
        }
        async fn send_raw(&mut self, s: &str) {
            self.w.write_all(s.as_bytes()).await.unwrap();
        }
    }

    fn pair() -> (Client, EventRx, Server) {
        let (t, server_end) = DuplexTransport::pair();
        let (client, events) = Client::connect(Box::new(t));
        let (r, w) = tokio::io::split(server_end);
        let server = Server {
            lines: BufReader::new(r).lines(),
            w,
        };
        (client, events, server)
    }

    #[tokio::test]
    async fn a_call_gets_the_result_for_its_own_id() {
        let (client, _ev, mut s) = pair();
        let call = tokio::spawn(async move { client.call("ping", json!({"a": 1})).await });
        let req = s.request().await;
        assert_eq!(req["method"], "ping");
        assert_eq!(req["params"], json!({"a": 1}));
        s.send(json!({"jsonrpc":"2.0","id":req["id"],"result":{"ok":true}}))
            .await;
        assert_eq!(call.await.unwrap().unwrap(), json!({"ok": true}));
    }

    #[tokio::test]
    async fn concurrent_calls_are_matched_by_id_not_by_order() {
        let (client, _ev, mut s) = pair();
        let client = Arc::new(client);
        let (c1, c2) = (client.clone(), client.clone());
        let a = tokio::spawn(async move { c1.call("first", json!({})).await });
        let first = s.request().await;
        let b = tokio::spawn(async move { c2.call("second", json!({})).await });
        let second = s.request().await;
        assert_ne!(first["id"], second["id"]);
        // answer the later request first
        s.send(json!({"id":second["id"],"result":"two"})).await;
        s.send(json!({"id":first["id"],"result":"one"})).await;
        assert_eq!(a.await.unwrap().unwrap(), json!("one"));
        assert_eq!(b.await.unwrap().unwrap(), json!("two"));
    }

    #[tokio::test]
    async fn an_rpc_error_surfaces_with_code_and_message() {
        let (client, _ev, mut s) = pair();
        let call = tokio::spawn(async move { client.call("nope", json!({})).await });
        let req = s.request().await;
        s.send(json!({"id":req["id"],"error":{"code":-32601,"message":"no such method"}}))
            .await;
        let err = call.await.unwrap().unwrap_err();
        match &err {
            ClientError::Rpc(e) => {
                assert_eq!((e.code, e.message.as_str()), (-32601, "no such method"))
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(err.to_string(), "rpc error -32601: no such method");
    }

    #[tokio::test]
    async fn events_are_forwarded_and_garbage_lines_are_skipped() {
        let (client, mut ev, mut s) = pair();
        s.send_raw("\nnot json at all\n").await;
        s.send(json!({"jsonrpc":"2.0","id":"str-id","result":1}))
            .await; // string ids are not ours
        s.send(json!({"jsonrpc":"2.0","method":"event","params":
            {"sessionId":"s1","turnId":"t1","seq":7,"type":"text_delta","content":"hi"}}))
            .await;
        let env = ev.recv().await.expect("an event");
        assert_eq!((env.session_id.as_str(), env.seq), ("s1", 7));
        assert!(
            matches!(env.event, pipishrimp_protocol::Event::TextDelta { ref content } if content == "hi")
        );
        // the connection still works after the noise
        let call = tokio::spawn(async move { client.call("ping", json!({})).await });
        let req = s.request().await;
        s.send(json!({"id":req["id"],"result":null})).await;
        assert_eq!(call.await.unwrap().unwrap(), Value::Null);
    }

    #[tokio::test]
    async fn closing_the_connection_fails_waiting_calls_and_ends_the_event_stream() {
        let (client, mut ev, mut s) = pair();
        let call = tokio::spawn(async move { client.call("slow", json!({})).await });
        let _ = s.request().await;
        drop(s); // the core goes away without answering
        let err = call.await.unwrap().unwrap_err();
        assert!(matches!(err, ClientError::Closed), "{err:?}");
        assert_eq!(err.to_string(), "connection to core closed");
        assert!(
            ev.recv().await.is_none(),
            "event stream closes with the connection"
        );
    }
}

#[cfg(test)]
mod resume_prefix_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn core(ids: &'static [&'static str]) -> Client {
        let (t, server_end) = DuplexTransport::pair();
        let (client, events) = Client::connect(Box::new(t));
        tokio::spawn(async move {
            let _keep = events;
            let (r, mut w) = tokio::io::split(server_end);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["params"]["sessionId"].as_str().unwrap_or_default();
                let m = if req["method"] == "session.list" {
                    let list: Vec<Value> = ids.iter().map(|i| json!({"sessionId": i})).collect();
                    json!({"id": req["id"], "result": {"sessions": list}})
                } else if ids.contains(&id) {
                    json!({"id": req["id"], "result": {"sessionId": id}})
                } else {
                    let message = format!("session not found: {id}");
                    json!({"id": req["id"], "error": {"code": -32602, "message": message}})
                };
                w.write_all(format!("{m}\n").as_bytes()).await.unwrap();
            }
        });
        client
    }

    #[tokio::test]
    async fn resume_accepts_a_unique_id_prefix() {
        let c = core(&["bb83c8f6-cef6", "b535e992-543e", "b535aaaa-1111"]);
        let id = |r: Result<ResumeInfo, ClientError>| r.map(|i| i.session_id);
        assert_eq!(id(c.session_resume("bb83").await).unwrap(), "bb83c8f6-cef6");
        assert_eq!(
            id(c.session_resume("b535e992-543e").await).unwrap(),
            "b535e992-543e"
        );
        let e = c.session_resume("b535").await.unwrap_err().to_string();
        assert!(e.contains("2 sessions start with b535"), "{e}");
        for missing in ["zzzz", "bb", ""] {
            let e = c.session_resume(missing).await.unwrap_err().to_string();
            assert!(e.contains("session not found"), "{e}");
        }
    }
}
