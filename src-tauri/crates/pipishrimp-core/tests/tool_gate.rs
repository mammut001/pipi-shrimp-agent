//! Core -> client `tool.gate` and per-turn `pathRewrites`, against a scripted
//! fake client over a tokio duplex pipe.

use pipishrimp_core::mock::{MemoryStore, MockLlm, MockStep, MockTools};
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
    stash: Vec<Value>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

struct Rig {
    c: Client,
    tools: Arc<MockTools>,
    llm: Arc<MockLlm>,
}

fn start(steps: Vec<MockStep>, gate_timeout: Duration) -> Rig {
    let tools = Arc::new(
        MockTools::new()
            .tool("write_file", false, RiskLevel::Medium, |_| {
                ToolOutput::ok("written")
            })
            .tool("read_file", true, RiskLevel::Low, |_| {
                ToolOutput::ok("contents")
            }),
    );
    let llm = Arc::new(MockLlm::new(steps));
    let deps = RuntimeDeps {
        llm: llm.clone(),
        tools: tools.clone(),
        store: Arc::new(MemoryStore::new()),
        permissions: Arc::new(PolicyGate),
    };
    let config = RuntimeConfig {
        tool_gate_timeout: gate_timeout,
        ..Default::default()
    };
    let (client_io, server_io) = duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server_io);
    let server = tokio::spawn(serve_with_runtime(
        sr,
        sw,
        SessionRuntime::new(deps, config),
    ));
    let (cr, cw) = tokio::io::split(client_io);
    Rig {
        c: Client {
            w: cw,
            r: BufReader::new(cr).lines(),
            next_id: 1,
            stash: vec![],
            server,
        },
        tools,
        llm,
    }
}

impl Client {
    async fn send(&mut self, v: Value) {
        self.w.write_all(v.to_string().as_bytes()).await.unwrap();
        self.w.write_all(b"\n").await.unwrap();
    }
    async fn read(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(10), self.r.next_line())
            .await
            .expect("timeout")
            .unwrap()
            .expect("eof");
        serde_json::from_str(&line).unwrap()
    }
    /// Raw response (result or error) of a request.
    async fn call_raw(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        loop {
            let m = self.read().await;
            if m.get("id") == Some(&json!(id)) && m.get("method").is_none() {
                return m;
            }
            self.stash.push(m);
        }
    }
    async fn call(&mut self, method: &str, params: Value) -> Value {
        let m = self.call_raw(method, params).await;
        assert!(m.get("error").is_none(), "{m}");
        m["result"].clone()
    }
    async fn init(&mut self, caps: &[&str]) {
        self.call(
            "initialize",
            json!({"protocolVersion":1,"client":"desktop","capabilities":caps}),
        )
        .await;
    }
    async fn session(&mut self) -> String {
        self.call("session.create", json!({})).await["sessionId"]
            .as_str()
            .unwrap()
            .to_string()
    }
    async fn turn(&mut self, sid: &str, extra: Value) {
        let mut p = json!({"sessionId":sid,"text":"go","permissionMode":"allow-all"});
        for (k, v) in extra.as_object().unwrap() {
            p[k] = v.clone();
        }
        self.call("turn.send", p).await;
    }
    async fn next_where(&mut self, pred: impl Fn(&Value) -> bool) -> Value {
        if let Some(i) = self.stash.iter().position(&pred) {
            return self.stash.remove(i);
        }
        loop {
            let m = self.read().await;
            if pred(&m) {
                return m;
            }
            self.stash.push(m);
        }
    }
    async fn core_request(&mut self, method: &'static str) -> Value {
        self.next_where(move |m| m["method"] == method && m.get("id").is_some())
            .await
    }
    async fn event(&mut self, ty: &'static str) -> Value {
        self.next_where(move |m| m["method"] == "event" && m["params"]["type"] == ty)
            .await["params"]
            .clone()
    }
    async fn respond(&mut self, req: &Value, result: Value) {
        self.send(json!({"jsonrpc":"2.0","id":req["id"],"result":result}))
            .await;
    }
}

fn write_steps(args: &str) -> Vec<MockStep> {
    vec![
        MockStep::tool("c1", "write_file", args),
        MockStep::text("done"),
    ]
}

fn gated() -> Value {
    json!({"toolGate": true})
}

#[tokio::test]
async fn allow_roundtrip_carries_ids_and_arguments_then_executes() {
    let mut rig = start(
        write_steps(r#"{"path":"/p/a.txt","content":"x"}"#),
        Duration::from_secs(5),
    );
    let c = &mut rig.c;
    c.init(&["tool_gate"]).await;
    let sid = c.session().await;
    c.turn(&sid, gated()).await;
    let req = c.core_request("tool.gate").await;
    let p = &req["params"];
    assert_eq!(p["tool"], "write_file");
    assert_eq!(p["toolCallId"], "c1");
    assert_eq!(p["arguments"], json!({"path":"/p/a.txt","content":"x"}));
    assert_eq!(p["sessionId"], sid);
    assert!(p["turnId"].as_str().is_some_and(|t| !t.is_empty()));
    assert_eq!(p["requestId"], req["id"]);
    c.respond(&req, json!({"allow":true})).await;
    let r = c.event("tool_result").await;
    assert_eq!(r["content"], "written");
    assert_eq!(r["isError"], false);
    c.event("turn_complete").await;
    assert_eq!(rig.tools.executed().len(), 1);
}

#[tokio::test]
async fn deny_is_a_model_visible_tool_disabled_result_and_never_executes() {
    let mut rig = start(
        write_steps(r#"{"path":"/p/a.txt"}"#),
        Duration::from_secs(5),
    );
    let c = &mut rig.c;
    c.init(&["tool_gate"]).await;
    let sid = c.session().await;
    c.turn(&sid, gated()).await;
    let req = c.core_request("tool.gate").await;
    c.respond(&req, json!({"allow":false,"reason":"lane: EDIT_CODE -> RUN is not allowed","cause":"cause text"})).await;
    let r = c.event("tool_result").await;
    assert_eq!(r["isError"], true);
    let body: Value = serde_json::from_str(r["content"].as_str().unwrap()).unwrap();
    assert_eq!(
        body,
        json!({"error":true,"error_kind":"tool_disabled","tool":"write_file",
               "message":"lane: EDIT_CODE -> RUN is not allowed","cause":"cause text"})
    );
    c.event("turn_complete").await;
    assert!(rig.tools.executed().is_empty());
    // The model sees the same text on its next request.
    let reqs = rig.llm.requests();
    let last = reqs.last().unwrap();
    let tool_msg = last
        .messages
        .iter()
        .find(|m| m.tool_call_id.is_some())
        .unwrap();
    assert!(tool_msg.is_error);
    assert!(
        tool_msg.content.contains("tool_disabled"),
        "{}",
        tool_msg.content
    );
}

#[tokio::test]
async fn deny_without_reason_or_cause_uses_defaults() {
    let mut rig = start(write_steps("{}"), Duration::from_secs(5));
    let c = &mut rig.c;
    c.init(&["tool_gate"]).await;
    let sid = c.session().await;
    c.turn(&sid, gated()).await;
    let req = c.core_request("tool.gate").await;
    c.respond(&req, json!({"allow":false})).await;
    let r = c.event("tool_result").await;
    let body: Value = serde_json::from_str(r["content"].as_str().unwrap()).unwrap();
    assert_eq!(body["message"], "Tool \"write_file\" is blocked.");
    assert_eq!(body["cause"], body["message"]);
}

#[tokio::test]
async fn gate_may_replace_arguments_on_allow() {
    let mut rig = start(write_steps(r#"{"path":"/orig"}"#), Duration::from_secs(5));
    let c = &mut rig.c;
    c.init(&["tool_gate"]).await;
    let sid = c.session().await;
    c.turn(&sid, gated()).await;
    let req = c.core_request("tool.gate").await;
    c.respond(&req, json!({"allow":true,"arguments":{"path":"/replaced"}}))
        .await;
    c.event("tool_result").await;
    c.event("turn_complete").await;
    assert_eq!(rig.tools.executed()[0].arguments, r#"{"path":"/replaced"}"#);
}

#[tokio::test]
async fn no_gate_request_unless_the_turn_asks_for_it() {
    let mut rig = start(write_steps("{}"), Duration::from_secs(5));
    let c = &mut rig.c;
    c.init(&["tool_gate"]).await;
    let sid = c.session().await;
    c.turn(&sid, json!({})).await;
    assert_eq!(c.event("tool_result").await["content"], "written");
    c.event("turn_complete").await;
    assert!(c.stash.iter().all(|m| m["method"] != "tool.gate"));
}

#[tokio::test]
async fn fail_closed_on_timeout_and_cancel_the_request() {
    let mut rig = start(write_steps("{}"), Duration::from_millis(150));
    let c = &mut rig.c;
    c.init(&["tool_gate"]).await;
    let sid = c.session().await;
    c.turn(&sid, gated()).await;
    let req = c.core_request("tool.gate").await;
    let r = c.event("tool_result").await;
    assert_eq!(r["isError"], true);
    let content = r["content"].as_str().unwrap();
    assert!(
        content.contains("tool_disabled") && content.contains("did not answer"),
        "{content}"
    );
    let cancel = c.next_where(|m| m["method"] == "capability.cancel").await;
    assert_eq!(cancel["params"]["requestId"], req["id"]);
    c.event("turn_complete").await;
    assert!(rig.tools.executed().is_empty());
    // A late "allow" is ignored.
    c.respond(&req, json!({"allow":true})).await;
    assert!(rig.tools.executed().is_empty());
}

#[tokio::test]
async fn fail_closed_on_rpc_error_and_malformed_result() {
    for (answer, needle) in [
        (
            json!({"jsonrpc":"2.0","error":{"code":-32603,"message":"boom"}}),
            "boom",
        ),
        (
            json!({"jsonrpc":"2.0","result":{"allowed":true}}),
            "invalid result",
        ),
        (json!({"jsonrpc":"2.0","result":"yes"}), "invalid result"),
        (json!({"jsonrpc":"2.0","result":null}), "invalid result"),
    ] {
        let mut rig = start(write_steps("{}"), Duration::from_secs(5));
        let c = &mut rig.c;
        c.init(&["tool_gate"]).await;
        let sid = c.session().await;
        c.turn(&sid, gated()).await;
        let req = c.core_request("tool.gate").await;
        let mut msg = answer.clone();
        msg["id"] = req["id"].clone();
        c.send(msg).await;
        let r = c.event("tool_result").await;
        assert_eq!(r["isError"], true, "{answer}");
        let content = r["content"].as_str().unwrap();
        assert!(
            content.contains("tool_disabled") && content.contains(needle),
            "{answer}: {content}"
        );
        c.event("turn_complete").await;
        assert!(rig.tools.executed().is_empty(), "{answer}");
    }
}

#[tokio::test]
async fn turn_requiring_a_gate_is_refused_when_the_client_never_advertised_it() {
    let mut rig = start(write_steps("{}"), Duration::from_secs(5));
    let c = &mut rig.c;
    c.init(&["permission.prompt"]).await;
    let sid = c.session().await;
    let r = c
        .call_raw(
            "turn.send",
            json!({"sessionId":sid,"text":"go","toolGate":true}),
        )
        .await;
    assert_eq!(r["error"]["code"], -32602, "{r}");
    assert!(r["error"]["message"]
        .as_str()
        .unwrap()
        .contains("tool_gate"));
    assert!(rig.tools.executed().is_empty());
}

#[tokio::test]
async fn runtime_without_any_client_denies_gated_calls() {
    // Embedded use: toolGate set but nobody attached. Fail closed per call.
    let tools = Arc::new(
        MockTools::new().tool("write_file", false, RiskLevel::Medium, |_| {
            ToolOutput::ok("written")
        }),
    );
    let rt = SessionRuntime::new(
        RuntimeDeps {
            llm: Arc::new(MockLlm::new(write_steps("{}"))),
            tools: tools.clone(),
            store: Arc::new(MemoryStore::new()),
            permissions: Arc::new(PolicyGate),
        },
        RuntimeConfig::default(),
    );
    let mut rx = rt.subscribe();
    let meta = rt.create_session(Default::default()).await.unwrap();
    rt.send_turn(
        &meta.id,
        "go",
        TurnOptions {
            permission_mode: Some(pipishrimp_protocol::PermissionMode::AllowAll),
            tool_gate: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut result = None;
    while let Ok(env) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
        match env.unwrap().event {
            pipishrimp_protocol::Event::ToolResult {
                content, is_error, ..
            } => result = Some((content, is_error)),
            pipishrimp_protocol::Event::TurnComplete { .. } => break,
            _ => {}
        }
    }
    let (content, is_error) = result.expect("tool result");
    assert!(is_error);
    assert!(
        content.contains("tool_disabled") && content.contains("unavailable"),
        "{content}"
    );
    assert!(tools.executed().is_empty());
}

#[tokio::test]
async fn disconnect_mid_gate_ends_the_server_without_executing() {
    let mut rig = start(write_steps("{}"), Duration::from_secs(60));
    rig.c.init(&["tool_gate"]).await;
    let sid = rig.c.session().await;
    rig.c.turn(&sid, gated()).await;
    rig.c.core_request("tool.gate").await;
    let Rig {
        c: Client { w, r, server, .. },
        tools,
        ..
    } = rig;
    drop(w);
    drop(r);
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("server hangs")
        .unwrap()
        .unwrap();
    assert!(tools.executed().is_empty());
}

#[tokio::test]
async fn cancel_while_gating_is_a_cancellation_not_a_denial() {
    let mut rig = start(write_steps("{}"), Duration::from_secs(30));
    let c = &mut rig.c;
    c.init(&["tool_gate"]).await;
    let sid = c.session().await;
    c.turn(&sid, gated()).await;
    let req = c.core_request("tool.gate").await;
    c.call("turn.cancel", json!({"sessionId":sid})).await;
    let cancel = c.next_where(|m| m["method"] == "capability.cancel").await;
    assert_eq!(cancel["params"]["requestId"], req["id"]);
    let status = c.event("status_update").await;
    assert_eq!(status["message"], "turn cancelled");
    c.event("turn_complete").await;
    assert!(rig.tools.executed().is_empty());
}

// ------------------------------------------------------------ pathRewrites

#[tokio::test]
async fn rewrite_applies_before_gate_and_execution_and_history_keeps_the_original() {
    let mut rig = start(
        write_steps(r#"{"path":"/exp/a.py","content":"x"}"#),
        Duration::from_secs(5),
    );
    let c = &mut rig.c;
    c.init(&["tool_gate"]).await;
    let sid = c.session().await;
    c.turn(
        &sid,
        json!({"toolGate": true, "pathRewrites":[{"from":"/exp","to":"/iter/code","except":["/exp/runs"]}]}),
    )
    .await;
    // Observers see the call as it will run.
    let tc = c.event("tool_call").await;
    assert_eq!(
        serde_json::from_str::<Value>(tc["tool"]["arguments"].as_str().unwrap()).unwrap()["path"],
        "/iter/code/a.py"
    );
    // The gate sees the rewritten path (as the legacy gate did).
    let req = c.core_request("tool.gate").await;
    assert_eq!(req["params"]["arguments"]["path"], "/iter/code/a.py");
    c.respond(&req, json!({"allow":true})).await;
    c.event("turn_complete").await;
    let executed = rig.tools.executed();
    let args: Value = serde_json::from_str(&executed[0].arguments).unwrap();
    assert_eq!(args, json!({"path":"/iter/code/a.py","content":"x"}));
    // The stored/model-visible history still holds what the model wrote.
    let reqs = rig.llm.requests();
    let assistant = reqs
        .last()
        .unwrap()
        .messages
        .iter()
        .find(|m| !m.tool_calls.is_empty())
        .unwrap();
    assert!(assistant.tool_calls[0].arguments.contains("/exp/a.py"));
}

#[tokio::test]
async fn rewrite_works_without_a_gate_and_leaves_escapes_to_path_security() {
    // `..` out of the source dir is NOT rewritten (and `to`-relative `..` is not
    // collapsed), so the engine's path_security judges exactly what the model asked for.
    for (given, expected) in [
        ("/exp/../etc/passwd", "/exp/../etc/passwd"),
        ("/exp/a/../../../etc/shadow", "/exp/a/../../../etc/shadow"),
        ("/exp/runs/1/log", "/exp/runs/1/log"),
        ("/foo/../exp/a", "/iter/code/a"),
        ("/exp/a/../b", "/iter/code/b"),
    ] {
        let mut rig = start(
            write_steps(&json!({"path": given}).to_string()),
            Duration::from_secs(5),
        );
        let c = &mut rig.c;
        c.init(&[]).await;
        let sid = c.session().await;
        c.turn(
            &sid,
            json!({"pathRewrites":[{"from":"/exp","to":"/iter/code","except":["/exp/runs"]}]}),
        )
        .await;
        c.event("turn_complete").await;
        let args: Value = serde_json::from_str(&rig.tools.executed()[0].arguments).unwrap();
        assert_eq!(args["path"], expected, "given {given}");
    }
}

#[tokio::test]
async fn rewrite_covers_cwd_and_embedded_commands() {
    let mut rig = start(
        vec![
            MockStep::tool(
                "c1",
                "write_file",
                r#"{"cwd":"/exp/sub","command":"python /exp/train.py"}"#,
            ),
            MockStep::text("done"),
        ],
        Duration::from_secs(5),
    );
    let c = &mut rig.c;
    c.init(&[]).await;
    let sid = c.session().await;
    c.turn(
        &sid,
        json!({"pathRewrites":[{"from":"/exp","to":"/iter/code"}]}),
    )
    .await;
    c.event("turn_complete").await;
    let args: Value = serde_json::from_str(&rig.tools.executed()[0].arguments).unwrap();
    assert_eq!(args["cwd"], "/iter/code/sub");
    assert_eq!(args["command"], "python /iter/code/train.py");
}
