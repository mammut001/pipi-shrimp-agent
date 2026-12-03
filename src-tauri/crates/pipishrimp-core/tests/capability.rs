//! Core -> client `capability.invoke` against a scripted fake client over a
//! tokio duplex pipe.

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
    /// Messages (events, core requests) seen while waiting for something else.
    stash: Vec<Value>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

fn start(
    steps: Vec<MockStep>,
    gate: Arc<dyn PermissionGate>,
    timeout: Duration,
) -> (Client, Arc<MockTools>) {
    let inner =
        Arc::new(MockTools::new().tool("echo", true, RiskLevel::Low, |_| ToolOutput::ok("pong")));
    let tools = Arc::new(ClientCapabilityToolExecutor::new(inner.clone()).with_timeout(timeout));
    let deps = RuntimeDeps {
        llm: Arc::new(MockLlm::new(steps)),
        tools,
        store: Arc::new(MemoryStore::new()),
        permissions: gate,
    };
    let (client_io, server_io) = duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server_io);
    let server = tokio::spawn(serve(sr, sw, deps));
    let (cr, cw) = tokio::io::split(client_io);
    (
        Client {
            w: cw,
            r: BufReader::new(cr).lines(),
            next_id: 1,
            stash: vec![],
            server,
        },
        inner,
    )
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

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        loop {
            let m = self.read().await;
            if m.get("id") == Some(&json!(id)) && m.get("method").is_none() {
                assert!(m.get("error").is_none(), "{m}");
                return m["result"].clone();
            }
            self.stash.push(m);
        }
    }

    async fn init(&mut self, caps: &[&str]) -> Vec<String> {
        let r = self
            .call(
                "initialize",
                json!({"protocolVersion":1,"client":"desktop","capabilities":caps}),
            )
            .await;
        r["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    }

    async fn session(&mut self) -> String {
        self.call("session.create", json!({})).await["sessionId"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn turn(&mut self, sid: &str, mode: &str) {
        self.call(
            "turn.send",
            json!({"sessionId":sid,"text":"go","permissionMode":mode}),
        )
        .await;
    }

    /// Next message matching `pred`, from the stash first.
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

fn nav_steps() -> Vec<MockStep> {
    vec![
        MockStep::tool("c1", "browser_navigate", r#"{"url":"https://example.com"}"#),
        MockStep::text("done"),
    ]
}

#[tokio::test]
async fn tools_only_advertised_when_client_has_the_capability() {
    let (mut c, _) = start(vec![], Arc::new(PolicyGate), Duration::from_secs(5));
    let tools = c.init(&["permission.prompt"]).await;
    assert_eq!(tools, vec!["echo"]);

    let (mut c, _) = start(vec![], Arc::new(PolicyGate), Duration::from_secs(5));
    let tools = c.init(&["browser"]).await;
    assert_eq!(tools[0], "echo");
    assert!(tools.contains(&"browser_navigate".to_string()));
    assert_eq!(tools.len(), 1 + browser_specs().len());
}

#[tokio::test]
async fn unadvertised_browser_call_is_an_error_result_not_a_client_request() {
    let (mut c, _) = start(nav_steps(), Arc::new(PolicyGate), Duration::from_secs(5));
    c.init(&[]).await;
    let sid = c.session().await;
    c.turn(&sid, "allow-all").await;
    let r = c.event("tool_result").await;
    assert_eq!(r["isError"], true);
    assert!(
        r["content"]
            .as_str()
            .unwrap()
            .contains("'browser' capability"),
        "{r}"
    );
    c.event("turn_complete").await;
    assert!(c.stash.iter().all(|m| m["method"] != "capability.invoke"));
}

#[tokio::test]
async fn invoke_roundtrip_carries_ids_and_arguments() {
    let (mut c, _) = start(nav_steps(), Arc::new(PolicyGate), Duration::from_secs(5));
    c.init(&["browser"]).await;
    let sid = c.session().await;
    c.turn(&sid, "allow-all").await;
    let req = c.core_request("capability.invoke").await;
    let p = &req["params"];
    assert_eq!(p["capability"], "browser");
    assert_eq!(p["tool"], "browser_navigate");
    assert_eq!(p["arguments"], json!({"url":"https://example.com"}));
    assert_eq!(p["sessionId"], sid);
    assert!(p["turnId"].as_str().is_some_and(|t| !t.is_empty()));
    assert_eq!(p["requestId"], req["id"]);
    c.respond(&req, json!({"content":"navigated","isError":false}))
        .await;
    let r = c.event("tool_result").await;
    assert_eq!(r["content"], "navigated");
    assert_eq!(r["isError"], false);
    c.event("turn_complete").await;
}

#[tokio::test]
async fn client_error_response_becomes_error_tool_result() {
    let (mut c, _) = start(nav_steps(), Arc::new(PolicyGate), Duration::from_secs(5));
    c.init(&["browser"]).await;
    let sid = c.session().await;
    c.turn(&sid, "allow-all").await;
    let req = c.core_request("capability.invoke").await;
    c.send(json!({"jsonrpc":"2.0","id":req["id"],"error":{"code":-32003,"message":"browser not connected"}})).await;
    let r = c.event("tool_result").await;
    assert_eq!(r["isError"], true);
    assert!(
        r["content"]
            .as_str()
            .unwrap()
            .contains("browser not connected"),
        "{r}"
    );
    c.event("turn_complete").await;
}

#[tokio::test]
async fn routing_still_reaches_the_inner_executor() {
    let steps = vec![MockStep::tool("c1", "echo", "{}"), MockStep::text("ok")];
    let (mut c, inner) = start(steps, Arc::new(PolicyGate), Duration::from_secs(5));
    c.init(&["browser"]).await;
    let sid = c.session().await;
    c.turn(&sid, "ask").await;
    assert_eq!(c.event("tool_result").await["content"], "pong");
    assert_eq!(inner.executed().len(), 1);
    c.event("turn_complete").await;
}

#[tokio::test]
async fn read_only_policy_blocks_mutating_browser_tools_without_asking_the_client() {
    let (mut c, _) = start(nav_steps(), Arc::new(PolicyGate), Duration::from_secs(5));
    c.init(&["browser"]).await;
    let sid = c.session().await;
    c.turn(&sid, "allow-read-only").await;
    let r = c.event("tool_result").await;
    assert_eq!(r["isError"], true);
    assert!(
        r["content"].as_str().unwrap().contains("Permission denied"),
        "{r}"
    );
    c.event("turn_complete").await;
    assert!(c.stash.iter().all(|m| m["method"] != "capability.invoke"));
}

#[tokio::test]
async fn ask_mode_prompts_before_invoking_the_client() {
    let (mut c, _) = start(
        vec![
            MockStep::tool("c1", "browser_get_page", "{}"),
            MockStep::text("done"),
        ],
        Arc::new(InteractiveGate::new()),
        Duration::from_secs(5),
    );
    c.init(&["browser"]).await;
    let sid = c.session().await;
    c.turn(&sid, "ask").await;
    // Even a read-only browser tool asks (risk is medium, never low).
    let pr = c.event("permission_request").await;
    assert_eq!(pr["tool"]["name"], "browser_get_page");
    assert_eq!(pr["risk"], "medium");
    assert!(c.stash.iter().all(|m| m["method"] != "capability.invoke"));
    c.call(
        "permission.respond",
        json!({"requestId":pr["requestId"],"decision":"allow_once"}),
    )
    .await;
    let req = c.core_request("capability.invoke").await;
    c.respond(&req, json!({"content":"{\"url\":\"x\"}"})).await;
    assert_eq!(c.event("tool_result").await["content"], "{\"url\":\"x\"}");
    c.event("turn_complete").await;
}

#[tokio::test]
async fn turn_cancel_sends_capability_cancel() {
    let (mut c, _) = start(nav_steps(), Arc::new(PolicyGate), Duration::from_secs(30));
    c.init(&["browser"]).await;
    let sid = c.session().await;
    c.turn(&sid, "allow-all").await;
    let req = c.core_request("capability.invoke").await;
    c.call("turn.cancel", json!({"sessionId":sid})).await;
    let cancel = c
        .next_where(|m| m["method"] == "capability.cancel" && m.get("id").is_none())
        .await;
    assert_eq!(cancel["params"]["requestId"], req["id"]);
    assert_eq!(cancel["params"]["sessionId"], sid);
    c.event("turn_complete").await;
    // A late response for the abandoned call is ignored, not an error.
    c.respond(&req, json!({"content":"late"})).await;
    assert_eq!(
        c.call("session.list", json!({})).await["sessions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn timeout_fails_the_call_and_cancels_on_the_client() {
    let (mut c, _) = start(
        nav_steps(),
        Arc::new(PolicyGate),
        Duration::from_millis(150),
    );
    c.init(&["browser"]).await;
    let sid = c.session().await;
    c.turn(&sid, "allow-all").await;
    let req = c.core_request("capability.invoke").await;
    let r = c.event("tool_result").await;
    assert_eq!(r["isError"], true);
    assert!(
        r["content"].as_str().unwrap().contains("did not answer"),
        "{r}"
    );
    let cancel = c.next_where(|m| m["method"] == "capability.cancel").await;
    assert_eq!(cancel["params"]["requestId"], req["id"]);
    c.event("turn_complete").await;
}

#[tokio::test]
async fn disconnect_mid_call_fails_the_call_and_the_server_exits() {
    let (mut c, _) = start(nav_steps(), Arc::new(PolicyGate), Duration::from_secs(60));
    c.init(&["browser"]).await;
    let sid = c.session().await;
    c.turn(&sid, "allow-all").await;
    c.core_request("capability.invoke").await;
    let Client { w, r, server, .. } = c;
    drop(w);
    drop(r);
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("server hangs")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn executor_reports_disconnect_clearly() {
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    let exec = Arc::new(ClientCapabilityToolExecutor::new(
        Arc::new(MockTools::new()),
    ));
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let link = ClientLink::new(tx);
    link.set_capabilities(["browser".to_string()]);
    exec.attach_client(Some(link.clone()));
    assert!(exec.list_tools().iter().any(|t| t.name == "browser_click"));

    let ctx = ToolContext {
        session_id: "s".into(),
        turn_id: "t".into(),
        work_dir: None,
        cancel: CancellationToken::new(),
    };
    let e2 = exec.clone();
    let task = tokio::spawn(async move {
        e2.execute(&call("c1", "browser_click", r#"{"element_id":1}"#), &ctx)
            .await
            .unwrap()
    });
    let sent = rx.recv().await.unwrap();
    assert!(sent.contains("capability.invoke"));
    link.close();
    let out = task.await.unwrap();
    assert!(out.is_error);
    assert!(out.content.contains("disconnected"), "{}", out.content);
    // Once closed, the tools disappear and new calls fail fast.
    assert!(!exec.list_tools().iter().any(|t| t.name == "browser_click"));
}
