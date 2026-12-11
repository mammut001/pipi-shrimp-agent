//! A finished turn's token usage is stored: on the reply that closed the turn
//! (`messages.token_usage`) and as a `token_usage` row, so a run's cost can be
//! found afterwards.

use pipishrimp_core::mock::{MockLlm, MockStep, MockTools};
use pipishrimp_core::{LlmChunk, PolicyGate, RuntimeConfig, RuntimeDeps, SessionRuntime};
use pipishrimp_engine::database;
use pipishrimp_protocol::{Event, SessionCreateParams, TokenUsage};
use pipishrimp_runtime::SqliteSessionStore;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn a_scripted_turn_stores_its_usage() {
    // Own process, so the env var only points this test at the temp database.
    let tmp = tempfile::tempdir().unwrap();
    std::env::set_var("PIPI_SHRIMP_DATA_DIR", tmp.path());
    let rt = SessionRuntime::new(
        RuntimeDeps {
            llm: Arc::new(MockLlm::new(vec![MockStep::Chunks(vec![
                LlmChunk::Text("hello".into()),
                LlmChunk::Usage(TokenUsage {
                    input_tokens: 100,
                    output_tokens: 20,
                    model: Some("mock-model".into()),
                    ..Default::default()
                }),
            ])])),
            tools: Arc::new(MockTools::new()),
            store: Arc::new(SqliteSessionStore::open().unwrap()),
            permissions: Arc::new(PolicyGate),
        },
        RuntimeConfig::default(),
    );
    let mut rx = rt.subscribe();
    let meta = rt
        .create_session(SessionCreateParams {
            title: None,
            project_folder: None,
            model: None,
        })
        .await
        .unwrap();
    rt.send_turn(&meta.id, "hi", Default::default())
        .await
        .unwrap();
    loop {
        let env = tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("timeout")
            .unwrap();
        match env.event {
            Event::TurnComplete { .. } => break,
            Event::Error { error, .. } => panic!("turn failed: {error}"),
            _ => {}
        }
    }

    let rows = database::get_messages_for_session(&meta.id).unwrap();
    let last = rows.iter().rev().find(|m| m.role == "assistant").unwrap();
    let json = last.token_usage.as_deref().expect("usage on the reply");
    let v: serde_json::Value = serde_json::from_str(json).unwrap();
    assert_eq!(v["inputTokens"], 100, "{json}");
    assert_eq!(v["outputTokens"], 20, "{json}");
    assert_eq!(v["model"], "mock-model", "{json}");

    let (n, input, output, model): (i64, i64, i64, String) = database::get_connection()
        .unwrap()
        .as_ref()
        .unwrap()
        .query_row(
            "SELECT COUNT(*), SUM(input_tokens), SUM(output_tokens), MAX(model)
             FROM token_usage WHERE session_id = ?1",
            [&meta.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        (n, input, output, model.as_str()),
        (1, 100, 20, "mock-model")
    );
}
