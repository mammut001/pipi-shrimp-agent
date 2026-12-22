use super::*;

fn tool_call_events(chunks: &[&str]) -> Vec<StreamEvent> {
    let adapter = AnthropicAdapter::new();
    let mut ctx = StreamContext::new(0, None, None);
    let mut events = Vec::new();
    for chunk in chunks {
        events.extend(adapter.parse_stream_chunk(chunk, &mut ctx).unwrap());
    }
    events
        .into_iter()
        .filter(|event| matches!(event, StreamEvent::ToolCall { .. }))
        .collect()
}

fn only_arguments(events: &[StreamEvent]) -> serde_json::Value {
    assert_eq!(events.len(), 1, "expected one tool call, got {:?}", events);
    match &events[0] {
        StreamEvent::ToolCall { arguments, .. } => serde_json::from_str(arguments).unwrap(),
        other => panic!("unexpected event {:?}", other),
    }
}

#[test]
fn streamed_tool_arguments_do_not_keep_the_empty_input_placeholder() {
    let events = tool_call_events(&[
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"read_file","input":{}}}"#,
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":""}}"#,
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\": \"Carg"}}"#,
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"o.toml\"}"}}"#,
        r#"{"type":"content_block_stop","index":1}"#,
    ]);

    assert_eq!(
        only_arguments(&events),
        serde_json::json!({ "path": "Cargo.toml" })
    );
}

#[test]
fn streamed_tool_without_arguments_finalizes_as_empty_object() {
    let events = tool_call_events(&[
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_2","name":"list_sessions","input":{}}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":""}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
    ]);

    assert_eq!(only_arguments(&events), serde_json::json!({}));
}

#[test]
fn non_empty_start_input_is_kept_when_no_deltas_follow() {
    let events = tool_call_events(&[
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_3","name":"read_file","input":{"path":"a.txt"}}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
    ]);

    assert_eq!(
        only_arguments(&events),
        serde_json::json!({ "path": "a.txt" })
    );
}

#[test]
fn streamed_usage_counts_cached_prompt_tokens() {
    let adapter = AnthropicAdapter::new();
    let mut ctx = StreamContext::new(7, None, None);
    for chunk in [
        r#"{"type":"message_start","message":{"id":"m","model":"x","usage":{"input_tokens":12,"cache_read_input_tokens":9000,"cache_creation_input_tokens":300,"output_tokens":1}}}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":40}}"#,
    ] {
        adapter.parse_stream_chunk(chunk, &mut ctx).unwrap();
    }
    // The real prompt size, not the 7-token estimate and not just the uncached 12.
    assert_eq!(ctx.usage.input_tokens, 9312);
    assert_eq!(ctx.usage.output_tokens, 40);
    // ...and how much of it the cache served (billed at a fraction).
    assert_eq!(ctx.usage.cache_read_tokens, 9000);
}

#[test]
fn an_error_event_in_the_stream_is_an_error() {
    let adapter = AnthropicAdapter::new();
    let mut ctx = StreamContext::new(0, None, None);
    let events = adapter
        .parse_stream_chunk(
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            &mut ctx,
        )
        .unwrap();
    assert!(
        matches!(&events[..], [StreamEvent::Error(m)] if m.contains("overloaded_error") && m.contains("Overloaded")),
        "{events:?}"
    );
}

#[derive(Debug, Default)]
struct RecordingSink(std::sync::Mutex<Vec<(String, serde_json::Value)>>);

impl crate::events::EventSink for RecordingSink {
    fn emit_value(&self, event: &str, payload: serde_json::Value) {
        self.0.lock().unwrap().push((event.to_string(), payload));
    }
}

#[test]
fn finalize_stream_without_finish_reason_emits_message_start_usage_before_estimates() {
    let adapter = AnthropicAdapter::new();
    let sink = std::sync::Arc::new(RecordingSink::default());
    let mut ctx = StreamContext::new(
        9,
        Some(sink.clone() as crate::events::SharedEventSink),
        Some("s1".to_string()),
    );
    let start = r#"{"type":"message_start","message":{"id":"m","model":"x","usage":{"input_tokens":17,"output_tokens":0}}}"#;
    let delta =
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"half"}}"#;
    adapter.parse_stream_chunk(start, &mut ctx).unwrap();
    ctx.note_reported_usage(start);
    adapter.parse_stream_chunk(delta, &mut ctx).unwrap();

    let config = ResolvedProviderConfig::resolve(
        "claude-sonnet-5-5",
        "token",
        None,
        Some(ProviderId::Anthropic),
    );
    let resp = adapter.finalize_stream(ctx, &config).unwrap();
    assert!(resp.truncated);
    assert!(resp.finish_reason.is_none());

    let emitted = sink.0.lock().unwrap();
    let usages: Vec<_> = emitted
        .iter()
        .filter(|(event, _)| event == "claude-usage")
        .collect();
    // At message_start, and again when the stream ends early.
    assert_eq!(usages.len(), 2, "{emitted:?}");
    for usage in usages {
        assert_eq!(usage.1["input_tokens"], 17);
        assert_eq!(usage.1["output_tokens"], 0);
    }
}

#[test]
fn a_call_cut_at_max_tokens_is_not_run_nor_called_garbled() {
    for partial in ["", "{\\\"path\\\": \\\"a"] {
        let adapter = AnthropicAdapter::new();
        let mut ctx = StreamContext::new(0, None, None);
        let delta = format!(
            r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"input_json_delta","partial_json":"{partial}"}}}}"#
        );
        for chunk in [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"write_file","input":{}}}"#,
            delta.as_str(),
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":9}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            adapter.parse_stream_chunk(chunk, &mut ctx).unwrap();
        }
        let config = crate::claude::http::resolve_provider_config("k", "m", None, None, None, None);
        let error = adapter
            .finalize_stream(ctx, &config)
            .expect_err("a cut call must not run");
        assert!(
            error.to_string().contains("output_limit_tool_call"),
            "{error}"
        );
    }
}
