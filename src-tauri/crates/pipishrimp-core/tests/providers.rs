//! Several simultaneous capability providers (plugins) next to the browser
//! capability: namespacing, validation, clamping, routing, cancel, disconnect.
//! Providers are fake clients wired through plain channels, no timing.

mod common;

use common::collect_turn;
use pipishrimp_core::mock::{call as mock_call, MemoryStore, MockLlm, MockStep, MockTools};
use pipishrimp_core::*;
use pipishrimp_protocol::{
    Event, EventEnvelope, PermissionMode, ProviderToolSpec, RiskLevel, SessionCreateParams,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

fn runtime_with(
    steps: Vec<MockStep>,
    gate: Arc<dyn PermissionGate>,
    timeout: Duration,
) -> (SessionRuntime, Arc<MockLlm>) {
    let inner = Arc::new(
        MockTools::new()
            .tool("echo", true, RiskLevel::Low, |_| ToolOutput::ok("pong"))
            .tool("foo__bar", true, RiskLevel::Low, |_| {
                ToolOutput::ok("builtin")
            }),
    );
    let tools = Arc::new(ClientCapabilityToolExecutor::new(inner).with_timeout(timeout));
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
    (rt, llm)
}

fn runtime(steps: Vec<MockStep>) -> SessionRuntime {
    runtime_with(steps, Arc::new(PolicyGate), Duration::from_secs(30)).0
}

fn spec(name: &str) -> ProviderToolSpec {
    ProviderToolSpec {
        name: name.into(),
        description: format!("tool {name}"),
        input_schema: json!({"type":"object"}),
        read_only: None,
        risk: None,
    }
}

/// A fake provider endpoint: the core's requests arrive on `rx`.
struct Fake {
    link: Arc<ClientLink>,
    rx: mpsc::UnboundedReceiver<String>,
}

type Seen = Arc<Mutex<Vec<Value>>>;

impl Fake {
    fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            link: ClientLink::new(tx),
            rx,
        }
    }

    async fn next(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(10), self.rx.recv())
            .await
            .expect("timed out waiting for a core message")
            .expect("link dropped");
        serde_json::from_str(&line).unwrap()
    }

    fn reply(link: &ClientLink, req: &Value, result: Value) {
        link.handle_response(&json!({"jsonrpc":"2.0","id":req["id"],"result":result}));
    }

    /// Answer every `capability.invoke` with `f(request)`; records them.
    fn auto(mut self, f: impl Fn(&Value) -> Value + Send + 'static) -> (Arc<ClientLink>, Seen) {
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let (link, s2) = (self.link.clone(), seen.clone());
        tokio::spawn(async move {
            while let Some(line) = self.rx.recv().await {
                let v: Value = serde_json::from_str(&line).unwrap();
                if v["method"] == "capability.invoke" {
                    s2.lock().unwrap().push(v.clone());
                    Fake::reply(&self.link, &v, f(&v));
                }
            }
        });
        (link, seen)
    }
}

fn echo_back(v: &Value) -> Value {
    json!({
        "content": format!("{}:{}", v["params"]["capability"].as_str().unwrap(), v["params"]["tool"].as_str().unwrap()),
        "isError": false
    })
}

async fn session(rt: &SessionRuntime) -> String {
    rt.create_session(SessionCreateParams::default())
        .await
        .unwrap()
        .id
}

fn mode(m: PermissionMode) -> TurnOptions {
    TurnOptions {
        permission_mode: Some(m),
        ..Default::default()
    }
}

async fn run(rt: &SessionRuntime, sid: &str, m: PermissionMode) -> Vec<EventEnvelope> {
    let mut rx = rt.subscribe();
    rt.send_turn(sid, "go", mode(m)).await.unwrap();
    collect_turn(&mut rx, sid).await
}

fn results(events: &[EventEnvelope]) -> Vec<(String, bool)> {
    events
        .iter()
        .filter_map(|e| match &e.event {
            Event::ToolResult {
                content, is_error, ..
            } => Some((content.clone(), *is_error)),
            _ => None,
        })
        .collect()
}

fn names(rt: &SessionRuntime, sid: &str) -> Vec<String> {
    rt.deps()
        .tools
        .list_tools_for(sid)
        .into_iter()
        .map(|t| t.name)
        .collect()
}

// ------------------------------------------------------------ tests

#[tokio::test]
async fn two_providers_and_browser_coexist_and_route_by_namespace() {
    let rt = runtime(vec![
        MockStep::Chunks(vec![
            LlmChunk::ToolCall(mock_call("c1", "alpha__add", r#"{"n":1}"#)),
            LlmChunk::ToolCall(mock_call("c2", "beta__add", "{}")),
            LlmChunk::ToolCall(mock_call(
                "c3",
                "browser_navigate",
                r#"{"url":"https://x"}"#,
            )),
        ]),
        MockStep::text("done"),
    ]);
    // browser capability on the primary link
    let browser = Fake::new();
    browser.link.set_capabilities(["browser".to_string()]);
    let (blink, bseen) = browser.auto(echo_back);
    rt.deps().tools.attach_client(Some(blink));
    // two providers
    let (alink, aseen) = Fake::new().auto(echo_back);
    let (blink2, bseen2) = Fake::new().auto(echo_back);
    let _a = rt.attach_provider("alpha", alink, &[spec("add")]).unwrap();
    let _b = rt
        .attach_provider("beta", blink2, &[spec("add"), spec("sub")])
        .unwrap();
    let sid = session(&rt).await;
    let listed = names(&rt, &sid);
    for n in [
        "echo",
        "alpha__add",
        "beta__add",
        "beta__sub",
        "browser_navigate",
    ] {
        assert!(listed.contains(&n.to_string()), "{n} in {listed:?}");
    }
    let ev = run(&rt, &sid, PermissionMode::AllowAll).await;
    let mut r = results(&ev);
    r.sort();
    assert_eq!(
        r,
        vec![
            ("alpha:add".into(), false),
            ("beta:add".into(), false),
            ("browser:browser_navigate".into(), false)
        ]
    );
    // each endpoint saw only its own call, with the un-namespaced tool name
    let one = |s: &Seen| {
        let g = s.lock().unwrap();
        assert_eq!(g.len(), 1);
        g[0]["params"].clone()
    };
    assert_eq!(one(&aseen)["tool"], "add");
    assert_eq!(one(&aseen)["arguments"], json!({"n":1}));
    assert_eq!(one(&aseen)["sessionId"], sid.as_str());
    assert_eq!(one(&bseen2)["capability"], "beta");
    assert_eq!(one(&bseen)["tool"], "browser_navigate");
}

#[tokio::test]
async fn validation_namespacing_and_collisions() {
    let rt = runtime(vec![]);
    let l = || Fake::new().link;
    // a built-in "foo__bar" blocks provider foo / tool bar
    let e = rt.attach_provider("foo", l(), &[spec("bar")]).unwrap_err();
    assert!(e.to_string().contains("shadow"), "{e}");
    // another tool of the same provider is fine
    let _h = rt.attach_provider("foo", l(), &[spec("baz")]).unwrap();
    // duplicate provider name
    assert!(matches!(
        rt.attach_provider("foo", l(), &[]),
        Err(ProviderError::Duplicate(_))
    ));
    // provider names
    for bad in ["", "Foo", "a_b", "-a", "browser", "mcp", &"x".repeat(33)] {
        assert!(
            matches!(
                rt.attach_provider(bad, l(), &[]),
                Err(ProviderError::InvalidName(_))
            ),
            "{bad}"
        );
    }
    // tool names and size caps
    let tool_err = |s: ProviderToolSpec| {
        matches!(
            rt.attach_provider("t", l(), &[s]),
            Err(ProviderError::InvalidTool(_))
        )
    };
    assert!(tool_err(spec("")));
    assert!(tool_err(spec("a b")));
    assert!(tool_err(spec("../x")));
    assert!(tool_err(spec(&"n".repeat(70))));
    let mut s = spec("ok");
    s.description = "d".repeat(2049);
    assert!(tool_err(s));
    let mut s = spec("ok");
    s.input_schema = json!("string");
    assert!(tool_err(s));
    let mut s = spec("ok");
    s.input_schema = json!({"type":"object","description":"x".repeat(20_000)});
    assert!(tool_err(s));
    // duplicates and counts
    assert!(matches!(
        rt.attach_provider("t", l(), &[spec("a"), spec("a")]),
        Err(ProviderError::InvalidTool(_))
    ));
    let many: Vec<_> = (0..65).map(|i| spec(&format!("t{i}"))).collect();
    assert!(matches!(
        rt.attach_provider("t", l(), &many),
        Err(ProviderError::InvalidTool(_))
    ));
    // scoped without owner
    assert!(matches!(
        rt.attach_provider_with(
            "t",
            l(),
            &[],
            ProviderOptions {
                session_scoped: true,
                owner: None
            }
        ),
        Err(ProviderError::InvalidName(_))
    ));
    // tools only exist under their provider's namespace
    let (a, _) = Fake::new().auto(echo_back);
    let _a = rt.attach_provider("aa", a, &[spec("x")]).unwrap();
    let sid = session(&rt).await;
    assert!(names(&rt, &sid).contains(&"aa__x".to_string()));
    assert!(!names(&rt, &sid).contains(&"x".to_string()));
}

#[tokio::test]
async fn unsupported_without_capability_executor() {
    let rt = SessionRuntime::new(
        RuntimeDeps {
            llm: Arc::new(MockLlm::new(vec![])),
            tools: Arc::new(MockTools::new()),
            store: Arc::new(MemoryStore::new()),
            permissions: Arc::new(PolicyGate),
        },
        RuntimeConfig::default(),
    );
    assert_eq!(
        rt.attach_provider("p", Fake::new().link, &[]).unwrap_err(),
        ProviderError::Unsupported
    );
}

#[tokio::test]
async fn risk_and_read_only_are_clamped_like_mcp_tools() {
    let rt = runtime(vec![]);
    let mk = |name: &str, ro: Option<bool>, risk: Option<RiskLevel>| ProviderToolSpec {
        read_only: ro,
        risk,
        ..spec(name)
    };
    let _h = rt
        .attach_provider(
            "p",
            Fake::new().link,
            &[
                mk("unspec", None, None),
                mk("low_not_ro", None, Some(RiskLevel::Low)),
                mk("low_ro_false", Some(false), Some(RiskLevel::Low)),
                mk("med", None, Some(RiskLevel::Medium)),
                mk("high", None, Some(RiskLevel::High)),
                mk("ro_unspec", Some(true), None),
                mk("ro_low", Some(true), Some(RiskLevel::Low)),
                mk("ro_high", Some(true), Some(RiskLevel::High)),
            ],
        )
        .unwrap();
    let sid = session(&rt).await;
    let specs = rt.deps().tools.list_tools_for(&sid);
    let get = |n: &str| {
        let s = specs.iter().find(|s| s.name == format!("p__{n}")).unwrap();
        (s.read_only, s.risk)
    };
    use RiskLevel::*;
    assert_eq!(get("unspec"), (false, High));
    assert_eq!(get("low_not_ro"), (false, Medium));
    assert_eq!(get("low_ro_false"), (false, Medium));
    assert_eq!(get("med"), (false, Medium));
    assert_eq!(get("high"), (false, High));
    assert_eq!(get("ro_unspec"), (true, Medium));
    assert_eq!(get("ro_low"), (true, Low));
    assert_eq!(get("ro_high"), (true, High));
}

#[tokio::test]
async fn provider_tools_go_through_the_permission_gate() {
    let rt = runtime(vec![
        MockStep::Chunks(vec![
            LlmChunk::ToolCall(mock_call("c1", "p__mutate", "{}")),
            LlmChunk::ToolCall(mock_call("c2", "p__read", "{}")),
        ]),
        MockStep::text("done"),
    ]);
    let (link, seen) = Fake::new().auto(echo_back);
    let _h = rt
        .attach_provider(
            "p",
            link,
            &[
                spec("mutate"),
                ProviderToolSpec {
                    read_only: Some(true),
                    ..spec("read")
                },
            ],
        )
        .unwrap();
    let sid = session(&rt).await;
    let ev = run(&rt, &sid, PermissionMode::AllowReadOnly).await;
    let r = results(&ev);
    assert!(r[0].1 && r[0].0.contains("Permission denied"), "{r:?}");
    assert_eq!(r[1], ("p:read".into(), false));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "denied call must never reach the provider");
    assert_eq!(seen[0]["params"]["tool"], "read");
}

#[tokio::test]
async fn cancel_tells_the_provider_and_ends_the_call() {
    let rt = runtime(vec![
        MockStep::tool("c1", "p__slow", "{}"),
        MockStep::text("done"),
    ]);
    let mut fake = Fake::new();
    let _h = rt
        .attach_provider("p", fake.link.clone(), &[spec("slow")])
        .unwrap();
    let sid = session(&rt).await;
    let mut rx = rt.subscribe();
    rt.send_turn(&sid, "go", mode(PermissionMode::AllowAll))
        .await
        .unwrap();
    let invoke = fake.next().await;
    assert_eq!(invoke["method"], "capability.invoke");
    assert!(rt.cancel_turn(&sid, None));
    let cancel = fake.next().await;
    assert_eq!(cancel["method"], "capability.cancel");
    assert_eq!(cancel["params"]["requestId"], invoke["params"]["requestId"]);
    let ev = collect_turn(&mut rx, &sid).await;
    assert!(matches!(
        ev.last().unwrap().event,
        Event::TurnComplete { .. }
    ));
    // a late answer is ignored
    Fake::reply(
        &fake.link,
        &invoke,
        json!({"content":"late","isError":false}),
    );
}

#[tokio::test]
async fn provider_disconnect_mid_call_is_a_clear_error() {
    let rt = runtime(vec![
        MockStep::tool("c1", "p__slow", "{}"),
        MockStep::text("done"),
    ]);
    let mut fake = Fake::new();
    let link = fake.link.clone();
    let _h = rt
        .attach_provider("p", link.clone(), &[spec("slow")])
        .unwrap();
    let sid = session(&rt).await;
    let mut rx = rt.subscribe();
    rt.send_turn(&sid, "go", mode(PermissionMode::AllowAll))
        .await
        .unwrap();
    fake.next().await;
    link.close();
    let ev = collect_turn(&mut rx, &sid).await;
    let r = results(&ev);
    assert!(r[0].1);
    assert!(
        r[0].0.contains("disconnected") && r[0].0.contains("p__slow"),
        "{r:?}"
    );
    // a closed provider disappears from the listing and frees its name
    assert!(!names(&rt, &sid).contains(&"p__slow".to_string()));
    let _again = rt
        .attach_provider("p", Fake::new().link, &[spec("slow")])
        .unwrap();
}

#[tokio::test]
async fn unanswered_call_times_out_with_a_clear_error() {
    let (rt, _) = runtime_with(
        vec![
            MockStep::tool("c1", "p__slow", "{}"),
            MockStep::text("done"),
        ],
        Arc::new(PolicyGate),
        Duration::from_millis(50),
    );
    let mut fake = Fake::new();
    let _h = rt
        .attach_provider("p", fake.link.clone(), &[spec("slow")])
        .unwrap();
    let sid = session(&rt).await;
    let ev = run(&rt, &sid, PermissionMode::AllowAll).await;
    let r = results(&ev);
    assert!(r[0].1 && r[0].0.contains("did not answer"), "{r:?}");
    assert_eq!(fake.next().await["method"], "capability.invoke");
    assert_eq!(fake.next().await["method"], "capability.cancel");
}

#[tokio::test]
async fn detach_on_drop_removes_tools_and_fails_new_calls() {
    let rt = runtime(vec![
        MockStep::tool("c1", "p__x", "{}"),
        MockStep::text("done"),
    ]);
    let (link, seen) = Fake::new().auto(echo_back);
    let h = rt.attach_provider("p", link, &[spec("x")]).unwrap();
    assert_eq!(h.name(), "p");
    let sid = session(&rt).await;
    assert!(names(&rt, &sid).contains(&"p__x".to_string()));
    drop(h);
    assert!(!names(&rt, &sid).contains(&"p__x".to_string()));
    // the model still asks for it: it is not routed to the provider
    let ev = run(&rt, &sid, PermissionMode::AllowAll).await;
    assert!(results(&ev)[0].1);
    assert!(seen.lock().unwrap().is_empty());
    // the name is free again; explicit detach works too
    let (l2, _) = Fake::new().auto(echo_back);
    let h2 = rt.attach_provider("p", l2, &[spec("x")]).unwrap();
    assert!(names(&rt, &sid).contains(&"p__x".to_string()));
    h2.detach();
    assert!(!names(&rt, &sid).contains(&"p__x".to_string()));
}

#[tokio::test]
async fn provider_results_are_capped_at_64_kib() {
    let rt = runtime(vec![
        MockStep::tool("c1", "p__big", "{}"),
        MockStep::text("done"),
    ]);
    let (link, _) = Fake::new().auto(|_| json!({"content":"é".repeat(100_000),"isError":false}));
    let _h = rt.attach_provider("p", link, &[spec("big")]).unwrap();
    let sid = session(&rt).await;
    let ev = run(&rt, &sid, PermissionMode::AllowAll).await;
    let (content, is_err) = results(&ev).remove(0);
    assert!(!is_err);
    assert!(content.len() < 64 * 1024 + 200, "{}", content.len());
    assert!(content.contains("truncated"));
}

#[tokio::test]
async fn bad_arguments_are_model_visible_errors() {
    let rt = runtime(vec![
        MockStep::tool("c1", "p__x", "[1]"),
        MockStep::text("done"),
    ]);
    let (link, seen) = Fake::new().auto(echo_back);
    let _h = rt.attach_provider("p", link, &[spec("x")]).unwrap();
    let sid = session(&rt).await;
    let ev = run(&rt, &sid, PermissionMode::AllowAll).await;
    let r = results(&ev);
    assert!(r[0].1 && r[0].0.contains("JSON object"), "{r:?}");
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn session_scoped_provider_is_visible_only_in_its_owners_sessions() {
    let (rt, llm) = runtime_with(
        vec![
            MockStep::tool("c1", "scoped__x", "{}"),
            MockStep::text("done"),
        ],
        Arc::new(PolicyGate),
        Duration::from_secs(30),
    );
    let (sl, sseen) = Fake::new().auto(echo_back);
    let (gl, _) = Fake::new().auto(echo_back);
    let _s = rt
        .attach_provider_with(
            "scoped",
            sl,
            &[spec("x")],
            ProviderOptions {
                session_scoped: true,
                owner: Some("plug".into()),
            },
        )
        .unwrap();
    let _g = rt.attach_provider("global", gl, &[spec("y")]).unwrap();
    let mine = rt
        .create_session_for_plugin(SessionCreateParams::default(), "plug", 1, 8)
        .await
        .unwrap()
        .id;
    let other_plugin = rt
        .create_session_for_plugin(SessionCreateParams::default(), "other", 2, 8)
        .await
        .unwrap()
        .id;
    let primary = session(&rt).await;
    assert!(names(&rt, &mine).contains(&"scoped__x".to_string()));
    assert!(names(&rt, &mine).contains(&"global__y".to_string()));
    for s in [&other_plugin, &primary] {
        assert!(!names(&rt, s).contains(&"scoped__x".to_string()));
        assert!(names(&rt, s).contains(&"global__y".to_string()));
    }
    // list_tools (no session) shows global providers only
    let flat: Vec<_> = rt
        .deps()
        .tools
        .list_tools()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert!(flat.contains(&"global__y".to_string()) && !flat.contains(&"scoped__x".to_string()));
    // a hallucinated call from a foreign session is refused and never forwarded
    let ev = run(&rt, &primary, PermissionMode::AllowAll).await;
    assert!(results(&ev)[0].1);
    assert!(sseen.lock().unwrap().is_empty());
    // the owner's session reaches it
    llm.push(MockStep::tool("c2", "scoped__x", "{}"));
    llm.push(MockStep::text("done"));
    let ev = run(&rt, &mine, PermissionMode::AllowAll).await;
    assert_eq!(results(&ev)[0], ("scoped:x".into(), false));
    assert_eq!(sseen.lock().unwrap().len(), 1);
}
