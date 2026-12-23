//! Bridge between the desktop app and the `pipishrimp serve` core.
//!
//! Speaks NDJSON JSON-RPC 2.0 over the child's stdio. This module is
//! Tauri-free: events leave through the [`CoreEmitter`] trait so tests need no
//! window. The Tauri commands live in `commands::core`.

pub mod login_path;
pub mod process;

#[cfg(test)]
mod tests;

use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{oneshot, Mutex as AsyncMutex};
use tokio::time::timeout;

/// How long `stop()` waits for the core to leave on its own, and again after killing it.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// `None` once `stop()` has closed the pipe.
type CoreStdin = Arc<AsyncMutex<Option<ChildStdin>>>;

pub const EVENT_CORE: &str = "core-event";
pub const EVENT_EXIT: &str = "core-exit";
/// Core -> client JSON-RPC requests (`capability.invoke`) and their companion
/// notifications (`capability.cancel`). Payload: `{id?, method, params}`; answer
/// requests (those with an `id`) through [`CoreBridge::respond`] / `core_respond`.
pub const EVENT_REQUEST: &str = "core-request";

/// Sink for events destined to the frontend (same style as the engine `EventSink`).
pub trait CoreEmitter: Send + Sync + 'static {
    fn emit(&self, event: &str, payload: Value);
}

type PendingMap = HashMap<u64, oneshot::Sender<Result<Value, String>>>;

/// `None` once the child has gone: late requests fail instead of hanging.
struct Pending(Mutex<Option<PendingMap>>);

struct Running {
    generation: u64,
    stdin: CoreStdin,
    pending: Arc<Pending>,
    /// Set by `stop()` for this core only, so a later `start` cannot make an
    /// earlier core's death look wanted.
    stopping: Arc<AtomicBool>,
    kill: Option<oneshot::Sender<()>>,
    done: oneshot::Receiver<()>,
}

struct Shared {
    emitter: Arc<dyn CoreEmitter>,
    next_id: AtomicU64,
    next_generation: AtomicU64,
    running: AsyncMutex<Option<Running>>,
}

#[derive(Clone)]
pub struct CoreBridge(Arc<Shared>);

fn local_error(message: impl Into<String>) -> String {
    json!({ "code": -32099, "message": message.into() }).to_string()
}

impl CoreBridge {
    pub fn new(emitter: Arc<dyn CoreEmitter>) -> Self {
        Self(Arc::new(Shared {
            emitter,
            next_id: AtomicU64::new(1),
            next_generation: AtomicU64::new(1),
            running: AsyncMutex::new(None),
        }))
    }

    /// Spawn the real `pipishrimp serve` (idempotent).
    pub async fn start(&self) -> Result<(), String> {
        self.start_with(process::serve_command).await
    }

    /// Idempotently spawn the child built by `make`.
    pub async fn start_with(
        &self,
        make: impl FnOnce() -> Result<Command, String>,
    ) -> Result<(), String> {
        let mut guard = self.0.running.lock().await;
        if let Some(r) = guard.as_ref() {
            if !r.pending.is_closed() {
                return Ok(());
            }
        }
        *guard = None;
        let mut cmd = make()?;
        process::configure(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn core: {e}"))?;
        let stdin = child.stdin.take().ok_or("core stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("core stdout unavailable")?;
        let stderr = child.stderr.take().ok_or("core stderr unavailable")?;

        let generation = self.0.next_generation.fetch_add(1, Ordering::Relaxed);
        let pending = Arc::new(Pending(Mutex::new(Some(HashMap::new()))));
        let stopping = Arc::new(AtomicBool::new(false));

        // stderr -> tracing, never the protocol.
        let stderr_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            loop {
                match read_lossy_line(&mut reader).await {
                    Ok(Some(line)) => eprintln!("[pipishrimp] {line}"),
                    Ok(None) => break,
                    Err(e) => {
                        eprintln!("[pipishrimp] stderr read failed: {e}");
                        break;
                    }
                }
            }
        });

        let reader_pending = pending.clone();
        let emitter = self.0.emitter.clone();
        let reader_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_lossy_line(&mut reader).await {
                    Ok(Some(line)) => dispatch_line(&line, &reader_pending, emitter.as_ref()),
                    Ok(None) => break,
                    Err(e) => {
                        eprintln!("core stdout read failed: {e}");
                        break;
                    }
                }
            }
        });

        let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let bridge = self.clone();
        let sup_pending = pending.clone();
        let sup_stopping = stopping.clone();
        tokio::spawn(async move {
            let status = tokio::select! {
                s = child.wait() => s,
                _ = &mut kill_rx => {
                    let _ = child.kill().await;
                    child.wait().await
                }
            };
            // Drain what the child wrote before dying.
            // Grandchildren (e.g. MCP servers) can keep the pipes open after the
            // core dies; give the readers a moment to drain, then cut them off.
            for mut t in [reader_task, stderr_task] {
                if tokio::time::timeout(std::time::Duration::from_millis(500), &mut t)
                    .await
                    .is_err()
                {
                    t.abort();
                }
            }
            sup_pending.close("core process exited");
            let (code, crash_reason) = match status {
                Ok(s) => (s.code(), format!("exited: {s}")),
                Err(e) => (None, format!("wait failed: {e}")),
            };
            // Decide and emit under the `running` lock, which `start_with`
            // holds while it spawns: a core replaced right after this point
            // cannot then be reported as a crash to the frontend.
            {
                let mut g = bridge.0.running.lock().await;
                if g.as_ref().is_some_and(|r| r.generation == generation) {
                    *g = None;
                }
                // A generation issued after ours means this core was replaced,
                // so its death is not news. Compare with the latest one
                // spawned: the slot may already hold it, or be empty again.
                let latest = bridge.0.next_generation.load(Ordering::Relaxed) - 1;
                let replaced = latest != generation;
                if !replaced {
                    // Only a stop that named this core counts as wanted; the
                    // flag dies with the generation.
                    let reason = if sup_stopping.load(Ordering::SeqCst) {
                        "stopped".to_string()
                    } else {
                        crash_reason
                    };
                    bridge
                        .0
                        .emitter
                        .emit(EVENT_EXIT, json!({ "code": code, "reason": reason }));
                }
            }
            let _ = done_tx.send(());
        });

        *guard = Some(Running {
            generation,
            stdin: Arc::new(AsyncMutex::new(Some(stdin))),
            pending,
            stopping,
            kill: Some(kill_tx),
            done: done_rx,
        });
        Ok(())
    }

    /// Send one JSON-RPC request. `Err` is a JSON string of `{code,message,data?}`.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let (stdin, pending) = {
            let g = self.0.running.lock().await;
            let r = g.as_ref().ok_or_else(|| local_error("core not started"))?;
            (r.stdin.clone(), r.pending.clone())
        };
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        if !pending.insert(id, tx) {
            return Err(local_error("core has exited"));
        }
        let line = serde_json::to_string(&json!({
            "id": id, "jsonrpc": "2.0", "method": method, "params": params,
        }))
        .map_err(|e| local_error(e.to_string()))?;
        if let Err(e) = write_line(&stdin, &line).await {
            pending.remove(id);
            return Err(local_error(format!("failed to write to core: {e}")));
        }
        match rx.await {
            Ok(r) => r,
            Err(_) => Err(local_error("core exited before responding")),
        }
    }

    /// Answer a core -> client request received via [`EVENT_REQUEST`].
    /// `id` must be the id from the payload (string or number). `Err` carries
    /// the JSON-RPC error object (`{code, message, data?}`).
    pub async fn respond(&self, id: Value, outcome: Result<Value, Value>) -> Result<(), String> {
        if !(id.is_string() || id.is_number()) {
            return Err(local_error("respond: id must be a string or number"));
        }
        let msg = match outcome {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(err) => {
                let well_formed = err.get("code").is_some_and(Value::is_i64)
                    && err.get("message").is_some_and(Value::is_string);
                let err = if well_formed {
                    err
                } else {
                    let message = err
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| err.to_string());
                    json!({ "code": -32603, "message": message })
                };
                json!({ "jsonrpc": "2.0", "id": id, "error": err })
            }
        };
        let stdin = {
            let g = self.0.running.lock().await;
            g.as_ref()
                .ok_or_else(|| local_error("core not started"))?
                .stdin
                .clone()
        };
        let line = serde_json::to_string(&msg).map_err(|e| local_error(e.to_string()))?;
        write_line(&stdin, &line)
            .await
            .map_err(|e| local_error(format!("failed to write to core: {e}")))
    }

    /// Stop the child (if any) and wait for it to be reaped. Closing its stdin
    /// lets the core cancel running turns and kill their commands, which run in
    /// their own sessions and would outlive a killed core. It is killed only if
    /// it has not left after [`STOP_GRACE`].
    pub async fn stop(&self) -> Result<(), String> {
        // Mark this core as wanted before it can be reaped, so a new core
        // starting right after cannot make this death look unwanted.
        let taken = {
            let mut g = self.0.running.lock().await;
            if let Some(r) = g.as_ref() {
                r.stopping.store(true, Ordering::SeqCst);
            }
            g.take()
        };
        let Some(mut r) = taken else { return Ok(()) };
        let left = timeout(STOP_GRACE, async {
            // Requests in flight hold their own handle on the pipe, so dropping
            // ours would not close it. A write stuck on a core that no longer
            // reads keeps the lock: the timeout covers that too.
            r.stdin.lock().await.take();
            let _ = (&mut r.done).await;
        })
        .await;
        if left.is_err() {
            if let Some(k) = r.kill.take() {
                let _ = k.send(());
            }
            // Bounded: quitting the app blocks on this.
            let _ = timeout(STOP_GRACE, &mut r.done).await;
        }
        Ok(())
    }
}

async fn write_line(stdin: &CoreStdin, line: &str) -> std::io::Result<()> {
    let mut guard = stdin.lock().await;
    let w = guard.as_mut().ok_or(std::io::ErrorKind::BrokenPipe)?;
    w.write_all(line.as_bytes()).await?;
    w.write_all(b"\n").await?;
    w.flush().await
}

impl Pending {
    fn insert(&self, id: u64, tx: oneshot::Sender<Result<Value, String>>) -> bool {
        match self.0.lock().unwrap().as_mut() {
            Some(m) => {
                m.insert(id, tx);
                true
            }
            None => false,
        }
    }
    fn remove(&self, id: u64) {
        if let Some(m) = self.0.lock().unwrap().as_mut() {
            m.remove(&id);
        }
    }
    fn resolve(&self, id: u64, r: Result<Value, String>) {
        let tx = self.0.lock().unwrap().as_mut().and_then(|m| m.remove(&id));
        if let Some(tx) = tx {
            let _ = tx.send(r);
        }
    }
    fn is_closed(&self) -> bool {
        self.0.lock().unwrap().is_none()
    }
    /// Fail every pending request and refuse new ones.
    fn close(&self, reason: &str) {
        let map = self.0.lock().unwrap().take();
        for (_, tx) in map.into_iter().flatten() {
            let _ = tx.send(Err(local_error(reason)));
        }
    }
}

/// One line from the child. `BufRead::lines` stops at the first non-UTF-8
/// byte and leaves the child running, so the app goes deaf. Read bytes
/// through the newline and decode lossily; only EOF or a real I/O error ends it.
async fn read_lossy_line(
    reader: &mut (impl AsyncBufRead + Unpin),
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    if reader.read_until(b'\n', &mut buf).await? == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&b'\n') {
        buf.truncate(buf.len() - 1);
        if buf.last() == Some(&b'\r') {
            buf.truncate(buf.len() - 1);
        }
    }
    Ok(Some(match String::from_utf8(buf) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }))
}

fn dispatch_line(line: &str, pending: &Pending, emitter: &dyn CoreEmitter) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    let Ok(mut v) = serde_json::from_str::<Value>(line) else {
        eprintln!("core emitted non-JSON line on stdout: {line}");
        return;
    };
    // A line with both `id` and `method` is a request FROM the core (e.g.
    // `capability.invoke`), not a response to ours: hand it to the frontend.
    if v.get("id").is_some() && v.get("method").and_then(Value::as_str).is_some() {
        let mut payload = serde_json::Map::new();
        payload.insert("id".into(), v["id"].take());
        payload.insert("method".into(), v["method"].take());
        payload.insert(
            "params".into(),
            v.get_mut("params").map(Value::take).unwrap_or(Value::Null),
        );
        emitter.emit(EVENT_REQUEST, Value::Object(payload));
        return;
    }
    if let Some(id) = v.get("id").and_then(Value::as_u64) {
        let r = match v.get_mut("error").map(Value::take) {
            Some(err) if !err.is_null() => Err(err.to_string()),
            _ => Ok(v.get_mut("result").map(Value::take).unwrap_or(Value::Null)),
        };
        pending.resolve(id, r);
        return;
    }
    match v.get("method").and_then(Value::as_str) {
        Some("event") => {
            if let Some(p) = v.get_mut("params") {
                emitter.emit(EVENT_CORE, p.take());
            }
        }
        Some("events.lagged") => {
            let mut payload = match v.get_mut("params").map(Value::take) {
                Some(Value::Object(m)) => m,
                _ => Default::default(),
            };
            payload.insert("type".into(), json!("events_lagged"));
            emitter.emit(EVENT_CORE, Value::Object(payload));
        }
        // Core -> client notification companion of a request (`capability.cancel`).
        Some(m) if m.starts_with("capability.") => {
            let method = m.to_string();
            let params = v.get_mut("params").map(Value::take).unwrap_or(Value::Null);
            emitter.emit(EVENT_REQUEST, json!({ "method": method, "params": params }));
        }
        _ => {}
    }
}
