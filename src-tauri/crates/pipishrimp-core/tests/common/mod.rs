#![allow(dead_code)]

use pipishrimp_core::mock::{MemoryStore, MockLlm, MockStep, MockTools};
use pipishrimp_core::*;
use pipishrimp_protocol::{Event, EventEnvelope, PermissionMode, SessionCreateParams};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

pub struct Rig {
    pub rt: SessionRuntime,
    pub llm: Arc<MockLlm>,
    pub tools: Arc<MockTools>,
    pub store: Arc<MemoryStore>,
    pub session: String,
}

pub async fn rig_with(
    steps: Vec<MockStep>,
    tools: MockTools,
    gate: Arc<dyn PermissionGate>,
    config: RuntimeConfig,
    project_folder: Option<String>,
) -> Rig {
    let llm = Arc::new(MockLlm::new(steps));
    let tools = Arc::new(tools);
    let store = Arc::new(MemoryStore::new());
    let rt = SessionRuntime::new(
        RuntimeDeps {
            llm: llm.clone(),
            tools: tools.clone(),
            store: store.clone(),
            permissions: gate,
        },
        config,
    );
    let meta = rt
        .create_session(SessionCreateParams {
            title: Some("t".into()),
            project_folder,
            model: None,
        })
        .await
        .unwrap();
    Rig {
        rt,
        llm,
        tools,
        store,
        session: meta.id,
    }
}

pub async fn rig(steps: Vec<MockStep>, tools: MockTools) -> Rig {
    rig_with(
        steps,
        tools,
        Arc::new(PolicyGate),
        RuntimeConfig::default(),
        None,
    )
    .await
}

pub fn allow_all() -> TurnOptions {
    TurnOptions {
        permission_mode: Some(PermissionMode::AllowAll),
        ..Default::default()
    }
}

pub fn is_terminal(e: &Event) -> bool {
    matches!(e, Event::TurnComplete { .. } | Event::Error { .. })
}

/// Collect events of one session up to and including the terminal event.
pub async fn collect_turn(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    session: &str,
) -> Vec<EventEnvelope> {
    let mut out = Vec::new();
    loop {
        let env = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timed out waiting for events")
            .expect("event channel closed");
        if env.session_id != session {
            continue;
        }
        let term = is_terminal(&env.event);
        out.push(env);
        if term {
            return out;
        }
    }
}

/// Wait until `pred` matches an event (returns everything seen so far).
pub async fn wait_for(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    session: &str,
    pred: impl Fn(&Event) -> bool,
) -> Vec<EventEnvelope> {
    let mut out = Vec::new();
    loop {
        let env = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timed out waiting for event")
            .expect("event channel closed");
        if env.session_id != session {
            continue;
        }
        let hit = pred(&env.event);
        out.push(env);
        if hit {
            return out;
        }
    }
}

pub async fn wait_idle(rt: &SessionRuntime, session: &str) {
    for _ in 0..200 {
        if !rt.is_busy(session) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("session still busy");
}

pub fn kinds(events: &[EventEnvelope]) -> Vec<&'static str> {
    events
        .iter()
        .map(|e| match &e.event {
            Event::TextDelta { .. } => "text",
            Event::ReasoningDelta { .. } => "reasoning",
            Event::ToolCall { .. } => "tool_call",
            Event::ToolResult { .. } => "tool_result",
            Event::ToolsCancelled { .. } => "tools_cancelled",
            Event::StatusUpdate { .. } => "status",
            Event::PermissionRequest { .. } => "permission_request",
            Event::CompletionUpdate { .. } => "completion",
            Event::Compaction { .. } => "compaction",
            Event::TurnComplete { .. } => "turn_complete",
            Event::Error { .. } => "error",
            Event::AgentStarted { .. } => "agent_started",
            Event::AgentActivity { .. } => "agent_activity",
            Event::AgentFinished { .. } => "agent_finished",
            Event::CostUpdate { .. } => "cost_update",
        })
        .collect()
}
