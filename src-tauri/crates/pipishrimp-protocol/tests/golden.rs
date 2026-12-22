//! Golden JSON for every wire message. If one of these fails the protocol
//! contract changed: bump `PROTOCOL_VERSION` or fix the regression, and update
//! docs/design/core-protocol.md.

use pipishrimp_protocol::*;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};

/// Serialises to exactly `expected` and parses back to an equal value.
fn pin<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(v: T, expected: Value) {
    assert_eq!(serde_json::to_value(&v).unwrap(), expected);
    let back: T = serde_json::from_value(expected).unwrap();
    assert_eq!(back, v);
}

fn call() -> ToolCall {
    ToolCall {
        id: "c1".into(),
        name: "bash".into(),
        arguments: "{\"cmd\":\"ls\"}".into(),
        extra_content: None,
    }
}

fn env(event: Event) -> EventEnvelope {
    EventEnvelope {
        session_id: "s1".into(),
        turn_id: Some("t1".into()),
        seq: 3,
        event,
    }
}

#[test]
fn event_text_delta() {
    pin(
        env(Event::TextDelta {
            content: "hi".into(),
        }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"text_delta","content":"hi"}),
    );
}

#[test]
fn event_reasoning_delta() {
    pin(
        env(Event::ReasoningDelta {
            content: "hm".into(),
        }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"reasoning_delta","content":"hm"}),
    );
}

#[test]
fn event_tool_call() {
    pin(
        env(Event::ToolCall { tool: call() }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"tool_call",
               "tool":{"id":"c1","name":"bash","arguments":"{\"cmd\":\"ls\"}"}}),
    );
}

#[test]
fn event_tool_result() {
    pin(
        env(Event::ToolResult {
            id: "c1".into(),
            content: "ok".into(),
            is_error: true,
            images: vec![],
        }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"tool_result",
               "id":"c1","content":"ok","isError":true}),
    );
    pin(
        env(Event::ToolResult {
            id: "c1".into(),
            content: "[image attached]".into(),
            is_error: false,
            images: vec![ToolImage {
                mime_type: "image/png".into(),
                data: "iVBORw0KGgo=".into(),
            }],
        }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"tool_result",
               "id":"c1","content":"[image attached]","isError":false,
               "images":[{"mimeType":"image/png","data":"iVBORw0KGgo="}]}),
    );
}

#[test]
fn event_tools_cancelled() {
    pin(
        env(Event::ToolsCancelled {
            tools: vec![ToolRef {
                id: "c1".into(),
                name: "bash".into(),
            }],
            reason: CancelReason::UserCancel,
        }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"tools_cancelled",
               "tools":[{"id":"c1","name":"bash"}],"reason":"user_cancel"}),
    );
}

#[test]
fn event_status_update() {
    pin(
        env(Event::StatusUpdate {
            message: "working".into(),
        }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"status_update","message":"working"}),
    );
}

#[test]
fn event_permission_request() {
    pin(
        env(Event::PermissionRequest {
            request_id: "p1".into(),
            tool: call(),
            risk: RiskLevel::High,
            suggested_scope: Some("bash".into()),
        }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"permission_request",
               "requestId":"p1","tool":{"id":"c1","name":"bash","arguments":"{\"cmd\":\"ls\"}"},
               "risk":"high","suggestedScope":"bash"}),
    );
}

#[test]
fn event_completion_update() {
    pin(
        env(Event::CompletionUpdate {
            state: CompletionState::Rejected,
            detail: Some("tests failed".into()),
        }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"completion_update",
               "state":"rejected","detail":"tests failed"}),
    );
}

#[test]
fn event_turn_complete() {
    pin(
        env(Event::TurnComplete {
            token_usage: Some(TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                model: Some("m".into()),
                ..Default::default()
            }),
        }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"turn_complete",
               "tokenUsage":{"inputTokens":10,"outputTokens":5,"model":"m"}}),
    );
}

#[test]
fn event_error() {
    pin(
        env(Event::Error {
            error: "boom".into(),
            token_usage: None,
        }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"error","error":"boom"}),
    );
}

#[test]
fn event_without_turn_id_serialises_null() {
    let e = EventEnvelope {
        session_id: "s1".into(),
        turn_id: None,
        seq: 1,
        event: Event::StatusUpdate {
            message: "x".into(),
        },
    };
    pin(
        e,
        json!({"sessionId":"s1","turnId":null,"seq":1,"type":"status_update","message":"x"}),
    );
}

#[test]
fn no_snake_case_field_leaks_in_any_event() {
    let events = vec![
        Event::ToolResult {
            id: "i".into(),
            content: "c".into(),
            is_error: false,
            images: vec![],
        },
        Event::PermissionRequest {
            request_id: "p".into(),
            tool: call(),
            risk: RiskLevel::Low,
            suggested_scope: None,
        },
        Event::TurnComplete {
            token_usage: Some(TokenUsage::default()),
        },
    ];
    for e in events {
        let s = serde_json::to_string(&e).unwrap();
        for bad in [
            "is_error",
            "request_id",
            "suggested_scope",
            "token_usage",
            "input_tokens",
        ] {
            assert!(!s.contains(bad), "{bad} leaked in {s}");
        }
    }
}

// ------------------------------------------------------------ requests/results

#[test]
fn initialize() {
    pin(
        InitializeParams {
            protocol_version: 1,
            min_protocol_version: None,
            client: ClientKind::Headless,
            capabilities: vec!["permission.prompt".into()],
        },
        json!({"protocolVersion":1,"client":"headless","capabilities":["permission.prompt"]}),
    );
    pin(
        InitializeParams {
            protocol_version: 3,
            min_protocol_version: Some(1),
            client: ClientKind::Desktop,
            capabilities: vec![],
        },
        json!({"protocolVersion":3,"minProtocolVersion":1,"client":"desktop","capabilities":[]}),
    );
    // the result type only derives (De)Serialize without PartialEq
    let r = InitializeResult {
        protocol_version: 1,
        min_protocol_version: None,
        max_protocol_version: None,
        schema_version: None,
        core_version: "0.1".into(),
        tools: vec!["bash".into()],
    };
    assert_eq!(
        serde_json::to_value(&r).unwrap(),
        json!({"protocolVersion":1,"coreVersion":"0.1","tools":["bash"]})
    );
    let r = InitializeResult {
        min_protocol_version: Some(1),
        max_protocol_version: Some(1),
        schema_version: Some(8),
        ..r
    };
    assert_eq!(
        serde_json::to_value(&r).unwrap(),
        json!({"protocolVersion":1,"minProtocolVersion":1,"maxProtocolVersion":1,"schemaVersion":8,"coreVersion":"0.1","tools":["bash"]})
    );
}

#[test]
fn protocol_negotiation() {
    use pipishrimp_protocol::negotiate_protocol;
    assert_eq!(negotiate_protocol(1, 1), Ok(1));
    assert_eq!(negotiate_protocol(1, 3), Ok(1));
    let e = negotiate_protocol(2, 3).unwrap_err();
    assert!(
        e.contains("protocol 1..1") && e.contains("needs 2..3"),
        "{e}"
    );
    assert!(negotiate_protocol(0, 0).is_err());
    assert!(negotiate_protocol(3, 2).is_err());
}

#[test]
fn models_list() {
    pin(
        ModelsListParams {
            provider_id: Some("anthropic".into()),
        },
        json!({"providerId":"anthropic"}),
    );
    pin(
        ModelsListResult {
            models: vec!["m1".into()],
            provider: "anthropic".into(),
        },
        json!({"models":["m1"],"provider":"anthropic"}),
    );
}

fn summary() -> SessionSummary {
    SessionSummary {
        session_id: "s1".into(),
        title: Some("t".into()),
        created_at: 1,
        updated_at: 2,
        project_folder: Some("/p".into()),
        model: None,
        created_by: None,
        detached: false,
    }
}

#[test]
fn plugin_connection_types() {
    // session summary tags (additive, omitted when unset)
    let mut s = summary();
    s.created_by = Some("notes".into());
    s.detached = true;
    let mut j = summary_json();
    j["createdBy"] = json!("notes");
    j["detached"] = json!(true);
    pin(s, j);

    pin(
        PluginInitializeParams {
            protocol_version: 1,
            client: None,
            capabilities: vec![],
            plugin: Some(PluginDeclaration {
                name: "notes".into(),
                version: Some("1.0.0".into()),
                tools: vec![ProviderToolSpec {
                    name: "add".into(),
                    description: "Add a note".into(),
                    input_schema: json!({"type":"object"}),
                    read_only: Some(false),
                    risk: Some(RiskLevel::Medium),
                }],
                session_scoped_tools: true,
            }),
        },
        json!({"protocolVersion":1,"client":null,"capabilities":[],"plugin":{
            "name":"notes","version":"1.0.0","sessionScopedTools":true,
            "tools":[{"name":"add","description":"Add a note","inputSchema":{"type":"object"},
                      "readOnly":false,"risk":"medium"}]}}),
    );
    // minimal declaration: defaults apply
    let d: PluginDeclaration =
        serde_json::from_value(json!({"name":"n","tools":[{"name":"t"}]})).unwrap();
    assert!(!d.session_scoped_tools);
    assert_eq!(d.tools[0].read_only, None);
    assert_eq!(d.tools[0].risk, None);
    assert_eq!(d.tools[0].input_schema, json!({"type":"object"}));

    pin(
        SessionListParams {
            include_plugin_sessions: true,
        },
        json!({"includePluginSessions":true}),
    );
    let d: SessionListParams = serde_json::from_value(json!({})).unwrap();
    assert!(!d.include_plugin_sessions);

    // error codes are stable wire values
    assert_eq!(error_code::SCOPE_DENIED, -32004);
    assert_eq!(error_code::LIMIT_EXCEEDED, -32005);
    assert_eq!(error_code::RATE_LIMITED, -32006);
    assert!(method_all::ALL.contains(&"session.create"));
}

fn summary_json() -> Value {
    json!({"sessionId":"s1","title":"t","createdAt":1,"updatedAt":2,"projectFolder":"/p","model":null})
}

#[test]
fn sessions() {
    pin(summary(), summary_json());
    pin(
        SessionCreateResult {
            session_id: "s1".into(),
            session: summary(),
        },
        json!({"sessionId":"s1","session":summary_json()}),
    );
    pin(
        SessionResumeResult {
            session_id: "s1".into(),
            session: summary(),
            message_count: 4,
            last_seq: 9,
            recent: vec![],
        },
        json!({"sessionId":"s1","session":summary_json(),"messageCount":4,"lastSeq":9}),
    );
    pin(
        SessionResumeResult {
            session_id: "s1".into(),
            session: summary(),
            message_count: 2,
            last_seq: 0,
            recent: vec![
                RecentMessage {
                    role: "user".into(),
                    text: "hi".into(),
                },
                RecentMessage {
                    role: "assistant".into(),
                    text: "hello".into(),
                },
            ],
        },
        json!({"sessionId":"s1","session":summary_json(),"messageCount":2,"lastSeq":0,
               "recent":[{"role":"user","text":"hi"},{"role":"assistant","text":"hello"}]}),
    );
    pin(
        SessionRenameParams {
            session_id: "s1".into(),
            title: "new title".into(),
        },
        json!({"sessionId":"s1","title":"new title"}),
    );
    pin(
        SessionDeleteResult { deleted: true },
        json!({"deleted":true}),
    );
    pin(
        SessionListResult {
            sessions: vec![summary()],
        },
        json!({"sessions":[summary_json()]}),
    );
    pin(
        SessionRef {
            session_id: "s1".into(),
        }
        .session_id,
        json!("s1"),
    );
}

#[test]
fn turn_send_effort_override() {
    let mut p = TurnSendParams {
        session_id: "s1".into(),
        text: "go".into(),
        model: None,
        execution_mode: None,
        permission_mode: None,
        accept_commands: vec![],
        max_repair_turns: None,
        overrides: TurnOverrides::default(),
        images: vec![],
    };
    // Unset: the key is absent from the wire (TurnOverrides is flattened into the params).
    let unset = serde_json::to_value(&p).unwrap();
    assert!(unset.get("effort").is_none(), "{unset}");

    p.overrides.effort = Some("medium".into());
    let wire = serde_json::to_value(&p).unwrap();
    assert_eq!(wire["effort"], json!("medium"), "{wire}");
    let back: TurnSendParams = serde_json::from_value(wire).unwrap();
    assert_eq!(back.overrides.effort.as_deref(), Some("medium"));
    assert_eq!(back, p);
}

#[test]
fn turn_messages() {
    let p = TurnSendParams {
        session_id: "s1".into(),
        text: "go".into(),
        model: None,
        execution_mode: None,
        permission_mode: Some(PermissionMode::AllowReadOnly),
        accept_commands: vec!["cargo test".into()],
        max_repair_turns: None,
        overrides: TurnOverrides::default(),
        images: vec![],
    };
    assert_eq!(
        serde_json::to_value(&p).unwrap(),
        json!({"sessionId":"s1","text":"go","model":null,"executionMode":null,
               "permissionMode":"allow-read-only","acceptCommands":["cargo test"]})
    );
    assert_eq!(
        serde_json::to_value(TurnSendResult {
            turn_id: "t1".into()
        })
        .unwrap(),
        json!({"turnId":"t1"})
    );
    assert_eq!(
        serde_json::to_value(TurnCancelParams {
            session_id: "s1".into(),
            turn_id: None
        })
        .unwrap(),
        json!({"sessionId":"s1","turnId":null})
    );
    pin(
        TurnCancelResult { cancelled: true },
        json!({"cancelled":true}),
    );
}

#[test]
fn turn_overrides_roundtrip_and_stay_off_the_wire_when_unset() {
    let p: TurnSendParams = serde_json::from_value(json!({
        "sessionId":"s1","text":"go","maxRepairTurns":2,
        "systemPrompt":"be a reviewer","allowedTools":[],"maxToolRounds":3,
        "requireDeliveryReport":true,
        "acceptanceCommands":[{"command":"cargo test","timeoutMs":60000},{"command":"ls"}],
        "provider":{"id":"openai","style":"openai","baseUrl":"http://x/v1","model":"m","apiKey":"sk-agent"}
    }))
    .unwrap();
    assert_eq!(p.max_repair_turns, Some(2));
    assert_eq!(p.overrides.system_prompt.as_deref(), Some("be a reviewer"));
    assert_eq!(p.overrides.allowed_tools, Some(vec![]));
    assert_eq!(p.overrides.max_tool_rounds, Some(3));
    assert_eq!(p.overrides.require_delivery_report, Some(true));
    assert_eq!(p.overrides.acceptance_commands.len(), 2);
    assert_eq!(p.overrides.acceptance_commands[0].timeout_ms, Some(60000));
    assert_eq!(p.overrides.acceptance_commands[1].timeout_ms, None);
    assert!(!format!("{p:?}").contains("sk-agent"));
    let back: TurnSendParams = serde_json::from_value(serde_json::to_value(&p).unwrap()).unwrap();
    assert_eq!(back, p);

    // allowedTools: absent and [] are different
    let none: TurnSendParams = serde_json::from_value(json!({"sessionId":"s","text":"x"})).unwrap();
    assert_eq!(none.overrides.allowed_tools, None);
    let v = serde_json::to_value(&none).unwrap();
    for k in [
        "systemPrompt",
        "allowedTools",
        "maxToolRounds",
        "requireDeliveryReport",
        "acceptanceCommands",
        "provider",
        "maxRepairTurns",
    ] {
        assert!(v.get(k).is_none(), "{k} must be omitted when unset");
    }
    let empty = TurnOverrides {
        allowed_tools: Some(vec![]),
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(&empty).unwrap(),
        json!({"allowedTools":[]})
    );

    // run.start shares the overrides
    let r: RunStartParams = serde_json::from_value(json!({
        "text":"x","maxRepairTurns":1,"allowedTools":["read_file"],"systemPrompt":"sp"
    }))
    .unwrap();
    assert_eq!(r.max_repair_turns, Some(1));
    assert_eq!(
        r.overrides.allowed_tools,
        Some(vec!["read_file".to_string()])
    );
}

#[test]
fn permission_modes_and_decisions() {
    for (m, s) in [
        (PermissionMode::Ask, "ask"),
        (PermissionMode::Deny, "deny"),
        (PermissionMode::AllowReadOnly, "allow-read-only"),
        (PermissionMode::AllowAll, "allow-all"),
    ] {
        pin(m, json!(s));
    }
    pin(
        PermissionRespondParams {
            request_id: "p1".into(),
            decision: PermissionDecision::AllowSession,
        },
        json!({"requestId":"p1","decision":"allow_session"}),
    );
}

#[test]
fn events_replay_and_lagged() {
    pin(
        EventsReplayParams {
            session_id: "s1".into(),
            after_seq: 5,
        },
        json!({"sessionId":"s1","afterSeq":5}),
    );
    // afterSeq is optional
    let p: EventsReplayParams = serde_json::from_value(json!({"sessionId":"s1"})).unwrap();
    assert_eq!(p.after_seq, 0);
    pin(
        EventsReplayResult {
            events: vec![env(Event::StatusUpdate {
                message: "x".into(),
            })],
            truncated: false,
        },
        json!({"events":[{"sessionId":"s1","turnId":"t1","seq":3,"type":"status_update","message":"x"}],
               "truncated":false}),
    );
    pin(EventsLaggedParams { skipped: 12 }, json!({"skipped":12}));
    assert_eq!(method::EVENTS_REPLAY, "events.replay");
    assert_eq!(method::EVENTS_LAGGED, "events.lagged");
}

#[test]
fn config_messages() {
    pin(
        ConfigGetParams {
            key: "provider".into(),
        },
        json!({"key":"provider"}),
    );
    pin(
        ConfigGetResult {
            key: "provider".into(),
            value: Value::Null,
        },
        json!({"key":"provider","value":null}),
    );
    pin(
        ConfigSetParams {
            key: "k".into(),
            value: json!(1),
        },
        json!({"key":"k","value":1}),
    );
    pin(ConfigSetResult { key: "k".into() }, json!({"key":"k"}));
    pin(
        ProviderConfig {
            id: "anthropic".into(),
            style: "anthropic".into(),
            base_url: Some("https://x".into()),
            model: Some("m".into()),
            api_key: Some("sk-secret".into()),
        },
        json!({"id":"anthropic","style":"anthropic","baseUrl":"https://x","model":"m","apiKey":"sk-secret"}),
    );
}

#[test]
fn provider_config_never_debug_prints_key() {
    let p = ProviderConfig {
        id: "a".into(),
        style: "openai".into(),
        base_url: None,
        model: None,
        api_key: Some("sk-secret".into()),
    };
    assert!(!format!("{p:?}").contains("sk-secret"));
    assert!(!format!("{:#?}", p).contains("sk-secret"));
    assert_eq!(p.redacted().api_key.as_deref(), Some(REDACTED));
    let s = ConfigSetParams {
        key: "provider".into(),
        value: json!({"apiKey":"sk-secret"}),
    };
    assert!(!format!("{s:?}").contains("sk-secret"));
}

#[test]
fn run_messages() {
    let p: RunStartParams = serde_json::from_value(json!({
        "text":"fix","acceptCommands":["cargo test"],"maxRepairTurns":2,
        "permissionMode":"allow-read-only","projectFolder":"/p"
    }))
    .unwrap();
    assert_eq!(p.max_repair_turns, Some(2));
    assert_eq!(p.permission_mode, Some(PermissionMode::AllowReadOnly));
    let minimal: RunStartParams = serde_json::from_value(json!({"text":"x"})).unwrap();
    assert!(minimal.accept_commands.is_empty());

    for (st, s) in [
        (RunState::Accepted, "accepted"),
        (RunState::Rejected, "rejected"),
        (RunState::Complete, "complete"),
        (RunState::Error, "error"),
    ] {
        pin(st, json!(s));
    }
    pin(
        RunResult {
            session_id: "s".into(),
            turn_id: "t".into(),
            state: RunState::Rejected,
            detail: Some("why".into()),
        },
        json!({"sessionId":"s","turnId":"t","state":"rejected","detail":"why"}),
    );
}

#[test]
fn jsonrpc_envelopes() {
    let n = Notification {
        jsonrpc: "2.0".into(),
        method: method::EVENT.into(),
        params: json!({}),
    };
    assert_eq!(
        serde_json::to_value(&n).unwrap(),
        json!({"jsonrpc":"2.0","method":"event","params":{}})
    );
    let r = Response {
        jsonrpc: "2.0".into(),
        id: RequestId::Num(1),
        result: None,
        error: Some(RpcError {
            code: error_code::METHOD_NOT_FOUND,
            message: "m".into(),
            data: None,
        }),
    };
    assert_eq!(
        serde_json::to_value(&r).unwrap(),
        json!({"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"m"}})
    );
}

#[test]
fn capability_messages() {
    pin(
        CapabilityInvokeParams {
            capability: capability::BROWSER.into(),
            tool: "browser_navigate".into(),
            arguments: json!({"url":"https://example.com"}),
            session_id: "s1".into(),
            turn_id: "t1".into(),
            request_id: "cap-1".into(),
        },
        json!({"capability":"browser","tool":"browser_navigate","arguments":{"url":"https://example.com"},
               "sessionId":"s1","turnId":"t1","requestId":"cap-1"}),
    );
    pin(
        CapabilityInvokeResult {
            content: "navigated".into(),
            is_error: false,
        },
        json!({"content":"navigated","isError":false}),
    );
    // `isError` defaults to false when a client omits it.
    let r: CapabilityInvokeResult = serde_json::from_value(json!({"content":"x"})).unwrap();
    assert!(!r.is_error);
    pin(
        CapabilityCancelParams {
            request_id: "cap-1".into(),
            session_id: "s1".into(),
            turn_id: "t1".into(),
        },
        json!({"requestId":"cap-1","sessionId":"s1","turnId":"t1"}),
    );
    assert_eq!(method::CAPABILITY_INVOKE, "capability.invoke");
    assert_eq!(method::CAPABILITY_CANCEL, "capability.cancel");
    assert_eq!(error_code::CAPABILITY_UNAVAILABLE, -32003);
}

#[test]
fn path_rewrites_and_tool_gate_messages() {
    let o: TurnOverrides = serde_json::from_value(json!({
        "pathRewrites":[{"from":"/exp","to":"/iter/code","except":["/iter","/exp/runs"]},{"from":"/a","to":"/b"}],
        "toolGate": true
    }))
    .unwrap();
    assert_eq!(o.path_rewrites.len(), 2);
    assert_eq!(
        o.path_rewrites[0].except,
        vec!["/iter".to_string(), "/exp/runs".to_string()]
    );
    assert!(o.path_rewrites[1].except.is_empty());
    assert_eq!(o.tool_gate, Some(true));
    // Unset: both stay off the wire (older cores keep working).
    assert_eq!(
        serde_json::to_value(TurnOverrides::default()).unwrap(),
        json!({})
    );
    pin(
        PathRewrite {
            from: "/a".into(),
            to: "/b".into(),
            except: vec![],
        },
        json!({"from":"/a","to":"/b"}),
    );
    pin(
        ToolGateParams {
            session_id: "s1".into(),
            turn_id: "t1".into(),
            tool_call_id: "c1".into(),
            tool: "write_file".into(),
            arguments: json!({"path":"/b/x"}),
            request_id: "gate-1".into(),
        },
        json!({"sessionId":"s1","turnId":"t1","toolCallId":"c1","tool":"write_file","arguments":{"path":"/b/x"},"requestId":"gate-1"}),
    );
    pin(
        ToolGateResult {
            allow: true,
            ..Default::default()
        },
        json!({"allow":true}),
    );
    pin(
        ToolGateResult {
            allow: false,
            reason: Some("r".into()),
            cause: Some("c".into()),
            arguments: None,
        },
        json!({"allow":false,"reason":"r","cause":"c"}),
    );
    let r: ToolGateResult =
        serde_json::from_value(json!({"allow":true,"arguments":{"k":1}})).unwrap();
    assert_eq!(r.arguments, Some(json!({"k":1})));
    assert_eq!(method::TOOL_GATE, "tool.gate");
    assert_eq!(capability::TOOL_GATE, "tool_gate");
    assert_eq!(PROTOCOL_VERSION, 1);
}

#[test]
fn event_agent_started() {
    pin(
        env(Event::AgentStarted {
            agent_id: "a1".into(),
            parent_session_id: "s1".into(),
            agent_session_id: "s1-a1".into(),
            role: AgentRole::Explore,
            model: "claude-haiku-5-5".into(),
            task: "find the auth entry points".into(),
            profile: None,
        }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"agent_started","agentId":"a1",
               "parentSessionId":"s1","agentSessionId":"s1-a1","role":"explore",
               "model":"claude-haiku-5-5","task":"find the auth entry points"}),
    );
}

#[test]
fn event_compaction() {
    pin(
        env(Event::Compaction {
            before_tokens: 9000,
            after_tokens: 2500,
            summarized_messages: 14,
        }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"compaction",
               "beforeTokens":9000,"afterTokens":2500,"summarizedMessages":14}),
    );
}

#[test]
fn event_agent_activity() {
    pin(
        env(Event::AgentActivity {
            agent_id: "a1".into(),
            kind: AgentActivityKind::Tool,
            summary: "grep_files auth".into(),
        }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"agent_activity","agentId":"a1",
               "kind":"tool","summary":"grep_files auth"}),
    );
}

#[test]
fn event_agent_finished() {
    pin(
        env(Event::AgentFinished {
            agent_id: "a1".into(),
            status: AgentStatus::Done,
            summary: "3 entry points".into(),
            usage: Some(TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                model: Some("m".into()),
                ..Default::default()
            }),
            cost_usd: Some(0.0012),
            elapsed_ms: 4200,
        }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"agent_finished","agentId":"a1",
               "status":"done","summary":"3 entry points",
               "usage":{"inputTokens":10,"outputTokens":5,"model":"m"},
               "costUsd":0.0012,"elapsedMs":4200}),
    );
}

#[test]
fn event_cost_update() {
    pin(
        env(Event::CostUpdate {
            orchestrator_usd: 0.5,
            workers_usd: 0.05,
            saved_estimate_usd: Some(0.4),
        }),
        json!({"sessionId":"s1","turnId":"t1","seq":3,"type":"cost_update",
               "orchestratorUsd":0.5,"workersUsd":0.05,"savedEstimateUsd":0.4}),
    );
}

#[test]
fn orchestrator_config_defaults_and_roundtrip() {
    let c: OrchestratorConfig = serde_json::from_value(json!({"enabled":true})).unwrap();
    assert_eq!(c.max_concurrent, 4);
    assert_eq!(c.worker_max_tool_rounds, 25);
    assert_eq!(c.worker_timeout_secs, 600);
    assert!(c.auto_continue);
    pin(
        OrchestratorConfig {
            enabled: true,
            orchestrator_model: Some("claude-opus-5-5".into()),
            worker_models: [("explore".to_string(), "claude-haiku-5-5".to_string())].into(),
            default_worker_model: Some("claude-sonnet-5-5".into()),
            max_concurrent: 3,
            worker_max_tool_rounds: 10,
            worker_timeout_secs: 120,
            auto_continue: false,
            worker_profiles: Default::default(),
        },
        json!({"enabled":true,"orchestratorModel":"claude-opus-5-5",
               "workerModels":{"explore":"claude-haiku-5-5"},
               "defaultWorkerModel":"claude-sonnet-5-5","maxConcurrent":3,
               "workerMaxToolRounds":10,"workerTimeoutSecs":120,"autoContinue":false}),
    );
}

#[test]
fn agent_summary_roundtrip() {
    pin(
        AgentSummary {
            agent_id: "a1".into(),
            parent_session_id: "s1".into(),
            session_id: "s1-a1".into(),
            role: AgentRole::Code,
            model: "m".into(),
            task: "t".into(),
            profile: None,
            status: AgentStatus::Running,
            elapsed_ms: 10,
            usage: None,
            cost_usd: None,
            last_activity: Some("edit_file a.rs".into()),
            summary: None,
        },
        json!({"agentId":"a1","parentSessionId":"s1","sessionId":"s1-a1","role":"code","model":"m",
               "task":"t","status":"running","elapsedMs":10,"usage":null,"costUsd":null,
               "lastActivity":"edit_file a.rs","summary":null}),
    );
}

#[test]
fn session_compact_messages() {
    assert_eq!(method::SESSION_COMPACT, "session.compact");
    assert_eq!(method::SESSION_RENAME, "session.rename");
    assert_eq!(method::SESSION_DELETE, "session.delete");
    pin(
        SessionCompactParams {
            session_id: "s1".into(),
            instructions: None,
            model: None,
        },
        json!({"sessionId":"s1"}),
    );
    pin(
        SessionCompactParams {
            session_id: "s1".into(),
            instructions: Some("keep API notes".into()),
            model: None,
        },
        json!({"sessionId":"s1","instructions":"keep API notes"}),
    );
    pin(
        SessionCompactParams {
            session_id: "s1".into(),
            instructions: None,
            model: Some("m2".into()),
        },
        json!({"sessionId":"s1","model":"m2"}),
    );
    pin(
        SessionDeleteParams {
            session_id: "s1".into(),
            only_if_empty: false,
        },
        json!({"sessionId":"s1"}),
    );
    pin(
        SessionDeleteParams {
            session_id: "s1".into(),
            only_if_empty: true,
        },
        json!({"sessionId":"s1","onlyIfEmpty":true}),
    );
    pin(
        SessionCompactResult {
            compacted: true,
            before_tokens: 9000,
            after_tokens: 2500,
            summarized_messages: 14,
            reason: None,
        },
        json!({"compacted":true,"beforeTokens":9000,"afterTokens":2500,"summarizedMessages":14}),
    );
    pin(
        SessionCompactResult {
            compacted: false,
            before_tokens: 10,
            after_tokens: 10,
            summarized_messages: 0,
            reason: Some("nothing to compact".into()),
        },
        json!({"compacted":false,"beforeTokens":10,"afterTokens":10,"summarizedMessages":0,"reason":"nothing to compact"}),
    );
    let o: TurnOverrides = serde_json::from_value(json!({"contextWindow": 32000})).unwrap();
    assert_eq!(o.context_window, Some(32000));
}

#[test]
fn system_prompt_suffix_wire_and_validation() {
    let o: TurnOverrides = serde_json::from_value(json!({"systemPromptSuffix": "S"})).unwrap();
    assert_eq!(o.system_prompt_suffix.as_deref(), Some("S"));
    assert_eq!(
        serde_json::to_value(&o).unwrap(),
        json!({"systemPromptSuffix": "S"})
    );
    assert!(o.validate().is_ok() && TurnOverrides::default().validate().is_ok());
    let with = |s: String| TurnOverrides {
        system_prompt_suffix: Some(s),
        ..Default::default()
    };
    assert!(with("é".repeat(16_000)).validate().is_ok());
    assert!(with("x".repeat(16_001)).validate().is_err());
    assert!(with("a\0b".into()).validate().is_err());
}

#[test]
fn unattended_is_omitted_unless_set() {
    assert_eq!(
        serde_json::to_value(TurnOverrides::default()).unwrap(),
        json!({})
    );
    let o: TurnOverrides = serde_json::from_value(json!({"unattended": true})).unwrap();
    assert!(o.unattended);
    assert_eq!(
        serde_json::to_value(&o).unwrap(),
        json!({"unattended": true})
    );
}

#[test]
fn orchestrator_config_validation_and_config_key() {
    assert_eq!(CONFIG_KEY_ORCHESTRATOR, "orchestrator");
    assert!(OrchestratorConfig::default().validate().is_ok());
    let check = |f: fn(&mut OrchestratorConfig)| {
        let mut c = OrchestratorConfig {
            enabled: true,
            ..Default::default()
        };
        f(&mut c);
        c.validate()
    };
    assert!(check(|c| c.max_concurrent = 1).is_ok());
    assert!(check(|c| c.max_concurrent = 16).is_ok());
    assert!(check(|c| c.max_concurrent = 0)
        .unwrap_err()
        .contains("maxConcurrent"));
    assert!(check(|c| c.max_concurrent = 17).is_err());
    assert!(check(|c| c.worker_max_tool_rounds = 0)
        .unwrap_err()
        .contains("workerMaxToolRounds"));
    assert!(check(|c| c.worker_max_tool_rounds = 201).is_err());
    assert!(check(|c| c.worker_timeout_secs = 0)
        .unwrap_err()
        .contains("workerTimeoutSecs"));
    assert!(check(|c| {
        c.worker_models.insert("explore".into(), "m".into());
    })
    .is_ok());
    assert!(check(|c| {
        c.worker_models.insert("wizard".into(), "m".into());
    })
    .unwrap_err()
    .contains("wizard"));
}

#[test]
fn worker_profile_validation_boundaries() {
    let with = |name: &str, p: WorkerProfile| {
        let mut c = OrchestratorConfig {
            enabled: true,
            ..Default::default()
        };
        c.worker_profiles.insert(name.into(), p);
        c.validate()
    };
    let plain = || WorkerProfile {
        role: AgentRole::Code,
        model: None,
        prompt: None,
        agent: None,
    };
    for ok in ["a", "tester", "run-ner_2", &"a".repeat(24)] {
        assert!(with(ok, plain()).is_ok(), "{ok}");
    }
    for bad in [
        "",
        "A",
        "1a",
        "-a",
        "a b",
        "a.b",
        "explore",
        "general",
        &"a".repeat(25),
    ] {
        assert!(with(bad, plain()).is_err(), "{bad:?}");
    }
    let m = |s: &str| WorkerProfile {
        model: Some(s.into()),
        ..plain()
    };
    assert!(with("t", m(&"m".repeat(128))).is_ok());
    assert!(with("t", m(&"m".repeat(129))).is_err());
    assert!(with("t", m("a b")).is_err() && with("t", m("a\tb")).is_err());
    assert!(with("t", m("")).is_err());
    let p = |s: &str| WorkerProfile {
        prompt: Some(s.into()),
        ..plain()
    };
    assert!(with("t", p(&"é".repeat(2000))).is_ok());
    assert!(with("t", p(&"é".repeat(2001))).is_err());
    assert!(with("t", p("a\0b")).is_err());
    // old configs without the field still parse and serialise without it
    let c: OrchestratorConfig = serde_json::from_value(json!({"enabled":true})).unwrap();
    assert!(c.worker_profiles.is_empty());
    assert!(serde_json::to_value(&c)
        .unwrap()
        .get("workerProfiles")
        .is_none());
}

#[test]
fn a_profile_of_any_role_can_name_an_external_agent() {
    let with = |role: AgentRole, agent: &str| {
        let mut c = OrchestratorConfig::default();
        c.worker_profiles.insert(
            "ext".into(),
            WorkerProfile {
                role,
                model: None,
                prompt: None,
                agent: Some(agent.into()),
            },
        );
        c.validate()
    };
    assert!(with(AgentRole::Code, "claude").is_ok());
    assert!(with(AgentRole::General, "cursor-agent").is_ok());
    assert!(with(AgentRole::Explore, "claude").is_ok());
    assert!(with(AgentRole::Review, "claude").is_ok());
    assert!(with(AgentRole::Code, "").is_err());
    assert!(with(AgentRole::Code, "Claude").is_err());
    assert!(with(AgentRole::Code, "a b").is_err());
    // the field is absent from the JSON when unset, so older clients see nothing new
    let plain = WorkerProfile {
        role: AgentRole::Code,
        model: None,
        prompt: None,
        agent: None,
    };
    assert!(!serde_json::to_string(&plain).unwrap().contains("agent"));
}

#[test]
fn agent_models_are_valid_for_every_worker_but_not_the_main_agent() {
    let with = |f: &dyn Fn(&mut OrchestratorConfig)| {
        let mut c = OrchestratorConfig::default();
        f(&mut c);
        c.validate()
    };
    assert!(with(&|c| {
        c.worker_models.insert("code".into(), "agent:claude".into());
        c.worker_models.insert("general".into(), "agent:agy".into());
    })
    .is_ok());
    assert!(with(&|c| {
        c.worker_models
            .insert("explore".into(), "agent:claude".into());
    })
    .is_ok());
    assert!(with(&|c| {
        c.worker_models
            .insert("review".into(), "agent:claude".into());
    })
    .is_ok());
    assert!(with(&|c| c.default_worker_model = Some("agent:claude".into())).is_ok());
    assert!(with(&|c| c.orchestrator_model = Some("agent:claude".into())).is_err());
    assert!(with(&|c| {
        c.worker_profiles.insert(
            "p".into(),
            WorkerProfile {
                role: AgentRole::Code,
                model: Some("agent:claude".into()),
                prompt: None,
                agent: None,
            },
        );
    })
    .is_err());
}
