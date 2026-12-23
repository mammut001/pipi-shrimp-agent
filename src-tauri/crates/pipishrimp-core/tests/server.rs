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
        Self::start_with(steps, tools, gate, ServeOptions::default())
    }

    fn start_with(
        steps: Vec<MockStep>,
        tools: MockTools,
        gate: Arc<dyn PermissionGate>,
        options: ServeOptions,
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
        let server = tokio::spawn(serve_with_options(sr, sw, deps, options));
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
async fn initialize_negotiates_a_version_range() {
    let (mut c, _, _) = Client::start_with(
        vec![],
        tools(),
        Arc::new(PolicyGate),
        ServeOptions::default().with_schema_version(8),
    );
    // a client range that does not overlap: the error names both ranges, nothing initialised
    let r = c
        .call_full(
            "initialize",
            json!({"protocolVersion":3,"minProtocolVersion":2,"client":"desktop"}),
        )
        .await;
    assert_eq!(r["error"]["code"], -32602);
    let msg = r["error"]["message"].as_str().unwrap();
    assert!(
        msg.contains("protocol 1..1") && msg.contains("needs 2..3"),
        "{msg}"
    );
    assert!(msg.contains("PIPISHRIMP_BIN"), "{msg}");
    // a wider client range picks the core's version
    let r = c
        .call(
            "initialize",
            json!({"protocolVersion":3,"minProtocolVersion":1,"client":"desktop"}),
        )
        .await;
    assert_eq!(r["protocolVersion"], 1);
    assert_eq!(r["minProtocolVersion"], 1);
    assert_eq!(r["maxProtocolVersion"], 1);
    assert_eq!(r["schemaVersion"], 8);

    // an old client (only protocolVersion 1) behaves as before
    let (mut c, _, _) = Client::start(vec![], tools(), Arc::new(PolicyGate));
    let r = c
        .call("initialize", json!({"protocolVersion":1,"client":"tui"}))
        .await;
    assert_eq!(r["protocolVersion"], 1);
    assert!(r.get("schemaVersion").is_none());
}

struct FakeCatalog(Result<(String, Vec<String>), pipishrimp_core::CatalogError>);

#[async_trait::async_trait]
impl pipishrimp_core::ModelCatalog for FakeCatalog {
    async fn list(
        &self,
        provider_id: Option<&str>,
    ) -> Result<(String, Vec<String>), pipishrimp_core::CatalogError> {
        assert!(provider_id.is_none() || provider_id == Some("anthropic"));
        self.0.clone()
    }
}

#[tokio::test]
async fn models_list_goes_through_the_catalog() {
    let ok = FakeCatalog(Ok(("anthropic".into(), vec!["m2".into(), "m1".into()])));
    let (mut c, _, _) = Client::start_with(
        vec![],
        tools(),
        Arc::new(PolicyGate),
        ServeOptions::default().with_models(Arc::new(ok)),
    );
    c.init().await;
    let r = c.call("models.list", json!({})).await;
    assert_eq!(r, json!({"models":["m2","m1"],"provider":"anthropic"}));
    let r = c
        .call("models.list", json!({"providerId":"anthropic"}))
        .await;
    assert_eq!(r["provider"], "anthropic");

    let none = FakeCatalog(Err(pipishrimp_core::CatalogError::NotConfigured(
        "no provider configured".into(),
    )));
    let (mut c, _, _) = Client::start_with(
        vec![],
        tools(),
        Arc::new(PolicyGate),
        ServeOptions::default().with_models(Arc::new(none)),
    );
    c.init().await;
    let r = c.call_full("models.list", json!({})).await;
    assert_eq!(r["error"]["code"], -32007);

    let fail = FakeCatalog(Err(pipishrimp_core::CatalogError::Failed(
        "endpoint answered HTTP 500".into(),
    )));
    let (mut c, _, _) = Client::start_with(
        vec![],
        tools(),
        Arc::new(PolicyGate),
        ServeOptions::default().with_models(Arc::new(fail)),
    );
    c.init().await;
    let r = c.call_full("models.list", json!({})).await;
    assert_eq!(r["error"]["code"], -32603);

    // no catalog wired at all
    let (mut c, _, _) = Client::start(vec![], tools(), Arc::new(PolicyGate));
    c.init().await;
    let r = c.call_full("models.list", json!({})).await;
    assert_eq!(r["error"]["code"], -32007);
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
async fn a_line_that_is_not_utf8_gets_a_parse_error_and_the_connection_survives() {
    let (mut c, _, _) = Client::start(vec![], tools(), Arc::new(PolicyGate));
    c.init().await;
    c.w.write_all(&[0xff, 0xfe, 0xfd, b'\n']).await.unwrap();
    let m = c.read_msg().await;
    assert_eq!(m["error"]["code"], -32700, "{m}");
    assert!(m["id"].is_null());
    // the stream is still usable afterwards
    let r = c.call("session.list", json!({})).await;
    assert_eq!(r["sessions"], json!([]));
}

#[tokio::test]
async fn odd_but_valid_json_never_breaks_the_connection() {
    let (mut c, _, _) = Client::start(vec![], tools(), Arc::new(PolicyGate));
    c.init().await;
    let deep = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
    for line in [
        "null",
        "[]",
        "123",
        "\"text\"",
        "true",
        "{}",
        r#"[{"jsonrpc":"2.0","id":1,"method":"session.list"}]"#,
        r#"{"jsonrpc":"2.0","method":"session.list"}"#,
        r#"{"jsonrpc":"2.0","id":{"a":1},"method":"session.list"}"#,
        r#"{"jsonrpc":"2.0","id":1.5,"method":"session.list"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":42}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"turn.send","params":"not an object"}"#,
        deep.as_str(),
        "\u{feff}",
        "   ",
    ] {
        c.send_raw(line).await;
    }
    // whatever was answered or ignored above, the connection still serves requests
    let r = c.call("session.list", json!({})).await;
    assert_eq!(r["sessions"], json!([]));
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

    // The whole stored conversation, for GUI clients.
    let history = c.call("session.messages", json!({"sessionId": sid})).await;
    let msgs = history["messages"].as_array().unwrap();
    let roles: Vec<_> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, vec!["user", "assistant", "tool", "assistant"]);
    assert_eq!(msgs[0]["content"], "hi");
    assert_eq!(msgs[1]["toolCalls"][0]["name"], "echo");
    assert_eq!(msgs[2]["toolCallId"], "c1");
    assert!(msgs[2].get("isError").is_none());
    assert_eq!(msgs[3]["content"], "hello");
    let missing = c
        .call_full("session.messages", json!({"sessionId": "nope"}))
        .await;
    assert_eq!(missing["error"]["code"], -32602);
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
    let rid = req["requestId"].as_str().unwrap().to_string();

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
        .any(|e| e["type"] == "tool_result" && e["isError"] == false));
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

// ------------------------------------------------------------- new surface

#[tokio::test]
async fn wire_uses_camel_case_everywhere() {
    let steps = vec![MockStep::tool("c1", "echo", "{}"), MockStep::text("hi")];
    let (mut c, _, _) = Client::start(steps, tools(), Arc::new(PolicyGate));
    c.init().await;
    let created = c.call("session.create", json!({"title":"t"})).await;
    let sid = created["sessionId"].as_str().unwrap().to_string();
    for k in [
        "sessionId",
        "title",
        "createdAt",
        "updatedAt",
        "projectFolder",
        "model",
    ] {
        assert!(created["session"].get(k).is_some(), "missing {k}");
    }
    c.call("turn.send", json!({"sessionId": sid, "text": "x"}))
        .await;
    let ev = c.events_until_terminal().await;
    let all = serde_json::to_string(&ev).unwrap();
    for bad in [
        "is_error",
        "request_id",
        "token_usage",
        "input_tokens",
        "session_id",
    ] {
        assert!(!all.contains(bad), "{bad} in {all}");
    }
    assert!(ev
        .iter()
        .any(|e| e["type"] == "tool_result" && e["isError"] == false));
    let done = ev.last().unwrap();
    assert!(done["tokenUsage"]["inputTokens"].is_u64());
    let listed = c.call("session.list", json!({})).await;
    assert_eq!(listed["sessions"][0]["sessionId"], sid.as_str());
}

#[tokio::test]
async fn config_provider_is_redacted_and_notifies_listener() {
    use std::sync::Mutex;
    let seen: Arc<Mutex<Vec<pipishrimp_protocol::ProviderConfig>>> = Default::default();
    let seen2 = seen.clone();
    let options = ServeOptions::default().with_provider_listener(Arc::new(
        move |p: &pipishrimp_protocol::ProviderConfig| seen2.lock().unwrap().push(p.clone()),
    ));
    let (mut c, _, _) = Client::start_with(vec![], tools(), Arc::new(PolicyGate), options);
    c.init().await;

    let none = c.call("config.get", json!({"key":"provider"})).await;
    assert_eq!(none, json!({"key":"provider","value":null}));

    let set = c
        .call(
            "config.set",
            json!({"key":"provider","value":{
                "id":"anthropic","style":"anthropic","baseUrl":"https://x","model":"m","apiKey":"sk-secret"}}),
        )
        .await;
    assert_eq!(set, json!({"key":"provider"}));
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(
        seen.lock().unwrap()[0].api_key.as_deref(),
        Some("sk-secret")
    );

    let got = c.call("config.get", json!({"key":"provider"})).await;
    assert!(!got.to_string().contains("sk-secret"));
    assert_eq!(got["value"]["apiKey"], "<redacted>");
    assert_eq!(got["value"]["baseUrl"], "https://x");

    // invalid provider: error must not echo the secret, listener not called
    let bad = c
        .call_full(
            "config.set",
            json!({"key":"provider","value":{"id":5,"style":"x","apiKey":"sk-leak"}}),
        )
        .await;
    assert_eq!(bad["error"]["code"], -32602);
    assert!(!bad.to_string().contains("sk-leak"));
    assert_eq!(seen.lock().unwrap().len(), 1);

    // generic keys round-trip; secret-looking fields are still masked
    c.call("config.set", json!({"key":"theme","value":"dark"}))
        .await;
    assert_eq!(
        c.call("config.get", json!({"key":"theme"})).await["value"],
        "dark"
    );
    c.call(
        "config.set",
        json!({"key":"x","value":{"token":"tok-1","a":1}}),
    )
    .await;
    let x = c.call("config.get", json!({"key":"x"})).await;
    assert!(!x.to_string().contains("tok-1"));

    // The orchestrator config is not masked: profile names are user-chosen ("token-counter").
    let orch =
        json!({"enabled":true,"workerProfiles":{"token-counter":{"role":"code","model":"m-1"}}});
    c.call("config.set", json!({"key":"orchestrator","value":orch}))
        .await;
    let got = c.call("config.get", json!({"key":"orchestrator"})).await;
    // (the core fills in defaults when it stores the config, so compare the profiles only)
    assert_eq!(got["value"]["workerProfiles"], orch["workerProfiles"]);
}

#[tokio::test]
async fn run_start_resolves_complete_without_contract() {
    let (mut c, _, _) = Client::start(vec![MockStep::text("done")], tools(), Arc::new(PolicyGate));
    c.init().await;
    let r = c.call("run.start", json!({"text":"hi"})).await;
    assert_eq!(r["state"], "complete");
    assert!(r["turnId"].is_string() && r["sessionId"].is_string());
    let listed = c.call("session.list", json!({})).await;
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn run_start_accepted_and_rejected_with_repair_budget() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().to_string_lossy().to_string();

    let (mut c, _, _) = Client::start(vec![MockStep::text("ok")], tools(), Arc::new(PolicyGate));
    c.init().await;
    let r = c
        .call(
            "run.start",
            json!({"text":"x","projectFolder":folder,"acceptCommands":["exit 0"]}),
        )
        .await;
    assert_eq!(r["state"], "accepted");

    // exit 1 with 1 repair: model is called twice, then rejected
    let (mut c, llm, _) = Client::start(
        vec![MockStep::text("a"), MockStep::text("b")],
        tools(),
        Arc::new(PolicyGate),
    );
    c.init().await;
    let r = c
        .call(
            "run.start",
            json!({"text":"x","projectFolder":folder,"acceptCommands":["exit 1"],"maxRepairTurns":1}),
        )
        .await;
    assert_eq!(r["state"], "rejected");
    assert!(r["detail"].is_string());
    assert_eq!(llm.requests().len(), 2);
}

#[tokio::test]
async fn run_start_error_state_and_invalid_params() {
    let (mut c, _, _) = Client::start(
        vec![MockStep::Fail("boom".into())],
        tools(),
        Arc::new(PolicyGate),
    );
    c.init().await;
    let r = c.call("run.start", json!({"text":"x"})).await;
    assert_eq!(r["state"], "error");
    assert!(r["detail"].is_string());
    let bad = c.call_full("run.start", json!({})).await;
    assert_eq!(bad["error"]["code"], -32602);
}

#[tokio::test]
async fn session_list_hides_research_experiment_sessions_but_they_stay_reachable() {
    let (mut c, _, _) = Client::start(vec![], tools(), Arc::new(PolicyGate));
    c.init().await;
    let normal = c
        .call(
            "session.create",
            json!({"projectFolder": "/home/me/project"}),
        )
        .await;
    let exp = c
        .call(
            "session.create",
            json!({"projectFolder": "/repo/.pipishrimp/research/wt/exp-3"}),
        )
        .await;
    // near misses are listed: the folder itself, and a path that only looks similar
    let near1 = c
        .call(
            "session.create",
            json!({"projectFolder": "/repo/.pipishrimp/research/wt"}),
        )
        .await;
    let near2 = c
        .call(
            "session.create",
            json!({"projectFolder": "/repo/.pipishrimp/research/log/exp-3"}),
        )
        .await;
    // "wt/" with nothing after it, and a different directory that merely starts with "wt"
    let near3 = c
        .call(
            "session.create",
            json!({"projectFolder": "/repo/.pipishrimp/research/wt/"}),
        )
        .await;
    let near4 = c
        .call(
            "session.create",
            json!({"projectFolder": "/repo/.pipishrimp/research/wtx/exp-1"}),
        )
        .await;
    let win = c
        .call(
            "session.create",
            json!({"projectFolder": "C:\\repo\\.pipishrimp\\research\\wt\\exp-4"}),
        )
        .await;

    let listed = c.call("session.list", json!({})).await;
    let ids: Vec<&str> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["sessionId"].as_str().unwrap())
        .collect();
    let id = |v: &Value| v["sessionId"].as_str().unwrap().to_string();
    assert!(ids.contains(&id(&normal).as_str()), "{ids:?}");
    assert!(
        ids.contains(&id(&near1).as_str()) && ids.contains(&id(&near2).as_str()),
        "{ids:?}"
    );
    assert!(
        ids.contains(&id(&near3).as_str()) && ids.contains(&id(&near4).as_str()),
        "{ids:?}"
    );
    assert!(
        !ids.contains(&id(&exp).as_str()),
        "experiment listed: {ids:?}"
    );
    assert!(
        !ids.contains(&id(&win).as_str()),
        "windows-style experiment listed: {ids:?}"
    );

    // hidden sessions are still reachable by id
    let resumed = c
        .call("session.resume", json!({"sessionId": id(&exp)}))
        .await;
    assert_eq!(
        resumed["sessionId"].as_str(),
        Some(id(&exp).as_str()),
        "{resumed}"
    );
    let deleted = c
        .call("session.delete", json!({"sessionId": id(&exp)}))
        .await;
    assert_eq!(deleted["deleted"], true, "{deleted}");
}

#[tokio::test]
async fn run_start_keeps_serving_permission_respond_while_running() {
    let steps = vec![MockStep::tool("c1", "write", "{}"), MockStep::text("done")];
    let (mut c, _, tools) = Client::start(steps, tools(), Arc::new(InteractiveGate::new()));
    c.init().await;
    // send run.start without waiting for its response
    c.send_raw(
        &json!({"jsonrpc":"2.0","id":100,"method":"run.start",
                "params":{"text":"x","permissionMode":"ask"}})
        .to_string(),
    )
    .await;
    let seen = c.events_until("permission_request").await;
    let rid = seen.last().unwrap()["requestId"]
        .as_str()
        .unwrap()
        .to_string();
    c.call(
        "permission.respond",
        json!({"requestId": rid, "decision":"allow_once"}),
    )
    .await;
    loop {
        let m = c.read_msg().await;
        if m.get("id") == Some(&json!(100)) {
            assert_eq!(m["result"]["state"], "complete");
            break;
        }
    }
    assert_eq!(tools.executed().len(), 1);
}

// ------------------------------------------------- per-turn agent overrides

async fn new_session(c: &mut Client) -> String {
    c.call("session.create", json!({})).await["sessionId"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn turn_send_overrides_system_prompt_tools_and_provider() {
    let steps = vec![
        MockStep::tool("c1", "write", "{}"), // outside the allowlist
        MockStep::text("gave up"),
    ];
    let (mut c, llm, tools) = Client::start(steps, tools(), Arc::new(PolicyGate));
    c.init().await;
    let sid = new_session(&mut c).await;
    c.call(
        "turn.send",
        json!({
            "sessionId": sid, "text": "go", "permissionMode": "allow-all",
            "systemPrompt": "agent prompt", "allowedTools": ["echo"],
            "provider": {"id":"p","style":"openai","baseUrl":"http://x","model":"m","apiKey":"sk-agent"},
        }),
    )
    .await;
    let ev = c.events_until_terminal().await;
    // the disallowed call was refused, never executed
    let res = ev.iter().find(|e| e["type"] == "tool_result").unwrap();
    assert_eq!(res["isError"], true);
    assert!(res["content"].as_str().unwrap().contains("disabled"));
    assert!(tools.executed().is_empty());
    let reqs = llm.requests();
    assert_eq!(reqs[0].system.as_deref(), Some("agent prompt"));
    assert_eq!(
        reqs[0]
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["echo"]
    );
    assert_eq!(reqs[0].provider.as_ref().unwrap().id, "p");
    assert!(!format!("{:?}", reqs[0]).contains("sk-agent"));
}

#[tokio::test]
async fn turn_send_and_run_start_system_prompt_suffix_is_appended_and_validated() {
    let (mut c, llm, _) = Client::start(
        vec![MockStep::text("a"), MockStep::text("b")],
        tools(),
        Arc::new(PolicyGate),
    );
    c.init().await;
    let sid = new_session(&mut c).await;
    c.call(
        "turn.send",
        json!({"sessionId": sid, "text": "go", "systemPrompt": "P", "systemPromptSuffix": "SFX"}),
    )
    .await;
    c.events_until_terminal().await;
    assert_eq!(llm.requests()[0].system.as_deref(), Some("P\n\nSFX"));
    let long = "x".repeat(16_001);
    for bad in [long.as_str(), "a\u{0}b"] {
        let r = c
            .call_full(
                "turn.send",
                json!({"sessionId": sid, "text": "go", "systemPromptSuffix": bad}),
            )
            .await;
        assert_eq!(r["error"]["code"], -32602);
        let r = c
            .call_full("run.start", json!({"text":"x","systemPromptSuffix": bad}))
            .await;
        assert_eq!(r["error"]["code"], -32602);
    }
    assert_eq!(llm.requests().len(), 1);
    let r = c
        .call(
            "run.start",
            json!({"text":"x","systemPrompt":"R","systemPromptSuffix":"S2"}),
        )
        .await;
    assert_eq!(r["state"], "complete");
    assert_eq!(llm.requests()[1].system.as_deref(), Some("R\n\nS2"));
}

#[tokio::test]
async fn turn_send_empty_allowlist_means_no_tools() {
    let (mut c, llm, _) = Client::start(vec![MockStep::text("hi")], tools(), Arc::new(PolicyGate));
    c.init().await;
    let sid = new_session(&mut c).await;
    c.call(
        "turn.send",
        json!({"sessionId": sid, "text": "go", "allowedTools": []}),
    )
    .await;
    c.events_until_terminal().await;
    assert!(llm.requests()[0].tools.is_empty());
}

#[tokio::test]
async fn turn_send_max_tool_rounds_overrides_core_default() {
    let (mut c, _, _) = Client::start(
        vec![
            MockStep::tool("c1", "echo", "{}"),
            MockStep::tool("c2", "echo", "{}"),
            MockStep::tool("c3", "echo", "{}"),
        ],
        tools(),
        Arc::new(PolicyGate),
    );
    c.init().await;
    let sid = new_session(&mut c).await;
    c.call(
        "turn.send",
        json!({"sessionId": sid, "text": "go", "maxToolRounds": 2, "permissionMode":"allow-all"}),
    )
    .await;
    let ev = c.events_until_terminal().await;
    let last = ev.last().unwrap();
    assert_eq!(last["type"], "error");
    assert!(last["error"]
        .as_str()
        .unwrap()
        .contains("max tool rounds (2)"));
}

#[tokio::test]
async fn turn_send_delivery_report_contract_without_commands() {
    // requireDeliveryReport alone attaches a contract: text without a
    // [[DELIVERY]] block is repaired once, then rejected.
    let (mut c, llm, _) = Client::start(
        vec![MockStep::text("no block"), MockStep::text("still none")],
        tools(),
        Arc::new(PolicyGate),
    );
    c.init().await;
    let sid = new_session(&mut c).await;
    c.call(
        "turn.send",
        json!({"sessionId": sid, "text": "go", "requireDeliveryReport": true}),
    )
    .await;
    let ev = c.events_until_terminal().await;
    assert!(ev
        .iter()
        .any(|e| e["type"] == "completion_update" && e["state"] == "rejected"));
    assert_eq!(ev.last().unwrap()["type"], "error");
    assert_eq!(llm.requests().len(), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn run_start_accepts_structured_acceptance_commands_and_repair_budget() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().to_string_lossy().to_string();
    let (mut c, llm, _) = Client::start(
        vec![
            MockStep::text("a"),
            MockStep::text("b"),
            MockStep::text("c"),
        ],
        tools(),
        Arc::new(PolicyGate),
    );
    c.init().await;
    let r = c
        .call(
            "run.start",
            json!({"text":"x","projectFolder":folder,"maxRepairTurns":2,
                   "acceptanceCommands":[{"command":"exit 1","timeoutMs":5000}]}),
        )
        .await;
    assert_eq!(r["state"], "rejected");
    assert_eq!(llm.requests().len(), 3);
}

#[tokio::test]
async fn session_compact_over_the_wire() {
    let steps = vec![MockStep::text("hi"), MockStep::text("SUMMARY")];
    let (mut c, llm, _) = Client::start(steps, tools(), Arc::new(PolicyGate));
    c.init().await;
    let sid = c.call("session.create", json!({})).await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    // Nothing to compact yet.
    let r = c.call("session.compact", json!({"sessionId": sid})).await;
    assert_eq!(r["compacted"], false);
    assert!(r["reason"].is_string());

    c.call(
        "turn.send",
        json!({"sessionId": sid, "text": "x".repeat(4000)}),
    )
    .await;
    c.events_until_terminal().await;

    let r = c
        .call(
            "session.compact",
            json!({"sessionId": sid, "instructions": "keep names"}),
        )
        .await;
    assert_eq!(r["compacted"], true);
    assert_eq!(r["summarizedMessages"], 1);
    assert!(r["beforeTokens"].as_u64().unwrap() > r["afterTokens"].as_u64().unwrap());
    assert!(llm.requests()[1].messages[0].content.contains("keep names"));
    let ev = c.events_until("status_update").await;
    assert!(ev
        .iter()
        .any(|e| e["type"] == "compaction" && e["summarizedMessages"] == 1));

    let missing = c
        .call_full("session.compact", json!({"sessionId": "nope"}))
        .await;
    assert_eq!(missing["error"]["code"], -32602);
}

#[tokio::test]
async fn session_compact_uses_the_model_it_is_given() {
    let steps = vec![MockStep::text("hi"), MockStep::text("SUMMARY")];
    let (mut c, llm, _) = Client::start(steps, tools(), Arc::new(PolicyGate));
    c.init().await;
    let sid = c
        .call("session.create", json!({"model": "model-at-creation"}))
        .await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    c.call(
        "turn.send",
        json!({"sessionId": sid, "text": "x".repeat(4000)}),
    )
    .await;
    c.events_until_terminal().await;
    let r = c
        .call(
            "session.compact",
            json!({"sessionId": sid, "model": "model-in-use"}),
        )
        .await;
    assert_eq!(r["compacted"], true);
    assert_eq!(llm.requests()[1].model.as_deref(), Some("model-in-use"));
}

#[tokio::test]
async fn session_delete_only_if_empty_keeps_a_used_session() {
    let (mut c, _llm, _) = Client::start(vec![MockStep::text("hi")], tools(), Arc::new(PolicyGate));
    c.init().await;
    let mut ids = Vec::new();
    for _ in 0..2 {
        let r = c.call("session.create", json!({})).await;
        ids.push(r["sessionId"].as_str().unwrap().to_string());
    }
    c.call("turn.send", json!({"sessionId": ids[0], "text": "keep me"}))
        .await;
    c.events_until_terminal().await;

    let kept = c
        .call(
            "session.delete",
            json!({"sessionId": ids[0], "onlyIfEmpty": true}),
        )
        .await;
    assert_eq!(kept, json!({"deleted": false}));
    let gone = c
        .call(
            "session.delete",
            json!({"sessionId": ids[1], "onlyIfEmpty": true}),
        )
        .await;
    assert_eq!(gone, json!({"deleted": true}));
    let listed = c.call("session.list", json!({})).await;
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listed["sessions"][0]["sessionId"], ids[0].as_str());
}

#[tokio::test]
async fn a_compaction_in_progress_can_be_cancelled_over_the_wire() {
    // The summary request hangs: before, the connection read nothing more until it returned,
    // so the cancel meant to stop it was never seen.
    let steps = vec![MockStep::text("hi"), MockStep::HangAfter(vec![])];
    let (mut c, _llm, _) = Client::start(steps, tools(), Arc::new(PolicyGate));
    c.init().await;
    let sid = c.call("session.create", json!({})).await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    c.call(
        "turn.send",
        json!({"sessionId": sid, "text": "x".repeat(4000)}),
    )
    .await;
    c.events_until_terminal().await;
    c.send_raw(
        &json!({"jsonrpc":"2.0","id":900,"method":"session.compact","params":{"sessionId": sid}})
            .to_string(),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let cancel = c.call_full("turn.cancel", json!({"sessionId": sid})).await;
    assert!(cancel.get("error").is_none(), "{cancel}");
    // The compaction ends (cancelled), and its request is answered.
    loop {
        let m = c.read_msg().await;
        if m.get("id") == Some(&json!(900)) {
            break;
        }
    }
}

#[tokio::test]
async fn session_rename_and_delete_over_the_wire() {
    let (mut c, _llm, _) = Client::start(vec![MockStep::text("hi")], tools(), Arc::new(PolicyGate));
    c.init().await;
    let sid = c.call("session.create", json!({})).await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    assert_eq!(
        c.call(
            "session.rename",
            json!({"sessionId": sid, "title": "  Renamed  "})
        )
        .await,
        json!({})
    );
    let listed = c.call("session.list", json!({})).await;
    assert_eq!(listed["sessions"][0]["title"], "Renamed");
    let empty = c
        .call_full("session.rename", json!({"sessionId": sid, "title": " "}))
        .await;
    assert_eq!(empty["error"]["code"], -32602);
    let missing = c
        .call_full("session.rename", json!({"sessionId": "nope", "title": "x"}))
        .await;
    assert_eq!(missing["error"]["code"], -32602);

    assert_eq!(
        c.call("session.delete", json!({"sessionId": sid})).await,
        json!({"deleted": true})
    );
    assert!(c.call("session.list", json!({})).await["sessions"]
        .as_array()
        .unwrap()
        .is_empty());
    let again = c
        .call_full("session.delete", json!({"sessionId": sid}))
        .await;
    assert_eq!(again["error"]["code"], -32602);
}

#[tokio::test]
async fn run_start_followed_by_eof_does_not_start_a_turn() {
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    struct CreatePauseStore {
        inner: MemoryStore,
        pause_create: AtomicBool,
        entered: Notify,
        release: Notify,
    }

    #[async_trait]
    impl SessionStore for CreatePauseStore {
        async fn create_session(&self, meta: SessionMeta) -> anyhow::Result<()> {
            if self.pause_create.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.inner.create_session(meta).await
        }
        async fn get_session(&self, id: &str) -> anyhow::Result<Option<SessionMeta>> {
            self.inner.get_session(id).await
        }
        async fn list_sessions(&self) -> anyhow::Result<Vec<SessionMeta>> {
            self.inner.list_sessions().await
        }
        async fn append_messages(&self, id: &str, messages: &[ChatMessage]) -> anyhow::Result<()> {
            self.inner.append_messages(id, messages).await
        }
        async fn load_messages(&self, id: &str) -> anyhow::Result<Vec<ChatMessage>> {
            self.inner.load_messages(id).await
        }
        async fn rename_session(&self, id: &str, title: &str) -> anyhow::Result<()> {
            self.inner.rename_session(id, title).await
        }
        async fn delete_session(&self, id: &str) -> anyhow::Result<bool> {
            self.inner.delete_session(id).await
        }
    }

    let llm = Arc::new(MockLlm::new(vec![MockStep::tool("c1", "write", "{}")]));
    let store = Arc::new(CreatePauseStore {
        inner: MemoryStore::new(),
        pause_create: AtomicBool::new(false),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let rt = SessionRuntime::new(
        RuntimeDeps {
            llm: llm.clone(),
            tools: Arc::new(tools()),
            store: store.clone(),
            permissions: Arc::new(InteractiveGate::new()),
        },
        RuntimeConfig::default(),
    );
    let (client_io, server_io) = duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server_io);
    let server = tokio::spawn(serve_with_runtime(sr, sw, rt.clone()));
    let (cr, cw) = tokio::io::split(client_io);
    let mut c = Client {
        w: cw,
        r: BufReader::new(cr).lines(),
        next_id: 1,
        notes: vec![],
        server,
    };
    c.init().await;

    store.pause_create.store(true, Ordering::SeqCst);
    c.send_raw(
        &json!({"jsonrpc":"2.0","id":100,"method":"run.start",
                "params":{"text":"x","permissionMode":"ask"}})
        .to_string(),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), store.entered.notified())
        .await
        .unwrap();

    c.w.shutdown().await.unwrap();
    // The server sees EOF and cancels everything while the session is still being created.
    tokio::time::sleep(Duration::from_millis(100)).await;
    store.release.notify_one();
    let res = tokio::time::timeout(Duration::from_secs(5), c.server)
        .await
        .expect("server did not exit")
        .unwrap();
    assert!(res.is_ok());
    assert!(
        llm.requests().is_empty(),
        "run.start must not start a turn after EOF"
    );
    for s in store.list_sessions().await.unwrap() {
        assert!(!rt.is_busy(&s.id), "session {} left busy after EOF", s.id);
    }
}

#[tokio::test]
async fn session_compact_followed_by_eof_does_not_outlive_connection() {
    use async_trait::async_trait;
    use futures::stream::{self, StreamExt};
    use tokio::sync::Notify;

    struct CompactPauseLlm {
        entered: Notify,
        release: Notify,
    }

    #[async_trait]
    impl LlmClient for CompactPauseLlm {
        async fn stream_chat(&self, request: ChatRequest) -> anyhow::Result<LlmStream> {
            let is_compact = request
                .messages
                .first()
                .is_some_and(|m| m.content.starts_with("Summarise the conversation below"));
            if is_compact {
                self.entered.notify_one();
                self.release.notified().await;
                return Ok(stream::iter(vec![Ok(LlmChunk::Text("SUMMARY".into()))]).boxed());
            }
            Ok(stream::iter(vec![Ok(LlmChunk::Text("hi".into()))]).boxed())
        }
    }

    let llm = Arc::new(CompactPauseLlm {
        entered: Notify::new(),
        release: Notify::new(),
    });
    let rt = SessionRuntime::new(
        RuntimeDeps {
            llm: llm.clone(),
            tools: Arc::new(tools()),
            store: Arc::new(MemoryStore::new()),
            permissions: Arc::new(PolicyGate),
        },
        RuntimeConfig::default(),
    );
    let (client_io, server_io) = duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server_io);
    let server = tokio::spawn(serve_with_runtime(sr, sw, rt.clone()));
    let (cr, cw) = tokio::io::split(client_io);
    let mut c = Client {
        w: cw,
        r: BufReader::new(cr).lines(),
        next_id: 1,
        notes: vec![],
        server,
    };
    c.init().await;
    let sid = c.call("session.create", json!({})).await["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    c.call(
        "turn.send",
        json!({"sessionId": sid, "text": "x".repeat(4000)}),
    )
    .await;
    c.events_until_terminal().await;

    c.send_raw(
        &json!({"jsonrpc":"2.0","id":200,"method":"session.compact","params":{"sessionId": sid}})
            .to_string(),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), llm.entered.notified())
        .await
        .unwrap();
    assert!(rt.is_busy(&sid));

    c.w.shutdown().await.unwrap();
    let res = tokio::time::timeout(Duration::from_secs(5), c.server)
        .await
        .expect("server did not exit")
        .unwrap();
    assert!(res.is_ok());

    // Without releasing the summary call, the session.compact task must have been
    // dropped on EOF and released its turn slot.
    for _ in 0..200 {
        if !rt.is_busy(&sid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("session.compact outlived the connection and kept the session busy");
}
