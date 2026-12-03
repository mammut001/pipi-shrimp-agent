mod common;

use pipishrimp_core::mock::{call, MemoryStore, MockLlm, MockStep, MockTools};
use pipishrimp_core::*;
use pipishrimp_protocol::RiskLevel;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{
    duplex, AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};

struct Client {
    w: WriteHalf<DuplexStream>,
    r: Lines<BufReader<ReadHalf<DuplexStream>>>,
    next_id: i64,
    /// Notifications seen while waiting for a response.
    pub notes: Vec<Value>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Client {
    fn start(
        steps: Vec<MockStep>,
        tools: MockTools,
        gate: Arc<dyn PermissionGate>,
    ) -> (Self, Arc<MockLlm>, Arc<MockTools>) {
        let llm = Arc::new(MockLlm::new(steps));
        let tools = Arc::new(tools);
        let deps = RuntimeDeps {
            llm: llm.clone(),
            tools: tools.clone(),
            store: Arc::new(MemoryStore::new()),
            permissions: gate,
        };
        let (client_io, server_io) = duplex(64 * 1024);
        let (sr, sw) = tokio::io::split(server_io);
        let server = tokio::spawn(serve(sr, sw, deps));
        let (cr, cw) = tokio::io::split(client_io);
        (
            Self {
                w: cw,
                r: BufReader::new(cr).lines(),
                next_id: 1,
                notes: vec![],
                server,
            },
            llm,
            tools,
        )
    }

    async fn send_raw(&mut self, line: &str) {
        self.w.write_all(line.as_bytes()).await.unwrap();
        self.w.write_all(b"\n").await.unwrap();
    }

    async fn read_msg(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(10), self.r.next_line())
            .await
            .expect("timeout")
            .unwrap()
            .expect("eof");
        serde_json::from_str(&line).unwrap()
    }

    /// Send a request and return its full response (notifications are stashed).
    async fn call_full(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send_raw(
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string(),
        )
        .await;
        loop {
            let m = self.read_msg().await;
            if m.get("id") == Some(&json!(id)) {
                return m;
            }
            self.notes.push(m);
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let r = self.call_full(method, params).await;
        assert!(r.get("error").is_none(), "unexpected error: {r}");
        r["result"].clone()
    }

    async fn init(&mut self) {
        let r = self
            .call(
                "initialize",
                json!({"protocolVersion":1,"client":"headless","capabilities":[]}),
            )
            .await;
        assert_eq!(r["protocolVersion"], 1);
    }

    /// Next `event` notification (from the stash first).
    async fn next_event(&mut self) -> Value {
        loop {
            if !self.notes.is_empty() {
                let n = self.notes.remove(0);
                if n["method"] == "event" {
                    return n["params"].clone();
                }
                continue;
            }
            let m = self.read_msg().await;
            if m["method"] == "event" {
                return m["params"].clone();
            }
        }
    }

    async fn events_until(&mut self, ty: &str) -> Vec<Value> {
        let mut out = vec![];
        loop {
            let e = self.next_event().await;
            let hit = e["type"] == ty;
            out.push(e);
            if hit {
                return out;
            }
        }
    }

    async fn events_until_terminal(&mut self) -> Vec<Value> {
        let mut out = vec![];
        loop {
            let e = self.next_event().await;
            let term = e["type"] == "turn_complete" || e["type"] == "error";
            out.push(e);
            if term {
                return out;
            }
        }
    }
}

fn tools() -> MockTools {
    MockTools::new()
        .tool("echo", true, RiskLevel::Low, |_| ToolOutput::ok("pong"))
        .tool("write", false, RiskLevel::High, |_| {
            ToolOutput::ok("written")
        })
        .hanging("slow", false, RiskLevel::Low)
}

#[tokio::test]
async fn requires_initialize_and_checks_version() {
    let (mut c, _, _) = Client::start(vec![], tools(), Arc::new(PolicyGate));
    let r = c.call_full("session.list", json!({})).await;
    assert_eq!(r["error"]["code"], -32600);

    let r = c
        .call_full("initialize", json!({"protocolVersion":99,"client":"tui"}))
        .await;
    assert_eq!(r["error"]["code"], -32602);
    // still not initialised
    assert!(c
        .call_full("session.list", json!({}))
        .await
        .get("error")
        .is_some());

    let r = c
        .call(
            "initialize",
            json!({"protocolVersion":1,"client":"tui","capabilities":["permission.prompt"]}),
        )
        .await;
    let names: Vec<_> = r["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["echo", "write", "slow"]);
    assert!(r["coreVersion"].is_string());
}

#[tokio::test]
async fn malformed_input_gets_errors() {
    let (mut c, _, _) = Client::start(vec![], tools(), Arc::new(PolicyGate));
    c.send_raw("this is not json").await;
    let m = c.read_msg().await;
    assert_eq!(m["error"]["code"], -32700);
    assert!(m["id"].is_null());

    c.init().await;
    let r = c.call_full("no.such.method", json!({})).await;
    assert_eq!(r["error"]["code"], -32601);
    let r = c.call_full("turn.send", json!({"sessionId": 5})).await;
    assert_eq!(r["error"]["code"], -32602);
    let r = c
        .call_full("turn.send", json!({"sessionId": "ghost", "text": "x"}))
        .await;
    assert_eq!(r["error"]["code"], -32602);
    // string ids and notifications (no id) are handled
    c.send_raw(r#"{"jsonrpc":"2.0","method":"initialized"}"#)
        .await;
    c.send_raw(r#"{"jsonrpc":"2.0","id":"abc","method":"session.list","params":{}}"#)
        .await;
    let m = c.read_msg().await;
    assert_eq!(m["id"], "abc");
    assert_eq!(m["result"]["sessions"], json!([]));
}

#[tokio::test]
async fn full_turn_roundtrip_with_events() {
    let steps = vec![MockStep::tool("c1", "echo", "{}"), MockStep::text("hello")];
    let (mut c, _, _) = Client::start(steps, tools(), Arc::new(PolicyGate));
    c.init().await;

    let created = c.call("session.create", json!({"title":"demo"})).await;
    let sid = created["sessionId"].as_str().unwrap().to_string();
    assert_eq!(created["session"]["title"], "demo");

    let listed = c.call("session.list", json!({})).await;
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);

    let sent = c
        .call("turn.send", json!({"sessionId": sid, "text": "hi"}))
        .await;
    let turn_id = sent["turnId"].as_str().unwrap().to_string();

    let ev = c.events_until_terminal().await;
    let types: Vec<_> = ev.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(
        types,
        vec!["tool_call", "tool_result", "text_delta", "turn_complete"]
    );
    let seqs: Vec<u64> = ev.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, vec![1, 2, 3, 4]);
    assert!(ev
        .iter()
        .all(|e| e["sessionId"] == sid.as_str() && e["turnId"] == turn_id.as_str()));
    assert_eq!(ev[2]["content"], "hello");

    let resumed = c.call("session.resume", json!({"sessionId": sid})).await;
    assert_eq!(resumed["messageCount"], 4);
    assert_eq!(resumed["lastSeq"], 4);
}

#[tokio::test]
async fn permission_respond_roundtrip() {
    let steps = vec![MockStep::tool("c1", "write", "{}"), MockStep::text("done")];
    let (mut c, _, tools) = Client::start(steps, tools(), Arc::new(InteractiveGate::new()));
    c.init().await;
    let sid = c.call("session.create", json!({})).await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    c.call(
        "turn.send",
        json!({"sessionId": sid, "text": "x", "permissionMode": "ask"}),
    )
    .await;

    let seen = c.events_until("permission_request").await;
    let req = seen.last().unwrap();
    assert_eq!(req["tool"]["name"], "write");
    assert_eq!(req["risk"], "high");
    let rid = req["request_id"].as_str().unwrap().to_string();

    let bad = c
        .call_full(
            "permission.respond",
            json!({"requestId":"nope","decision":"deny"}),
        )
        .await;
    assert_eq!(bad["error"]["code"], -32602);
    c.call(
        "permission.respond",
        json!({"requestId": rid, "decision": "allow_once"}),
    )
    .await;

    let rest = c.events_until_terminal().await;
    assert!(rest
        .iter()
        .any(|e| e["type"] == "tool_result" && e["is_error"] == false));
    assert_eq!(tools.executed().len(), 1);
}

#[tokio::test]
async fn cancel_and_busy_over_the_wire() {
    let steps = vec![MockStep::tool("c1", "slow", "{}")];
    let (mut c, _, _) = Client::start(steps, tools(), Arc::new(PolicyGate));
    c.init().await;
    let sid = c.call("session.create", json!({})).await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let sent = c
        .call(
            "turn.send",
            json!({"sessionId": sid, "text": "x", "permissionMode": "allow-all"}),
        )
        .await;
    let turn_id = sent["turnId"].as_str().unwrap().to_string();
    c.events_until("tool_call").await;

    let busy = c
        .call_full("turn.send", json!({"sessionId": sid, "text": "again"}))
        .await;
    assert_eq!(busy["error"]["code"], -32001);

    let wrong = c
        .call("turn.cancel", json!({"sessionId": sid, "turnId": "other"}))
        .await;
    assert_eq!(wrong["cancelled"], false);
    let ok = c
        .call("turn.cancel", json!({"sessionId": sid, "turnId": turn_id}))
        .await;
    assert_eq!(ok["cancelled"], true);

    let ev = c.events_until_terminal().await;
    assert!(ev
        .iter()
        .any(|e| e["type"] == "tools_cancelled" && e["reason"] == "user_cancel"));
    assert_eq!(ev.last().unwrap()["type"], "turn_complete");
}

#[tokio::test]
async fn events_replay_for_reconnecting_clients() {
    let (mut c, _, _) = Client::start(
        vec![MockStep::tool("c1", "echo", "{}"), MockStep::text("hi")],
        tools(),
        Arc::new(PolicyGate),
    );
    c.init().await;
    let sid = c.call("session.create", json!({})).await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    c.call("turn.send", json!({"sessionId": sid, "text": "x"}))
        .await;
    c.events_until_terminal().await;

    let r = c
        .call("events.replay", json!({"sessionId": sid, "afterSeq": 1}))
        .await;
    let seqs: Vec<u64> = r["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, vec![2, 3, 4]);
    assert_eq!(r["truncated"], false);
    let r = c.call("events.replay", json!({"sessionId": sid})).await;
    assert_eq!(r["events"].as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn accept_commands_drive_completion_over_the_wire() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _, _) = Client::start(
        vec![MockStep::text("a"), MockStep::text("b")],
        tools(),
        Arc::new(PolicyGate),
    );
    c.init().await;
    let folder = dir.path().to_string_lossy().to_string();
    let sid = c
        .call("session.create", json!({"projectFolder": folder}))
        .await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    c.call(
        "turn.send",
        json!({"sessionId": sid, "text": "x", "acceptCommands": ["exit 1"]}),
    )
    .await;
    let ev = c.events_until_terminal().await;
    assert!(ev
        .iter()
        .any(|e| e["type"] == "completion_update" && e["state"] == "rejected"));
    let last = ev.last().unwrap();
    assert_eq!(last["type"], "error");
    assert!(last["error"]
        .as_str()
        .unwrap()
        .contains("Completion rejected"));
}

#[tokio::test]
async fn eof_shuts_the_server_down_and_cancels_turns() {
    let steps = vec![MockStep::Chunks(vec![LlmChunk::ToolCall(call(
        "c1", "slow", "{}",
    ))])];
    let (mut c, _, tools) = Client::start(steps, tools(), Arc::new(PolicyGate));
    c.init().await;
    let sid = c.call("session.create", json!({})).await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    c.call(
        "turn.send",
        json!({"sessionId": sid, "text": "x", "permissionMode": "allow-all"}),
    )
    .await;
    c.events_until("tool_call").await;
    for _ in 0..200 {
        if !tools.executed().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    c.w.shutdown().await.unwrap();
    let res = tokio::time::timeout(Duration::from_secs(10), c.server)
        .await
        .expect("server did not exit")
        .unwrap();
    assert!(res.is_ok());
}
