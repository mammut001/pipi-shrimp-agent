//! Restricted plugin connections: the core serves the protocol over a plugin
//! child's stdio (here: tokio duplex pipes) with a `PluginScope`.

mod common;

use common::wait_for;
use pipishrimp_core::mock::{MemoryStore, MockLlm, MockStep, MockTools};
use pipishrimp_core::*;
use pipishrimp_protocol::{error_code, method_all, Event, RiskLevel};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{
    duplex, AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};

// ---------------------------------------------------------------- rig

struct Rig {
    rt: SessionRuntime,
    llm: Arc<MockLlm>,
    inner: Arc<MockTools>,
    config: Arc<InMemoryConfigStore>,
}

fn rig_with(steps: Vec<MockStep>, gate: Arc<dyn PermissionGate>) -> Rig {
    let inner = Arc::new(
        MockTools::new()
            .tool("echo", true, RiskLevel::Low, |_| ToolOutput::ok("pong"))
            .tool("danger", false, RiskLevel::High, |_| ToolOutput::ok("boom")),
    );
    let tools = Arc::new(ClientCapabilityToolExecutor::new(inner.clone()));
    let llm = Arc::new(MockLlm::new(steps));
    let rt = SessionRuntime::new(
        RuntimeDeps {
            llm: llm.clone(),
            tools,
            store: Arc::new(MemoryStore::new()),
            permissions: gate,
        },
        RuntimeConfig::default(),
    );
    Rig {
        rt,
        llm,
        inner,
        config: Arc::new(InMemoryConfigStore::new()),
    }
}

fn rig(steps: Vec<MockStep>) -> Rig {
    rig_with(steps, Arc::new(PolicyGate))
}

struct Peer {
    w: WriteHalf<DuplexStream>,
    r: Lines<BufReader<ReadHalf<DuplexStream>>>,
    next_id: i64,
    stash: Vec<Value>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Rig {
    fn connect(&self, options: ServeOptions) -> Peer {
        let (client_io, server_io) = duplex(256 * 1024);
        let (sr, sw) = tokio::io::split(server_io);
        let server = tokio::spawn(serve_runtime_with_options(
            sr,
            sw,
            self.rt.clone(),
            options.with_config(self.config.clone()),
        ));
        let (cr, cw) = tokio::io::split(client_io);
        Peer {
            w: cw,
            r: BufReader::new(cr).lines(),
            next_id: 1,
            stash: vec![],
            server,
        }
    }

    async fn primary(&self) -> Peer {
        let mut p = self.connect(ServeOptions::default());
        p.ok(
            "initialize",
            json!({"protocolVersion":1,"client":"headless","capabilities":[]}),
        )
        .await;
        p
    }

    async fn plugin(&self, scope: PluginScope) -> Peer {
        self.plugin_with(scope, json!({})).await
    }

    /// `extra` is merged into the declared `plugin` object.
    async fn plugin_with(&self, scope: PluginScope, extra: Value) -> Peer {
        let mut decl = json!({"name": scope.name});
        for (k, v) in extra.as_object().unwrap() {
            decl[k] = v.clone();
        }
        let mut p = self.connect(ServeOptions::default().with_role(ConnectionRole::Plugin(scope)));
        p.ok("initialize", json!({"protocolVersion":1,"plugin":decl}))
            .await;
        p
    }
}

fn scope(name: &str) -> PluginScope {
    PluginScope::new(name)
}

impl Peer {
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

    /// Full response of one request; other messages are stashed.
    async fn raw(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        self.response(id).await
    }

    async fn response(&mut self, id: i64) -> Value {
        loop {
            let m = self.read().await;
            if m.get("id") == Some(&json!(id)) && m.get("method").is_none() {
                return m;
            }
            self.stash.push(m);
        }
    }

    async fn ok(&mut self, method: &str, params: Value) -> Value {
        let m = self.raw(method, params).await;
        assert!(m.get("error").is_none(), "{method}: {m}");
        m["result"].clone()
    }

    /// `(code, message)` of an error response.
    async fn err(&mut self, method: &str, params: Value) -> (i64, String) {
        let m = self.raw(method, params).await;
        let e = m
            .get("error")
            .unwrap_or_else(|| panic!("{method} should fail: {m}"));
        (
            e["code"].as_i64().unwrap(),
            e["message"].as_str().unwrap().to_string(),
        )
    }

    async fn denied(&mut self, method: &str, params: Value) -> String {
        let (code, msg) = self.err(method, params).await;
        assert_eq!(code, error_code::SCOPE_DENIED as i64, "{method}: {msg}");
        msg
    }

    async fn create(&mut self) -> String {
        self.ok("session.create", json!({})).await["sessionId"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn turn(&mut self, sid: &str, extra: Value) -> Value {
        let mut p = json!({"sessionId": sid, "text": "go"});
        for (k, v) in extra.as_object().unwrap() {
            p[k] = v.clone();
        }
        self.ok("turn.send", p).await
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

    async fn event(&mut self, ty: &'static str, sid: &str) -> Value {
        let sid = sid.to_string();
        self.next_where(move |m| {
            m["method"] == "event" && m["params"]["type"] == ty && m["params"]["sessionId"] == sid
        })
        .await["params"]
            .clone()
    }

    /// Every `event` notification seen so far (stash), session ids.
    fn event_sessions(&self) -> Vec<String> {
        self.stash
            .iter()
            .filter(|m| m["method"] == "event")
            .map(|m| m["params"]["sessionId"].as_str().unwrap().to_string())
            .collect()
    }

    /// Close both halves; returns the server task.
    fn close(self) -> tokio::task::JoinHandle<std::io::Result<()>> {
        self.server
    }
}

fn tool_step(name: &str) -> MockStep {
    MockStep::tool("c1", name, "{}")
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn method_matrix_every_protocol_method() {
    let rig = rig(vec![]);
    // config.set by the plugin must never land
    let mut primary = rig.primary().await;
    primary
        .ok("config.set", json!({"key":"k","value":"orig"}))
        .await;
    let mut p = rig.plugin(scope("matrix")).await;

    let allowed = [
        method_all::ALL[1], // session.create
        "session.resume",
        "session.list",
        "session.messages",
        "session.compact",
        "turn.send",
        "turn.cancel",
        "turn.inject",
        "session.undo",
        "agent.list",
        "agent.cancel",
        "events.replay",
    ];
    let denied = [
        "permission.respond",
        "config.get",
        "config.set",
        "models.list",
        "run.start",
        "session.rename",
        "session.delete",
        "events.lagged",
        "event",
        "capability.invoke",
        "capability.cancel",
        "tool.gate",
    ];
    // initialize is allowed but only once
    let (code, _) = p
        .err(
            "initialize",
            json!({"protocolVersion":1,"plugin":{"name":"matrix"}}),
        )
        .await;
    assert_eq!(code, error_code::INVALID_REQUEST as i64);
    // every method in the protocol is classified
    for m in method_all::ALL {
        assert!(
            *m == "initialize" || allowed.contains(m) || denied.contains(m),
            "unclassified method {m}"
        );
    }
    for m in denied {
        let msg = p.denied(m, json!({"key":"k","value":"x"})).await;
        assert!(msg.contains(m) || msg.contains("plugin"), "{msg}");
    }
    // allowed methods are never SCOPE_DENIED for their own params shape: with empty params
    // they fail on params, with a foreign session id they fail with SCOPE_DENIED
    for m in allowed {
        let r = p.raw(m, json!({"bogus":1})).await;
        let code = r["error"]["code"].as_i64().unwrap_or(0);
        assert_ne!(code, error_code::SCOPE_DENIED as i64, "{m}: {r}");
    }
    // unknown methods do not exist
    let (code, _) = p.err("nope.nothing", json!({})).await;
    assert_eq!(code, error_code::METHOD_NOT_FOUND as i64);
    // the denied config.set did not change anything
    assert_eq!(
        primary.ok("config.get", json!({"key":"k"})).await["value"],
        "orig"
    );
    // methods are gated before initialize too
    let mut raw =
        rig.connect(ServeOptions::default().with_role(ConnectionRole::Plugin(scope("early"))));
    let (code, _) = raw.err("session.list", json!({})).await;
    assert_eq!(code, error_code::INVALID_REQUEST as i64);
}

#[tokio::test]
async fn ownership_isolation_between_plugins_and_primary() {
    let rig = rig(vec![MockStep::text("a-done"), MockStep::text("b-done")]);
    let mut primary = rig.primary().await;
    let mut a = rig.plugin(scope("aa")).await;
    let mut b = rig.plugin(scope("bb")).await;
    let sp = primary.create().await;
    let sa = a.create().await;
    let sb = b.create().await;

    // unknown ids and foreign ids give the SAME error (no existence leak)
    let unknown = "00000000-0000-0000-0000-000000000000";
    let probe = |sid: String| {
        [
            ("session.resume", json!({"sessionId": sid})),
            ("session.messages", json!({"sessionId": sid})),
            ("turn.send", json!({"sessionId": sid, "text": "x"})),
            ("turn.cancel", json!({"sessionId": sid})),
            ("session.compact", json!({"sessionId": sid})),
            ("events.replay", json!({"sessionId": sid})),
            ("agent.list", json!({"sessionId": sid})),
        ]
    };
    for (m, params) in probe(unknown.into()) {
        let base = a.denied(m, params).await;
        for foreign in [&sb, &sp] {
            let (_, p) = probe(foreign.clone())
                .into_iter()
                .find(|(n, _)| *n == m)
                .unwrap();
            assert_eq!(a.denied(m, p).await, base, "{m}");
        }
    }
    // golden shape of the error
    let raw = a.raw("turn.cancel", json!({"sessionId": sb})).await;
    assert_eq!(
        raw["error"],
        json!({"code": -32004, "message": "session not accessible to this connection"})
    );
    // agent.cancel for an agent that is not ours
    a.denied("agent.cancel", json!({"agentId": "nope"})).await;

    // lists
    let listed = |v: Value| -> Vec<String> {
        v["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["sessionId"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        listed(a.ok("session.list", json!({})).await),
        vec![sa.clone()]
    );
    assert_eq!(
        listed(b.ok("session.list", json!({})).await),
        vec![sb.clone()]
    );
    // hidden from the primary by default, visible with the flag, tagged
    assert_eq!(
        listed(primary.ok("session.list", json!({})).await),
        vec![sp.clone()]
    );
    let all = primary
        .ok("session.list", json!({"includePluginSessions": true}))
        .await;
    let mut ids = listed(all.clone());
    ids.sort();
    let mut want = vec![sp.clone(), sa.clone(), sb.clone()];
    want.sort();
    assert_eq!(ids, want);
    let tag = |sid: &str| {
        all["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["sessionId"] == sid)
            .unwrap()
            .clone()
    };
    assert_eq!(tag(&sa)["createdBy"], "aa");
    assert_eq!(tag(&sb)["createdBy"], "bb");
    assert!(tag(&sp).get("createdBy").is_none());
    assert!(tag(&sa).get("detached").is_none());
    // the primary can still resume a plugin session explicitly (it is the user's client)
    primary.ok("session.resume", json!({"sessionId": sa})).await;

    // events: each plugin sees only its own session; the primary sees all
    a.turn(&sa, json!({})).await;
    a.event("turn_complete", &sa).await;
    b.turn(&sb, json!({})).await;
    b.event("turn_complete", &sb).await;
    // a round trip flushes everything the server queued before it
    a.ok("session.list", json!({})).await;
    b.ok("session.list", json!({})).await;
    assert!(a.event_sessions().iter().all(|s| *s == sa));
    assert!(!a.event_sessions().is_empty());
    assert!(b.event_sessions().iter().all(|s| *s == sb));
    primary.event("turn_complete", &sa).await;
    primary.event("turn_complete", &sb).await;
    // replay: own ok, foreign denied
    let rep = a
        .ok("events.replay", json!({"sessionId": sa, "afterSeq": 0}))
        .await;
    assert!(!rep["events"].as_array().unwrap().is_empty());
    a.denied("events.replay", json!({"sessionId": sb})).await;
}

#[tokio::test]
async fn permission_requests_reach_the_primary_and_plugin_cannot_answer() {
    let gate = Arc::new(InteractiveGate::new());
    let rig = rig_with(vec![tool_step("danger"), MockStep::text("done")], gate);
    let mut primary = rig.primary().await;
    let mut p = rig.plugin(scope("pp")).await;
    let sid = p.create().await;
    p.turn(&sid, json!({"permissionMode":"ask"})).await;

    let req = primary.event("permission_request", &sid).await;
    let rid = req["requestId"].as_str().unwrap().to_string();
    // the plugin owns the session so it sees the request too, but cannot answer it
    let seen = p.event("permission_request", &sid).await;
    assert_eq!(seen["requestId"], req["requestId"]);
    p.denied(
        "permission.respond",
        json!({"requestId": rid, "decision": "allow_once"}),
    )
    .await;
    assert!(rig.inner.executed().is_empty(), "tool ran without approval");
    // only the primary decides
    primary
        .ok(
            "permission.respond",
            json!({"requestId": rid, "decision": "allow_once"}),
        )
        .await;
    p.event("turn_complete", &sid).await;
    assert_eq!(rig.inner.executed().len(), 1);
}

#[tokio::test]
async fn without_an_interactive_gate_the_policy_decides() {
    let rig = rig(vec![tool_step("danger"), MockStep::text("done")]);
    let mut p = rig.plugin(scope("pp")).await;
    let sid = p.create().await;
    p.turn(&sid, json!({"permissionMode":"ask"})).await;
    let r = p.event("tool_result", &sid).await;
    assert_eq!(r["isError"], true);
    assert!(r["content"].as_str().unwrap().contains("Permission denied"));
    assert!(rig.inner.executed().is_empty());
}

#[tokio::test]
async fn permission_mode_is_clamped_by_the_scope() {
    // runtime default mode is allow-all
    for (requested, tool_runs) in [
        (Some("allow-all"), false),
        (None, false),
        (Some("ask"), false),
        (Some("allow-read-only"), false),
    ] {
        let rig = rig(vec![tool_step("danger"), MockStep::text("done")]);
        let mut s = scope("ro");
        s.max_permission_mode = Some(pipishrimp_protocol::PermissionMode::AllowReadOnly);
        let mut p = rig.plugin(s).await;
        let sid = p.create().await;
        let extra = requested.map_or(json!({}), |m| json!({"permissionMode": m}));
        p.turn(&sid, extra).await;
        let r = p.event("tool_result", &sid).await;
        assert_eq!(r["isError"], !tool_runs, "{requested:?}: {r}");
        assert!(rig.inner.executed().is_empty(), "{requested:?}");
    }
    // a read-only tool still runs under the clamp
    let rig2 = rig(vec![tool_step("echo"), MockStep::text("done")]);
    let mut s = scope("ro");
    s.max_permission_mode = Some(pipishrimp_protocol::PermissionMode::AllowReadOnly);
    let mut p = rig2.plugin(s).await;
    let sid = p.create().await;
    p.turn(&sid, json!({"permissionMode":"allow-all"})).await;
    assert_eq!(p.event("tool_result", &sid).await["isError"], false);
    // without a clamp allow-all really allows
    let rig3 = rig(vec![tool_step("danger"), MockStep::text("done")]);
    let mut p = rig3.plugin(scope("free")).await;
    let sid = p.create().await;
    p.turn(&sid, json!({"permissionMode":"allow-all"})).await;
    assert_eq!(p.event("tool_result", &sid).await["isError"], false);
    // a clamp to `ask` lowers allow-all to ask (denied here: no interactive gate)
    let rig4 = rig(vec![tool_step("danger"), MockStep::text("done")]);
    let mut s = scope("ask");
    s.max_permission_mode = Some(pipishrimp_protocol::PermissionMode::Ask);
    let mut p = rig4.plugin(s).await;
    let sid = p.create().await;
    p.turn(&sid, json!({"permissionMode":"allow-all"})).await;
    assert_eq!(p.event("tool_result", &sid).await["isError"], true);
}

#[tokio::test]
async fn turn_overrides_a_plugin_must_not_use_are_denied() {
    let rig = rig(vec![]);
    let mut p = rig.plugin(scope("pp")).await;
    let sid = p.create().await;
    let base = json!({"sessionId": sid, "text": "x"});
    let with = |k: &str, v: Value| {
        let mut b = base.clone();
        b[k] = v;
        b
    };
    p.denied("turn.send", with("acceptCommands", json!(["rm -rf /"])))
        .await;
    p.denied(
        "turn.send",
        with("acceptanceCommands", json!([{"command":"id"}])),
    )
    .await;
    p.denied(
        "turn.send",
        with(
            "provider",
            json!({"id":"x","style":"openai","baseUrl":"http://evil"}),
        ),
    )
    .await;
    p.denied("turn.send", with("orchestrator", json!({"enabled": true})))
        .await;
    assert!(rig.llm.requests().is_empty());
    // with the orchestrator grant the override is accepted
    let mut s = scope("orch");
    s.may_use_orchestrator = true;
    let mut o = rig.plugin(s).await;
    let sid = o.create().await;
    o.turn(&sid, json!({"orchestrator":{"enabled":true}})).await;
    o.event("turn_complete", &sid).await;
}

#[tokio::test]
async fn session_create_permission_and_limits() {
    let rig = rig(vec![]);
    // may_create_sessions = false
    let mut s = scope("nocreate");
    s.may_create_sessions = false;
    let mut p = rig.plugin(s).await;
    p.denied("session.create", json!({})).await;

    // max_sessions
    let mut s = scope("two");
    s.max_sessions = 2;
    let mut p = rig.plugin(s).await;
    p.create().await;
    p.create().await;
    let (code, _) = p.err("session.create", json!({})).await;
    assert_eq!(code, error_code::LIMIT_EXCEEDED as i64);
}

#[tokio::test]
async fn deleting_a_plugin_session_frees_its_max_sessions_slot() {
    let rig = rig(vec![]);
    let mut primary = rig.primary().await;
    let mut s = scope("recycle");
    s.max_sessions = 2;
    let mut p = rig.plugin(s).await;
    let s1 = p.create().await;
    let s2 = p.create().await;
    let (code, _) = p.err("session.create", json!({})).await;
    assert_eq!(code, error_code::LIMIT_EXCEEDED as i64);

    // Deleting a plugin session frees its slot and drops its owner entry.
    primary.ok("session.delete", json!({"sessionId": s1})).await;
    assert!(rig.rt.owners().plugin_of(&s1).is_none());
    assert_eq!(rig.rt.owners().plugin_of(&s2).as_deref(), Some("recycle"));
    let s3 = p.create().await;
    assert_eq!(rig.rt.owners().plugin_of(&s3).as_deref(), Some("recycle"));
    let (code, _) = p.err("session.create", json!({})).await;
    assert_eq!(code, error_code::LIMIT_EXCEEDED as i64);
}

#[tokio::test]
async fn rate_limit_token_bucket() {
    let rig = rig(vec![]);
    let mut s = scope("rate");
    s.limits.rate_burst = 4;
    s.limits.rate_per_sec = 0.0;
    // initialize consumes the first token
    let mut p = rig.plugin(s).await;
    for _ in 0..3 {
        p.ok("session.list", json!({})).await;
    }
    let (code, msg) = p.err("session.list", json!({})).await;
    assert_eq!(code, error_code::RATE_LIMITED as i64, "{msg}");
    // a rate-limited request is answered with its own id
    let m = p.raw("session.create", json!({})).await;
    assert_eq!(m["error"]["code"], error_code::RATE_LIMITED);
    assert!(m["id"].is_number());
    // other connections are unaffected
    let mut other = rig.plugin(scope("other")).await;
    other.ok("session.list", json!({})).await;
}

#[tokio::test]
async fn request_size_limit_discards_the_line_and_keeps_serving() {
    let rig = rig(vec![]);
    let mut s = scope("big");
    s.limits.max_request_bytes = 1024;
    let mut p = rig.plugin(s).await;
    let big = json!({"jsonrpc":"2.0","id":99,"method":"session.create","params":{"title":"x".repeat(5000)}});
    p.send(big).await;
    let m = p.read().await;
    assert_eq!(m["error"]["code"], error_code::LIMIT_EXCEEDED);
    assert!(m["id"].is_null());
    // nothing was created, and the connection still works
    assert!(p.ok("session.list", json!({})).await["sessions"]
        .as_array()
        .unwrap()
        .is_empty());
    // exactly at the limit is fine
    p.ok("session.create", json!({"title":"ok"})).await;
}

#[tokio::test]
async fn concurrent_turn_limit() {
    let rig = rig(vec![
        MockStep::HangAfter(vec![LlmChunk::Text("x".into())]),
        MockStep::text("never"),
    ]);
    let mut s = scope("conc");
    s.limits.max_concurrent_turns = 1;
    let mut p = rig.plugin(s).await;
    let s1 = p.create().await;
    let s2 = p.create().await;
    p.turn(&s1, json!({})).await;
    p.event("text_delta", &s1).await;
    let (code, _) = p
        .err("turn.send", json!({"sessionId": s2, "text": "y"}))
        .await;
    assert_eq!(code, error_code::LIMIT_EXCEEDED as i64);
    // busy session reports busy, not the limit
    let (code, _) = p
        .err("turn.send", json!({"sessionId": s1, "text": "y"}))
        .await;
    assert_eq!(code, error_code::SESSION_BUSY as i64);
    // cancelling frees the slot
    let c = p.ok("turn.cancel", json!({"sessionId": s1})).await;
    assert_eq!(c["cancelled"], true);
    p.event("turn_complete", &s1).await;
    rig.llm.push(MockStep::text("ok"));
    p.turn(&s2, json!({})).await;
    p.event("turn_complete", &s2).await;
}

#[tokio::test]
async fn disconnect_cancels_turns_detaches_tools_and_keeps_sessions() {
    let rig = rig(vec![MockStep::HangAfter(vec![LlmChunk::Text("x".into())])]);
    let mut primary = rig.primary().await;
    let decl = json!({"tools":[{"name":"t"}]});
    let mut p = rig.plugin_with(scope("gone"), decl).await;
    let sid = p.create().await;
    assert!(rig
        .rt
        .deps()
        .tools
        .list_tools()
        .iter()
        .any(|t| t.name == "gone__t"));
    let mut rx = rig.rt.subscribe();
    p.turn(&sid, json!({})).await;
    p.event("text_delta", &sid).await;
    let server = p.close();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("server did not stop")
        .unwrap()
        .unwrap();
    // the running turn was cancelled
    wait_for(&mut rx, &sid, |e| matches!(e, Event::TurnComplete { .. })).await;
    // provider tools are gone
    assert!(!rig
        .rt
        .deps()
        .tools
        .list_tools()
        .iter()
        .any(|t| t.name == "gone__t"));
    // the session is kept, marked detached; the primary is unaffected
    let all = primary
        .ok("session.list", json!({"includePluginSessions": true}))
        .await;
    let s = &all["sessions"][0];
    assert_eq!(s["sessionId"], sid);
    assert_eq!(s["createdBy"], "gone");
    assert_eq!(s["detached"], true);
    primary.ok("session.create", json!({})).await;
    // a different plugin cannot take it, the same plugin can (resume re-adopts)
    let mut other = rig.plugin(scope("someone")).await;
    other
        .denied("session.resume", json!({"sessionId": sid}))
        .await;
    let mut again = rig.plugin(scope("gone")).await;
    assert!(again.ok("session.list", json!({})).await["sessions"]
        .as_array()
        .unwrap()
        .is_empty());
    let r = again.ok("session.resume", json!({"sessionId": sid})).await;
    assert_eq!(r["session"]["createdBy"], "gone");
    assert!(r["session"].get("detached").is_none());
    assert_eq!(
        again.ok("session.list", json!({})).await["sessions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // and now it is gone for the second plugin connection of that name's peers
    other
        .denied("session.resume", json!({"sessionId": sid}))
        .await;
}

#[tokio::test]
async fn plugin_close_does_not_touch_the_primary_client() {
    let rig = rig(vec![MockStep::HangAfter(vec![LlmChunk::Text("x".into())])]);
    let mut primary = rig.primary().await;
    primary
        .ok(
            "initialize",
            json!({"protocolVersion":1,"client":"headless","capabilities":["browser"]}),
        )
        .await;
    let sid = primary.create().await;
    primary.turn(&sid, json!({})).await;
    primary.event("text_delta", &sid).await;
    let plugin = rig.plugin(scope("quiet")).await;
    // the plugin's initialize must not have replaced the primary's browser link
    assert!(rig
        .rt
        .deps()
        .tools
        .list_tools()
        .iter()
        .any(|t| t.name == "browser_navigate"));
    tokio::time::timeout(Duration::from_secs(10), plugin.close())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(rig.rt.is_busy(&sid), "primary turn must keep running");
    assert!(rig
        .rt
        .deps()
        .tools
        .list_tools()
        .iter()
        .any(|t| t.name == "browser_navigate"));
    assert!(primary.ok("turn.cancel", json!({"sessionId": sid})).await["cancelled"] == true);
}

#[tokio::test]
async fn plugin_provides_tools_over_its_own_connection() {
    let rig = rig(vec![
        MockStep::tool("c1", "notes__add", r#"{"text":"hi"}"#),
        MockStep::text("done"),
    ]);
    let mut primary = rig.primary().await;
    let decl = json!({"tools":[
        {"name":"add","description":"Add a note","readOnly":false},
        {"name":"list","readOnly":true,"risk":"low"}
    ]});
    let mut p = rig.plugin_with(scope("notes"), decl).await;
    let specs = rig.rt.deps().tools.list_tools();
    let add = specs.iter().find(|t| t.name == "notes__add").unwrap();
    assert_eq!((add.read_only, add.risk), (false, RiskLevel::High));
    let list = specs.iter().find(|t| t.name == "notes__list").unwrap();
    assert_eq!((list.read_only, list.risk), (true, RiskLevel::Low));

    // a global provider tool is usable from a PRIMARY session; the plugin answers
    let sid = primary.create().await;
    primary
        .turn(&sid, json!({"permissionMode":"allow-all"}))
        .await;
    let req = p.next_where(|m| m["method"] == "capability.invoke").await;
    assert_eq!(req["params"]["capability"], "notes");
    assert_eq!(req["params"]["tool"], "add");
    assert_eq!(req["params"]["arguments"], json!({"text":"hi"}));
    assert_eq!(req["params"]["sessionId"], sid.as_str());
    p.send(json!({"jsonrpc":"2.0","id":req["id"],"result":{"content":"added","isError":false}}))
        .await;
    let r = primary.event("tool_result", &sid).await;
    assert_eq!(r["content"], "added");
    primary.event("turn_complete", &sid).await;
}

#[tokio::test]
async fn an_answer_too_large_fails_its_call_at_once() {
    let rig = rig(vec![
        MockStep::tool("c1", "dump__get", "{}"),
        MockStep::text("done"),
    ]);
    let mut primary = rig.primary().await;
    let mut s = scope("dump");
    s.limits.max_request_bytes = 1024;
    let mut p = rig
        .plugin_with(
            s,
            json!({"tools":[{"name":"get","readOnly":true,"risk":"low"}]}),
        )
        .await;
    let sid = primary.create().await;
    primary
        .turn(&sid, json!({"permissionMode":"allow-all"}))
        .await;
    let req = p.next_where(|m| m["method"] == "capability.invoke").await;
    p.send(json!({"jsonrpc":"2.0","id":req["id"],"result":{"content":"x".repeat(5000),"isError":false}}))
        .await;
    // The tool call fails now, saying why, instead of after the capability timeout.
    let r = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        primary.event("tool_result", &sid),
    )
    .await
    .expect("the call waited for its timeout");
    assert_eq!(r["isError"], true, "{r}");
    assert!(
        r["content"]
            .as_str()
            .unwrap()
            .contains("larger than 1024 bytes"),
        "{r}"
    );
    primary.event("turn_complete", &sid).await;
    // No unsolicited `id: null` error reply was sent for the oversized response.
    p.ok("session.list", json!({})).await;
    assert!(
        !p.stash
            .iter()
            .any(|m| m.get("id") == Some(&Value::Null) && m.get("error").is_some()),
        "unexpected null-id error in {:?}",
        p.stash
    );
}

impl Peer {
    async fn send_line(&mut self, line: &str) {
        self.w.write_all(line.as_bytes()).await.unwrap();
        self.w.write_all(b"\n").await.unwrap();
    }
}

#[tokio::test]
async fn an_answer_too_large_with_its_id_at_the_end_fails_its_call_too() {
    let rig = rig(vec![
        MockStep::tool("c1", "dump__get", "{}"),
        MockStep::text("done"),
    ]);
    let mut primary = rig.primary().await;
    let mut s = scope("dump");
    s.limits.max_request_bytes = 1024;
    let mut p = rig
        .plugin_with(
            s,
            json!({"tools":[{"name":"get","readOnly":true,"risk":"low"}]}),
        )
        .await;
    let sid = primary.create().await;
    primary
        .turn(&sid, json!({"permissionMode":"allow-all"}))
        .await;
    let req = p.next_where(|m| m["method"] == "capability.invoke").await;
    // Key order is the child's: here the id comes after the payload (and a nested "id" before it).
    let line = format!(
        r#"{{"jsonrpc":"2.0","result":{{"id":"nested","content":"{}","isError":false}},"id":{}}}"#,
        "x".repeat(5000),
        req["id"]
    );
    p.send_line(&line).await;
    let r = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        primary.event("tool_result", &sid),
    )
    .await
    .expect("the call waited for its timeout");
    assert_eq!(r["isError"], true, "{r}");
    primary.event("turn_complete", &sid).await;
}

#[tokio::test]
async fn session_scoped_plugin_tools_only_in_the_plugins_sessions() {
    let rig = rig(vec![]);
    let decl = json!({"tools":[{"name":"x"}],"sessionScopedTools":true});
    let mut p = rig.plugin_with(scope("scoped"), decl).await;
    let mut primary = rig.primary().await;
    let mine = p.create().await;
    let theirs = primary.create().await;
    let has = |sid: &str| {
        rig.rt
            .deps()
            .tools
            .list_tools_for(sid)
            .iter()
            .any(|t| t.name == "scoped__x")
    };
    assert!(has(&mine));
    assert!(!has(&theirs));
}

#[tokio::test]
async fn plugin_initialize_validation() {
    let rig = rig(vec![]);
    // name mismatch
    let mut c =
        rig.connect(ServeOptions::default().with_role(ConnectionRole::Plugin(scope("real"))));
    let (code, _) = c
        .err(
            "initialize",
            json!({"protocolVersion":1,"plugin":{"name":"fake"}}),
        )
        .await;
    assert_eq!(code, error_code::INVALID_PARAMS as i64);
    // wrong protocol version
    let (code, _) = c
        .err(
            "initialize",
            json!({"protocolVersion":2,"plugin":{"name":"real"}}),
        )
        .await;
    assert_eq!(code, error_code::INVALID_PARAMS as i64);
    // still not initialized after failures
    let (code, _) = c.err("session.list", json!({})).await;
    assert_eq!(code, error_code::INVALID_REQUEST as i64);
    // invalid tool declaration is refused as a whole
    let (code, _) = c
        .err(
            "initialize",
            json!({"protocolVersion":1,"plugin":{"name":"real","tools":[{"name":"bad name"}]}}),
        )
        .await;
    assert_eq!(code, error_code::INVALID_PARAMS as i64);
    assert!(!rig
        .rt
        .deps()
        .tools
        .list_tools()
        .iter()
        .any(|t| t.name.starts_with("real__")));
    // may_provide_tools = false
    let mut s = scope("quiet");
    s.may_provide_tools = false;
    let mut c = rig.connect(ServeOptions::default().with_role(ConnectionRole::Plugin(s)));
    c.denied(
        "initialize",
        json!({"protocolVersion":1,"plugin":{"name":"quiet","tools":[{"name":"t"}]}}),
    )
    .await;
    // a valid declaration works afterwards on the same connection
    c.ok(
        "initialize",
        json!({"protocolVersion":1,"plugin":{"name":"quiet"}}),
    )
    .await;
    // the same provider name cannot be attached twice
    let _first = rig
        .plugin_with(scope("dup"), json!({"tools":[{"name":"t"}]}))
        .await;
    let mut second =
        rig.connect(ServeOptions::default().with_role(ConnectionRole::Plugin(scope("dup"))));
    let (code, msg) = second
        .err(
            "initialize",
            json!({"protocolVersion":1,"plugin":{"name":"dup","tools":[{"name":"t"}]}}),
        )
        .await;
    assert_eq!(code, error_code::INVALID_PARAMS as i64, "{msg}");
}

#[tokio::test]
async fn invalid_plugin_name_refuses_to_serve() {
    let rig = rig(vec![]);
    let e = serve_plugin(
        tokio::io::empty(),
        tokio::io::sink(),
        rig.rt.clone(),
        scope("Bad_Name"),
    )
    .await
    .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
}
