//! Orchestrator wire samples: the real Rust values must serialise to exactly the lines of the
//! "Wire samples (golden)" block in docs/design/core-protocol.md, which the desktop tests read too.

use pipishrimp_protocol::*;
use serde_json::{json, Value};
use std::collections::HashMap;

fn samples() -> HashMap<String, Value> {
    let doc = include_str!("../../../../docs/design/core-protocol.md");
    let block = doc
        .split("```jsonl\n")
        .nth(1)
        .and_then(|b| b.split("```").next())
        .expect("jsonl sample block");
    block
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let (label, json) = l.split_once(" | ").expect("label | json");
            (
                label.to_string(),
                serde_json::from_str(json).expect("valid json"),
            )
        })
        .collect()
}

/// Serialises to the documented sample exactly and parses back to an equal value.
fn pin<T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug>(
    docs: &HashMap<String, Value>,
    label: &str,
    v: T,
) {
    let want = docs
        .get(label)
        .unwrap_or_else(|| panic!("missing sample {label}"));
    assert_eq!(&serde_json::to_value(&v).unwrap(), want, "{label}");
    let back: T = serde_json::from_value(want.clone()).unwrap();
    assert_eq!(back, v, "{label}");
}

fn env(seq: u64, turn: Option<&str>, event: Event) -> EventEnvelope {
    EventEnvelope {
        session_id: "s1".into(),
        turn_id: turn.map(Into::into),
        seq,
        event,
    }
}

fn usage(i: u64, o: u64, model: Option<&str>, cache: u64) -> TokenUsage {
    TokenUsage {
        input_tokens: i,
        output_tokens: o,
        model: model.map(Into::into),
        cache_read_tokens: cache,
        cache_write_tokens: 0,
        cache_write_1h_tokens: 0,
        context_tokens: 0,
        context_window: 0,
    }
}

fn finished(
    seq: u64,
    id: &str,
    status: AgentStatus,
    summary: &str,
    usage: Option<TokenUsage>,
    cost_usd: Option<f64>,
    elapsed_ms: u64,
) -> EventEnvelope {
    env(
        seq,
        None,
        Event::AgentFinished {
            agent_id: id.into(),
            status,
            summary: summary.into(),
            usage,
            cost_usd,
            elapsed_ms,
        },
    )
}

#[test]
fn orchestrator_events_match_documented_samples() {
    let d = samples();
    pin(
        &d,
        "agent_started",
        env(
            1,
            Some("t1"),
            Event::AgentStarted {
                agent_id: "a1".into(),
                parent_session_id: "s1".into(),
                agent_session_id: "s1-a1".into(),
                role: AgentRole::Explore,
                model: "claude-haiku-5-5".into(),
                task: "find the auth entry points".into(),
                profile: None,
            },
        ),
    );
    pin(
        &d,
        "agent_started_profile",
        env(
            11,
            Some("t1"),
            Event::AgentStarted {
                agent_id: "a5".into(),
                parent_session_id: "s1".into(),
                agent_session_id: "s1-a5".into(),
                role: AgentRole::Code,
                model: "claude-sonnet-5-5".into(),
                task: "write tests for auth".into(),
                profile: Some("tester".into()),
            },
        ),
    );
    for (seq, label, kind, text) in [
        (
            2,
            "agent_activity_text",
            AgentActivityKind::Text,
            "reading the router",
        ),
        (
            3,
            "agent_activity_tool",
            AgentActivityKind::Tool,
            "grep_files auth",
        ),
        (
            4,
            "agent_activity_status",
            AgentActivityKind::Status,
            "queued",
        ),
    ] {
        let e = Event::AgentActivity {
            agent_id: "a1".into(),
            kind,
            summary: text.into(),
        };
        pin(&d, label, env(seq, None, e));
    }
    pin(
        &d,
        "agent_finished_done",
        finished(
            5,
            "a1",
            AgentStatus::Done,
            "3 entry points",
            Some(usage(2000, 500, Some("claude-haiku-5-5"), 1500)),
            Some(0.0045),
            8200,
        ),
    );
    pin(
        &d,
        "agent_finished_failed",
        finished(6, "a2", AgentStatus::Failed, "model error", None, None, 300),
    );
    pin(
        &d,
        "agent_finished_cancelled",
        finished(
            7,
            "a3",
            AgentStatus::Cancelled,
            "cancelled",
            Some(usage(10, 0, None, 0)),
            Some(0.0),
            50,
        ),
    );
    pin(
        &d,
        "agent_finished_timed_out",
        finished(
            8,
            "a4",
            AgentStatus::TimedOut,
            "timed out after 600s",
            Some(usage(900, 40, Some("unpriced-model"), 0)),
            None,
            600_000,
        ),
    );
    pin(
        &d,
        "cost_update_saved",
        env(
            9,
            None,
            Event::CostUpdate {
                orchestrator_usd: 0.04,
                workers_usd: 0.0045,
                saved_estimate_usd: Some(0.0405),
            },
        ),
    );
    pin(
        &d,
        "cost_update_unknown",
        env(
            10,
            None,
            Event::CostUpdate {
                orchestrator_usd: 0.04,
                workers_usd: 0.0,
                saved_estimate_usd: None,
            },
        ),
    );
}

#[test]
fn agent_list_turn_send_and_usage_match_documented_samples() {
    let d = samples();
    let summary = |id: &str,
                   role,
                   status,
                   elapsed_ms,
                   usage,
                   cost_usd,
                   last: Option<&str>,
                   summary: Option<&str>| {
        AgentSummary {
            agent_id: id.into(),
            parent_session_id: "s1".into(),
            session_id: format!("s1-{id}"),
            role,
            model: "m".into(),
            task: if id == "a1" { "t" } else { "t2" }.into(),
            profile: None,
            status,
            elapsed_ms,
            usage,
            cost_usd,
            last_activity: last.map(Into::into),
            summary: summary.map(Into::into),
        }
    };
    pin(
        &d,
        "agent_list_result",
        AgentListResult {
            agents: vec![
                summary(
                    "a1",
                    AgentRole::Code,
                    AgentStatus::Running,
                    10,
                    None,
                    None,
                    Some("edit_file a.rs"),
                    None,
                ),
                summary(
                    "a2",
                    AgentRole::Review,
                    AgentStatus::TimedOut,
                    600_000,
                    Some(usage(9, 1, Some("m"), 0)),
                    Some(0.01),
                    None,
                    Some("timed out"),
                ),
            ],
        },
    );
    let orchestrator = OrchestratorConfig {
        enabled: true,
        orchestrator_model: Some("claude-opus-5-5".into()),
        worker_models: [
            ("explore".to_string(), "claude-haiku-5-5".to_string()),
            ("code".to_string(), "claude-sonnet-5-5".to_string()),
        ]
        .into(),
        default_worker_model: Some("claude-sonnet-5-5".into()),
        max_concurrent: 3,
        worker_max_tool_rounds: 10,
        worker_timeout_secs: 120,
        auto_continue: false,
        worker_profiles: Default::default(),
    };
    pin(
        &d,
        "agent_list_profile",
        AgentListResult {
            agents: vec![AgentSummary {
                agent_id: "a5".into(),
                parent_session_id: "s1".into(),
                session_id: "s1-a5".into(),
                role: AgentRole::Code,
                model: "m".into(),
                task: "t".into(),
                profile: Some("tester".into()),
                status: AgentStatus::Running,
                elapsed_ms: 10,
                usage: None,
                cost_usd: None,
                last_activity: None,
                summary: None,
            }],
        },
    );
    pin(
        &d,
        "orchestrator_config_profiles",
        OrchestratorConfig {
            enabled: true,
            worker_profiles: [
                (
                    "tester".to_string(),
                    WorkerProfile {
                        role: AgentRole::Code,
                        model: Some("claude-sonnet-5-5".into()),
                        prompt: Some("Write and run unit tests.".into()),
                        agent: None,
                    },
                ),
                (
                    "runner".to_string(),
                    WorkerProfile {
                        role: AgentRole::Review,
                        model: None,
                        prompt: None,
                        agent: None,
                    },
                ),
            ]
            .into(),
            ..Default::default()
        },
    );
    pin(
        &d,
        "turn_send_orchestrator",
        TurnSendParams {
            session_id: "s1".into(),
            text: "go".into(),
            model: None,
            execution_mode: None,
            permission_mode: None,
            accept_commands: vec![],
            max_repair_turns: None,
            overrides: TurnOverrides {
                orchestrator: Some(orchestrator),
                ..Default::default()
            },
            images: vec![],
        },
    );
    pin(
        &d,
        "turn_send_system_prompt_suffix",
        TurnSendParams {
            session_id: "s1".into(),
            text: "hi".into(),
            model: None,
            execution_mode: None,
            permission_mode: None,
            accept_commands: vec![],
            max_repair_turns: None,
            overrides: TurnOverrides {
                system_prompt_suffix: Some("## Persona\nBe brief.".into()),
                ..Default::default()
            },
            images: vec![],
        },
    );
    pin(&d, "token_usage_plain", usage(10, 5, Some("m"), 0));
    pin(&d, "token_usage_cached", usage(10, 5, Some("m"), 8));
    pin(
        &d,
        "token_usage_cache_write",
        TokenUsage {
            cache_write_tokens: 2,
            ..usage(10, 5, Some("m"), 8)
        },
    );
    pin(
        &d,
        "initialize_params_range",
        InitializeParams {
            protocol_version: 3,
            min_protocol_version: Some(1),
            client: ClientKind::Desktop,
            capabilities: vec!["browser".into()],
        },
    );
    // the result type has no PartialEq: compare the serialised value only
    let r = InitializeResult {
        protocol_version: 1,
        min_protocol_version: Some(1),
        max_protocol_version: Some(1),
        schema_version: Some(8),
        core_version: "0.1.0".into(),
        tools: vec!["bash".into()],
    };
    assert_eq!(
        serde_json::to_value(&r).unwrap(),
        d["initialize_result_range"]
    );
    let _: InitializeResult = serde_json::from_value(d["initialize_result_range"].clone()).unwrap();
    pin(
        &d,
        "models_list_result",
        ModelsListResult {
            models: vec!["claude-opus-5-5".into(), "claude-sonnet-5-5".into()],
            provider: "anthropic".into(),
        },
    );
    assert_eq!(
        d["token_usage_plain"],
        json!({"inputTokens":10,"outputTokens":5,"model":"m"})
    );
}
