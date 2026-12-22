mod common;

use common::*;
use pipishrimp_core::compaction::{
    CompactionMarker, SessionContext, SUMMARY_HEADER, SUMMARY_SYSTEM_PROMPT,
};
use pipishrimp_core::mock::{call, MockLlm, MockStep, MockTools};
use pipishrimp_core::*;
use pipishrimp_protocol::{Event, RiskLevel, TokenUsage, ToolCall};
use std::sync::Arc;

/// Window 400 tokens, no reserve: threshold 320, keep-recent budget 100.
fn small_window() -> RuntimeConfig {
    RuntimeConfig {
        context_window: Some(400),
        compaction: CompactionConfig {
            reserve_tokens: 0,
            ..Default::default()
        },
        ..Default::default()
    }
}

async fn rig_small(steps: Vec<MockStep>, tools: MockTools) -> Rig {
    rig_with(steps, tools, Arc::new(PolicyGate), small_window(), None).await
}

/// ~104 tokens each.
fn big(tag: &str) -> String {
    format!("{tag} {}", "x".repeat(400))
}

async fn preload(r: &Rig, msgs: &[ChatMessage]) {
    r.store.append_messages(&r.session, msgs).await.unwrap();
}

fn four_big() -> Vec<ChatMessage> {
    vec![
        ChatMessage::user(big("OLD-U1")),
        ChatMessage::assistant(big("OLD-A1"), vec![]),
        ChatMessage::user(big("OLD-U2")),
        ChatMessage::assistant(big("OLD-A2"), vec![]),
    ]
}

fn is_summary_request(r: &ChatRequest) -> bool {
    r.system.as_deref() == Some(SUMMARY_SYSTEM_PROMPT)
}

fn assert_tool_pairs(r: &ChatRequest) {
    for (i, m) in r.messages.iter().enumerate() {
        if m.role == Role::Tool {
            let id = m.tool_call_id.as_deref().unwrap();
            let owner = r.messages[..i]
                .iter()
                .rev()
                .find(|p| p.role == Role::Assistant)
                .expect("tool result without a preceding assistant message");
            assert!(
                owner.tool_calls.iter().any(|c| c.id == id),
                "orphan tool result {id}"
            );
        }
    }
}

async fn send(r: &Rig, text: &str, opts: TurnOptions) -> Vec<pipishrimp_protocol::EventEnvelope> {
    let mut rx = r.rt.subscribe();
    r.rt.send_turn(&r.session, text, opts).await.unwrap();
    collect_turn(&mut rx, &r.session).await
}

#[tokio::test]
async fn under_threshold_does_not_compact() {
    let r = rig_small(vec![MockStep::text("ok")], MockTools::new()).await;
    preload(
        &r,
        &[
            ChatMessage::user("hi"),
            ChatMessage::assistant("yo", vec![]),
        ],
    )
    .await;
    let ev = send(&r, "next", allow_all()).await;
    assert!(!kinds(&ev).contains(&"compaction"));
    assert_eq!(r.llm.requests().len(), 1);
    assert_eq!(r.llm.requests()[0].messages.len(), 3);
}

#[tokio::test]
async fn threshold_compacts_and_summary_replaces_prefix() {
    let r = rig_small(
        vec![MockStep::text("SUMMARY-TEXT"), MockStep::text("ok")],
        MockTools::new(),
    )
    .await;
    preload(&r, &four_big()).await;
    let ev = send(&r, "next", allow_all()).await;

    let reqs = r.llm.requests();
    assert_eq!(reqs.len(), 2);
    assert!(is_summary_request(&reqs[0]));
    assert!(reqs[0].tools.is_empty());
    assert!(reqs[0].messages[0].content.contains("OLD-U1"));
    // The model request carries the summary instead of the old prefix.
    let m = &reqs[1].messages;
    assert!(m[0].content.starts_with(SUMMARY_HEADER) && m[0].content.contains("SUMMARY-TEXT"));
    assert!(m
        .iter()
        .all(|x| !x.content.contains("OLD-U1") && !x.content.contains("OLD-A2")));
    assert_eq!(m.last().unwrap().content, "next");

    let k = kinds(&ev);
    let ci = k.iter().position(|x| *x == "compaction").unwrap();
    assert_eq!(k[ci + 1], "status");
    match &ev[ci].event {
        Event::Compaction {
            before_tokens,
            after_tokens,
            summarized_messages,
        } => {
            assert!(before_tokens > after_tokens);
            assert_eq!(*summarized_messages, 4);
        }
        _ => unreachable!(),
    }
    assert_eq!(k.last(), Some(&"turn_complete"));
}

#[tokio::test]
async fn store_keeps_originals_and_reload_reconstructs() {
    let r = rig_small(
        vec![MockStep::text("SUMMARY-TEXT"), MockStep::text("ok")],
        MockTools::new(),
    )
    .await;
    preload(&r, &four_big()).await;
    send(&r, "next", allow_all()).await;

    let stored = r.store.load_messages(&r.session).await.unwrap();
    // 4 originals + user + assistant + 1 marker, in order, originals untouched.
    assert_eq!(stored.len(), 7);
    assert!(stored[0].content.starts_with("OLD-U1"));
    assert!(stored[3].content.starts_with("OLD-A2"));
    let marker_rows: Vec<_> = stored.iter().filter_map(CompactionMarker::parse).collect();
    assert_eq!(marker_rows.len(), 1);
    assert_eq!(marker_rows[0].summarized_messages, 4);
    assert_eq!(marker_rows[0].summary, "SUMMARY-TEXT");
    let ctx = SessionContext::from_stored(stored.clone());
    assert_eq!(ctx.raw.len(), 6);

    // A fresh runtime over the same store sees the same model context.
    let llm = Arc::new(MockLlm::new(vec![MockStep::text("again")]));
    let rt2 = SessionRuntime::new(
        RuntimeDeps {
            llm: llm.clone(),
            tools: Arc::new(MockTools::new()),
            store: r.store.clone(),
            permissions: Arc::new(PolicyGate),
        },
        small_window(),
    );
    let mut rx = rt2.subscribe();
    rt2.send_turn(&r.session, "more", allow_all())
        .await
        .unwrap();
    collect_turn(&mut rx, &r.session).await;
    let req = &llm.requests()[0];
    assert!(req.messages[0].content.contains("SUMMARY-TEXT"));
    assert!(req.messages.iter().all(|x| !x.content.contains("OLD-U1")));
    assert!(req.messages.iter().any(|x| x.content == "next"));
    assert_eq!(req.messages.last().unwrap().content, "more");
    // Marker rows are not counted as messages.
    let (_, count, _) = rt2.resume_session(&r.session).await.unwrap();
    assert_eq!(count, 8);
}

#[tokio::test]
async fn compaction_inside_a_tool_loop_never_orphans_tool_results() {
    let tools = MockTools::new().tool("big", true, RiskLevel::Low, |_| {
        ToolOutput::ok("y".repeat(1000))
    });
    let steps = vec![
        MockStep::tool("c1", "big", "{}"),
        MockStep::text("SUMMARY-TEXT"),
        MockStep::text("final"),
    ];
    let r = rig_small(steps, tools).await;
    preload(
        &r,
        &[
            ChatMessage::user(big("OLD")),
            ChatMessage::assistant("a", vec![]),
        ],
    )
    .await;
    let ev = send(&r, "go", allow_all()).await;
    assert!(kinds(&ev).contains(&"compaction"), "{:?}", kinds(&ev));
    assert_eq!(kinds(&ev).last(), Some(&"turn_complete"));
    for req in r.llm.requests().iter().filter(|q| !is_summary_request(q)) {
        assert_tool_pairs(req);
    }
}

#[tokio::test]
async fn old_tool_output_is_dropped_before_a_summary_is_asked_for() {
    let r = rig_small(vec![MockStep::text("ok")], MockTools::new()).await;
    preload(
        &r,
        &[
            ChatMessage::user("start"),
            ChatMessage::assistant("", vec![call("c1", "read", "{\"path\":\"big.log\"}")]),
            ChatMessage::tool_result("c1", "z".repeat(1600), false),
            ChatMessage::assistant(big("A2"), vec![]),
        ],
    )
    .await;
    let ev = send(&r, "next", allow_all()).await;
    assert_eq!(
        kinds(&ev).last(),
        Some(&"turn_complete"),
        "{:?}",
        kinds(&ev)
    );
    assert!(!kinds(&ev).contains(&"compaction"), "no summary needed");
    assert!(ev.iter().any(|e| matches!(&e.event, Event::StatusUpdate { message } if message.contains("old tool output dropped"))));
    let reqs = r.llm.requests();
    assert_eq!(reqs.len(), 1, "no summary request");
    let tool = reqs[0]
        .messages
        .iter()
        .find(|m| m.role == Role::Tool)
        .unwrap();
    assert_eq!(
        tool.content,
        "[output of read big.log omitted to save context; run it again if you still need it]"
    );
    assert_tool_pairs(&reqs[0]);
    // The store still has the full body and no marker.
    let stored = r.store.load_messages(&r.session).await.unwrap();
    assert_eq!(stored[2].content.len(), 1600);
    assert!(stored.iter().all(|m| CompactionMarker::parse(m).is_none()));
}

#[tokio::test]
async fn too_large_after_fallback_ends_the_turn_with_an_error() {
    let r = rig_small(vec![MockStep::Fail("boom".into())], MockTools::new()).await;
    preload(&r, &[ChatMessage::user("x".repeat(2000))]).await;
    let ev = send(&r, "next", allow_all()).await;
    match &ev.last().unwrap().event {
        Event::Error { error, .. } => assert!(error.contains("context window"), "{error}"),
        other => panic!("expected error, got {other:?}"),
    }
    // Only the (failed) summary attempt reached the model: no looping.
    assert_eq!(r.llm.requests().len(), 1);
    assert!(is_summary_request(&r.llm.requests()[0]));
}

#[tokio::test]
async fn provider_reported_usage_triggers_compaction() {
    let steps = vec![
        MockStep::Chunks(vec![
            LlmChunk::ToolCall(call("c1", "t", "{}")),
            LlmChunk::Usage(TokenUsage {
                input_tokens: 5000,
                output_tokens: 1,
                model: None,
                ..Default::default()
            }),
        ]),
        MockStep::text("SUMMARY-TEXT"),
        MockStep::text("final"),
    ];
    let tools = MockTools::new().tool("t", true, RiskLevel::Low, |_| ToolOutput::ok("short"));
    let r = rig_small(steps, tools).await;
    preload(
        &r,
        &[
            ChatMessage::user(big("OLD")),
            ChatMessage::assistant("a", vec![]),
        ],
    )
    .await;
    // Heuristic alone: ~120 tokens < 320; the reported 5000 forces compaction.
    let ev = send(&r, "go", allow_all()).await;
    assert!(kinds(&ev).contains(&"compaction"), "{:?}", kinds(&ev));
    assert!(r.llm.requests().iter().any(is_summary_request));
}

#[tokio::test]
async fn token_usage_events_are_unaffected_by_summarisation() {
    let steps = vec![
        MockStep::Chunks(vec![
            LlmChunk::Text("SUMMARY-TEXT".into()),
            LlmChunk::Usage(TokenUsage {
                input_tokens: 999,
                output_tokens: 999,
                model: None,
                ..Default::default()
            }),
        ]),
        MockStep::Chunks(vec![
            LlmChunk::Text("ok".into()),
            LlmChunk::Usage(TokenUsage {
                input_tokens: 7,
                output_tokens: 3,
                model: Some("m".into()),
                ..Default::default()
            }),
        ]),
    ];
    let r = rig_small(steps, MockTools::new()).await;
    preload(&r, &four_big()).await;
    let ev = send(&r, "next", allow_all()).await;
    match &ev.last().unwrap().event {
        Event::TurnComplete {
            token_usage: Some(u),
        } => {
            assert_eq!((u.input_tokens, u.output_tokens), (7, 3));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn turn_option_context_window_overrides_config() {
    // Default config window (128k): nothing to do. Per-turn window 400: compacts.
    let steps = vec![MockStep::text("SUMMARY-TEXT"), MockStep::text("ok")];
    let r = rig_with(
        steps,
        MockTools::new(),
        Arc::new(PolicyGate),
        RuntimeConfig {
            compaction: CompactionConfig {
                reserve_tokens: 0,
                ..Default::default()
            },
            ..Default::default()
        },
        None,
    )
    .await;
    preload(&r, &four_big()).await;
    let ev = send(
        &r,
        "next",
        TurnOptions {
            context_window: Some(400),
            ..allow_all()
        },
    )
    .await;
    assert!(kinds(&ev).contains(&"compaction"));
}

#[tokio::test]
async fn disabled_compaction_never_summarises() {
    let mut cfg = small_window();
    cfg.compaction.enabled = false;
    let r = rig_with(
        vec![MockStep::text("ok")],
        MockTools::new(),
        Arc::new(PolicyGate),
        cfg,
        None,
    )
    .await;
    preload(&r, &four_big()).await;
    send(&r, "next", allow_all()).await;
    assert_eq!(r.llm.requests().len(), 1);
}

#[tokio::test]
async fn manual_compact_summarises_and_keeps_history() {
    let r = rig_small(vec![MockStep::text("MANUAL-SUMMARY")], MockTools::new()).await;
    preload(
        &r,
        &[
            ChatMessage::user(format!("one {}", "x".repeat(400))),
            ChatMessage::assistant(format!("two {}", "x".repeat(400)), vec![]),
            ChatMessage::user(format!("three {}", "x".repeat(400))),
            ChatMessage::assistant("four", vec![]),
        ],
    )
    .await;
    let mut rx = r.rt.subscribe();
    let out =
        r.rt.compact_session(&r.session, Some("focus on API".into()))
            .await
            .unwrap();
    assert!(out.compacted, "{out:?}");
    assert_eq!(out.summarized_messages, 3);
    let req = &r.llm.requests()[0];
    assert!(is_summary_request(req));
    assert!(req.messages[0].content.contains("focus on API"));
    assert!(
        req.messages[0].content.contains("one")
            && req.messages[0].content.contains("three")
            && !req.messages[0].content.contains("four")
    );
    let seen = wait_for(&mut rx, &r.session, |e| {
        matches!(e, Event::StatusUpdate { .. })
    })
    .await;
    assert!(kinds(&seen).contains(&"compaction"));
    assert!(!r.rt.is_busy(&r.session));

    let stored = r.store.load_messages(&r.session).await.unwrap();
    assert_eq!(stored.len(), 5);
    let ctx = SessionContext::from_stored(stored);
    assert_eq!(ctx.raw.len(), 4);
    assert_eq!(ctx.marker.as_ref().unwrap().summarized_messages, 3);

    // The next turn builds on the summary.
    r.llm.push(MockStep::text("ok"));
    send(&r, "five", allow_all()).await;
    let all = r.llm.requests();
    let m = &all.last().unwrap().messages;
    assert!(m[0].content.contains("MANUAL-SUMMARY"));
    assert_eq!(m.len(), 3); // summary, four, five
}

#[tokio::test]
async fn manual_compact_with_nothing_to_do_and_failures() {
    let r = rig_small(vec![MockStep::Fail("boom".into())], MockTools::new()).await;
    let out = r.rt.compact_session(&r.session, None).await.unwrap();
    assert!(!out.compacted && out.reason.is_some());
    preload(
        &r,
        &[
            ChatMessage::user("a"),
            ChatMessage::assistant("b", vec![]),
            ChatMessage::user("c"),
        ],
    )
    .await;
    let err = r.rt.compact_session(&r.session, None).await.unwrap_err();
    assert!(matches!(err, RuntimeError::Compaction(_)));
    assert!(!r.rt.is_busy(&r.session));
}

#[tokio::test]
async fn manual_compact_that_would_not_shrink_keeps_the_history() {
    let long = "a summary far longer than the two words it replaces ".repeat(20);
    let r = rig_small(vec![MockStep::text(&long)], MockTools::new()).await;
    preload(
        &r,
        &[
            ChatMessage::user("a"),
            ChatMessage::assistant("b", vec![]),
            ChatMessage::user("c"),
        ],
    )
    .await;
    let out = r.rt.compact_session(&r.session, None).await.unwrap();
    assert!(!out.compacted);
    assert_eq!(out.before_tokens, out.after_tokens);
    assert!(out.reason.unwrap().contains("nothing to compact yet"));
    let stored = r.store.load_messages(&r.session).await.unwrap();
    assert_eq!(stored.len(), 3, "no marker was stored");
}

#[tokio::test]
async fn manual_compact_is_refused_while_a_turn_runs() {
    let r = rig_small(
        vec![MockStep::HangAfter(vec![LlmChunk::Text("partial".into())])],
        MockTools::new(),
    )
    .await;
    let mut rx = r.rt.subscribe();
    r.rt.send_turn(&r.session, "go", allow_all()).await.unwrap();
    wait_for(&mut rx, &r.session, |e| {
        matches!(e, Event::TextDelta { .. })
    })
    .await;
    let err = r.rt.compact_session(&r.session, None).await.unwrap_err();
    assert!(matches!(err, RuntimeError::SessionBusy(_)));
    r.rt.cancel_turn(&r.session, None);
    collect_turn(&mut rx, &r.session).await;
}

#[tokio::test]
async fn second_compaction_merges_previous_summary() {
    let r = rig_small(
        vec![
            MockStep::text("SUMMARY-ONE"),
            MockStep::text("ok"),
            MockStep::text("SUMMARY-TWO"),
            MockStep::text("ok2"),
        ],
        MockTools::new(),
    )
    .await;
    preload(&r, &four_big()).await;
    send(&r, "next", allow_all()).await;
    preload(
        &r,
        &[
            ChatMessage::user(big("MID-U")),
            ChatMessage::assistant(big("MID-A"), vec![]),
        ],
    )
    .await;
    send(&r, &big("LATE"), allow_all()).await;
    let reqs = r.llm.requests();
    let second = reqs
        .iter()
        .filter(|q| is_summary_request(q))
        .nth(1)
        .expect("second summary");
    assert!(second.messages[0].content.contains("SUMMARY-ONE"));
    let last = reqs.last().unwrap();
    assert!(last.messages[0].content.contains("SUMMARY-TWO"));
    let stored = r.store.load_messages(&r.session).await.unwrap();
    let ctx = SessionContext::from_stored(stored);
    assert!(ctx.marker.unwrap().summarized_messages > 4);
}

#[tokio::test]
async fn the_kept_tail_is_sized_by_the_providers_count_not_the_estimate() {
    // Window 4000, threshold 3200, keep budget 1000 estimated tokens. The provider says the
    // conversation is ~2.2x what the estimate thinks (dense text), so the tail must shrink by
    // the same factor or the next compaction follows within a few rounds.
    let steps = vec![
        MockStep::Chunks(vec![
            LlmChunk::ToolCall(call("c1", "t", "{}")),
            LlmChunk::Usage(TokenUsage {
                input_tokens: 9000,
                output_tokens: 1,
                model: None,
                ..Default::default()
            }),
        ]),
        MockStep::text("SUMMARY-TEXT"),
        MockStep::text("final"),
    ];
    let tools = MockTools::new().tool("t", true, RiskLevel::Low, |_| ToolOutput::ok("short"));
    let cfg = RuntimeConfig {
        context_window: Some(4000),
        compaction: CompactionConfig {
            reserve_tokens: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    let r = rig_with(steps, tools, Arc::new(PolicyGate), cfg, None).await;
    let msgs: Vec<ChatMessage> = (0..28)
        .map(|i| {
            if i % 2 == 0 {
                ChatMessage::user(big(&format!("U{i}")))
            } else {
                ChatMessage::assistant(big(&format!("A{i}")), vec![])
            }
        })
        .collect();
    preload(&r, &msgs).await;
    let ev = send(&r, "go", allow_all()).await;
    assert!(kinds(&ev).contains(&"compaction"), "{:?}", kinds(&ev));
    let last = r.llm.requests().into_iter().last().unwrap();
    // summary + at most ~5 kept messages + the tool round; unscaled it keeps about 10 + the round (~13).
    assert!(
        last.messages.len() <= 8,
        "kept {} messages",
        last.messages.len()
    );
}

#[tokio::test]
async fn unmasked_truncation_keeps_provider_count_for_hard_limit() {
    // Window 400 (threshold 320, hard 400). Provider reports 500 tokens on a
    // short history with only a short (unmaskable) tool result. When summary
    // fails, nothing is masked so `last_prompt` stays and the hard-limit guard refuses.
    let tools = MockTools::new().tool("t", true, RiskLevel::Low, |_| ToolOutput::ok("short"));
    let steps = vec![
        MockStep::Chunks(vec![
            LlmChunk::ToolCall(call("c1", "t", "{}")),
            LlmChunk::Usage(TokenUsage {
                input_tokens: 500,
                output_tokens: 1,
                model: None,
                ..Default::default()
            }),
        ]),
        MockStep::Fail("summary boom".into()),
    ];
    let r = rig_small(steps, tools).await;
    preload(
        &r,
        &[
            ChatMessage::user("hello"),
            ChatMessage::assistant("", vec![call("c0", "t", "{}")]),
            ChatMessage::tool_result("c0", "ok", false),
            ChatMessage::assistant("done before", vec![]),
        ],
    )
    .await;
    let ev = send(&r, "go", allow_all()).await;
    match &ev.last().unwrap().event {
        Event::Error { error, .. } => assert!(error.contains("context window"), "{error}"),
        other => panic!("expected context window error, got {other:?}"),
    }
}

#[tokio::test]
async fn scale_does_not_inflate_after_masking_old_tool_output() {
    // Window 4000, threshold 3200, keep budget 1000. Round 1 stays under threshold
    // (~3089), then provider reports 6000 (true scale ~1.94x). Masking drops the
    // old 2004-token tool output, leaving ~4030 > 3200 so auto-compaction runs.
    // Dividing by the post-masking heuristic (~1128) clamps scale to 4.0 and keeps
    // only 6 messages; dividing by the pre-masking heuristic (~3109) keeps 8.
    let tools = MockTools::new().tool("t", true, RiskLevel::Low, |_| ToolOutput::ok("short"));
    let steps = vec![
        MockStep::Chunks(vec![
            LlmChunk::ToolCall(call("c1", "t", "{}")),
            LlmChunk::Usage(TokenUsage {
                input_tokens: 6000,
                output_tokens: 1,
                model: None,
                ..Default::default()
            }),
        ]),
        MockStep::text("SUMMARY-TEXT"),
        MockStep::text("final"),
    ];
    let cfg = RuntimeConfig {
        context_window: Some(4000),
        compaction: CompactionConfig {
            reserve_tokens: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    let r = rig_with(steps, tools, Arc::new(PolicyGate), cfg, None).await;
    let mut msgs = vec![
        ChatMessage::user("start"),
        ChatMessage::assistant("", vec![call("c_old", "read", "{}")]),
        ChatMessage::tool_result("c_old", "z".repeat(8000), false),
    ];
    for i in 0..10 {
        msgs.push(if i % 2 == 0 {
            ChatMessage::user(big(&format!("M{i}")))
        } else {
            ChatMessage::assistant(big(&format!("M{i}")), vec![])
        });
    }
    preload(&r, &msgs).await;
    let ev = send(&r, "go", allow_all()).await;
    assert!(kinds(&ev).contains(&"compaction"), "{:?}", kinds(&ev));
    let last = r.llm.requests().into_iter().last().unwrap();
    assert!(
        last.messages.len() >= 8,
        "kept {} messages",
        last.messages.len()
    );
}

#[tokio::test]
async fn auto_compact_drops_a_summary_larger_than_what_it_replaced() {
    // Window 400, threshold 320, hard 400. Provider reports 340 (est_now ~360)
    // so auto-compaction runs on a tiny history, but the summary is far larger
    // than the prefix. It must be dropped without storing a marker.
    let long = "a summary far longer than the two words it replaces ".repeat(20);
    let tools = MockTools::new().tool("t", true, RiskLevel::Low, |_| ToolOutput::ok("short"));
    let steps = vec![
        MockStep::Chunks(vec![
            LlmChunk::ToolCall(call("c1", "t", "{}")),
            LlmChunk::Usage(TokenUsage {
                input_tokens: 340,
                output_tokens: 1,
                model: None,
                ..Default::default()
            }),
        ]),
        MockStep::text(&long),
        MockStep::text("final"),
    ];
    let r = rig_small(steps, tools).await;
    preload(
        &r,
        &[
            ChatMessage::user("hi"),
            ChatMessage::assistant("yo", vec![]),
        ],
    )
    .await;
    let ev = send(&r, "go", allow_all()).await;
    assert_eq!(
        kinds(&ev).last(),
        Some(&"turn_complete"),
        "{:?}",
        kinds(&ev)
    );
    assert!(!kinds(&ev).contains(&"compaction"), "{:?}", kinds(&ev));
    let stored = r.store.load_messages(&r.session).await.unwrap();
    assert!(stored.iter().all(|m| CompactionMarker::parse(m).is_none()));
    let last = r.llm.requests().into_iter().last().unwrap();
    assert!(last.messages.iter().any(|m| m.content == "hi"));
    assert!(last
        .messages
        .iter()
        .all(|m| !m.content.starts_with(SUMMARY_HEADER)));
}

#[tokio::test]
async fn compact_context_respects_already_masked_tool_outputs() {
    use pipishrimp_core::compaction::{compact_context, CompactParams};
    use tokio_util::sync::CancellationToken;

    let ctx = SessionContext {
        raw: vec![
            ChatMessage::user("u0"),
            ChatMessage::assistant("a0", vec![]),
            ChatMessage::user("u1"),
            ChatMessage::assistant("", vec![call("c1", "read", "{}")]),
            ChatMessage::tool_result("c1", "z".repeat(2000), false),
            ChatMessage::user("u2"),
            ChatMessage::assistant("a2", vec![]),
        ],
        marker: None,
    };
    let llm = MockLlm::new(vec![MockStep::text("S"), MockStep::text("S")]);
    let cfg = CompactionConfig {
        reserve_tokens: 0,
        keep_recent_ratio: 0.25,
        ..Default::default()
    };
    // Window 200 -> keep_budget 50. Unmasked, the 504-token tool output pushes
    // the cut to index 5 and inflates before_tokens over 500.
    let unmasked = compact_context(
        &ctx,
        CompactParams {
            llm: &llm,
            model: None,
            provider: None,
            window: 200,
            config: &cfg,
            overhead_tokens: 0,
            trunc_upto: 0,
            keep_cap_ratio: None,
            instructions: None,
            cancel: CancellationToken::new(),
        },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(unmasked.summarized_messages, 5);
    assert!(unmasked.before_tokens > 500, "{unmasked:?}");

    // With index 4 already masked (~23 tokens), the cut stays at index 3 and
    // before_tokens reflects the masked view.
    let masked = compact_context(
        &ctx,
        CompactParams {
            llm: &llm,
            model: None,
            provider: None,
            window: 200,
            config: &cfg,
            overhead_tokens: 0,
            trunc_upto: 5,
            keep_cap_ratio: None,
            instructions: None,
            cancel: CancellationToken::new(),
        },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(masked.summarized_messages, 3);
    assert!(masked.before_tokens < 100, "{masked:?}");
}

#[tokio::test]
async fn disabled_compaction_still_reports_context_window() {
    let mut cfg = small_window();
    cfg.compaction.enabled = false;
    let r = rig_with(
        vec![MockStep::Chunks(vec![
            LlmChunk::Text("ok".into()),
            LlmChunk::Usage(TokenUsage {
                input_tokens: 123,
                output_tokens: 4,
                model: None,
                ..Default::default()
            }),
        ])],
        MockTools::new(),
        Arc::new(PolicyGate),
        cfg,
        None,
    )
    .await;
    let ev = send(&r, "hi", allow_all()).await;
    match &ev.last().unwrap().event {
        Event::TurnComplete {
            token_usage: Some(u),
        } => {
            assert_eq!(u.context_tokens, 123);
            assert_eq!(u.context_window, 400);
        }
        other => panic!("{other:?}"),
    }
}

/// Window 4000 tokens, no reserve: threshold 3200, keep-recent budget 1000.
async fn rig_round(steps: Vec<MockStep>, result_chars: usize) -> Rig {
    let tools = MockTools::new().tool("big", true, RiskLevel::Low, move |_| {
        ToolOutput::ok("y".repeat(result_chars))
    });
    let cfg = RuntimeConfig {
        context_window: Some(4000),
        compaction: CompactionConfig {
            reserve_tokens: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    rig_with(steps, tools, Arc::new(PolicyGate), cfg, None).await
}

fn round_calls(n: usize) -> Vec<ToolCall> {
    (0..n)
        .map(|i| call(&format!("c{i}"), "big", &format!("{{\"n\":{i}}}")))
        .collect()
}

fn tool_bodies(r: &ChatRequest) -> Vec<&str> {
    r.messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| m.content.as_str())
        .collect()
}

#[tokio::test]
async fn a_round_of_huge_results_is_masked_until_it_fits() {
    let calls = round_calls(7).into_iter().map(LlmChunk::ToolCall).collect();
    let steps = vec![
        MockStep::Chunks(calls),
        MockStep::text("SUMMARY-TEXT"),
        MockStep::text("final"),
    ];
    let r = rig_round(steps, 3200).await;
    let ev = send(&r, "go", allow_all()).await;
    assert_eq!(
        kinds(&ev).last(),
        Some(&"turn_complete"),
        "{:?}",
        kinds(&ev)
    );
    let last = r.llm.requests().into_iter().last().unwrap();
    assert_tool_pairs(&last);
    let bodies = tool_bodies(&last);
    assert_eq!(bodies.len(), 7, "one result per call");
    assert!(bodies[0].starts_with("[output of big"), "{}", bodies[0]);
    assert!(bodies[0].contains("too large to send together"));
    assert_eq!(bodies[6].len(), 3200, "the newest is kept");
    let stored = r.store.load_messages(&r.session).await.unwrap();
    assert!(stored
        .iter()
        .filter(|m| m.role == Role::Tool)
        .all(|m| m.content.len() == 3200));
}

#[tokio::test]
async fn a_stored_round_of_huge_results_is_summarised_on_the_next_turn() {
    let steps = vec![MockStep::text("SUMMARY-TEXT"), MockStep::text("final")];
    let r = rig_round(steps, 0).await;
    let mut history = vec![
        ChatMessage::user("go"),
        ChatMessage::assistant("", round_calls(7)),
    ];
    history
        .extend((0..7).map(|i| ChatMessage::tool_result(format!("c{i}"), "y".repeat(3200), false)));
    preload(&r, &history).await;
    let ev = send(&r, "continue", allow_all()).await;
    assert_eq!(
        kinds(&ev).last(),
        Some(&"turn_complete"),
        "{:?}",
        kinds(&ev)
    );
    let last = r.llm.requests().into_iter().last().unwrap();
    assert!(last.messages[0].content.contains("SUMMARY-TEXT"));
    assert!(tool_bodies(&last).is_empty());
    assert_eq!(last.messages.len(), 2);
}

#[tokio::test]
async fn a_round_that_fits_is_left_untouched() {
    // Over the threshold but under the hard limit.
    let calls = round_calls(4).into_iter().map(LlmChunk::ToolCall).collect();
    let steps = vec![
        MockStep::Chunks(calls),
        MockStep::text("SUMMARY-TEXT"),
        MockStep::text("final"),
    ];
    let r = rig_round(steps, 3400).await;
    let ev = send(&r, "go", allow_all()).await;
    assert_eq!(
        kinds(&ev).last(),
        Some(&"turn_complete"),
        "{:?}",
        kinds(&ev)
    );
    let last = r.llm.requests().into_iter().last().unwrap();
    let bodies = tool_bodies(&last);
    assert_eq!(bodies.len(), 4);
    assert!(bodies.iter().all(|b| b.len() == 3400));
}

async fn compact_with(
    steps: Vec<MockStep>,
) -> (
    Result<Option<CompactionMarker>, pipishrimp_core::compaction::CompactError>,
    Vec<ChatRequest>,
) {
    use pipishrimp_core::compaction::{compact_context, CompactParams};
    let ctx = SessionContext {
        raw: four_big(),
        marker: None,
    };
    let llm = MockLlm::new(steps);
    let cfg = CompactionConfig::default();
    let res = compact_context(
        &ctx,
        CompactParams {
            llm: &llm,
            model: None,
            provider: None,
            window: 400,
            config: &cfg,
            overhead_tokens: 0,
            trunc_upto: 0,
            keep_cap_ratio: None,
            instructions: None,
            cancel: tokio_util::sync::CancellationToken::new(),
        },
    )
    .await;
    (res, llm.requests())
}

fn stopped(text: &str, reason: StopReason) -> MockStep {
    MockStep::Chunks(vec![LlmChunk::Text(text.into()), LlmChunk::Stop(reason)])
}

#[tokio::test]
async fn a_cut_summary_is_asked_for_again_and_shorter() {
    let (res, reqs) = compact_with(vec![
        stopped("HALF", StopReason::Cut),
        MockStep::text("SHORT"),
    ])
    .await;
    assert_eq!(res.unwrap().unwrap().summary, "SHORT");
    assert_eq!(reqs.len(), 2);
    assert!(reqs[1].messages[0].content.contains("under 600 words"));

    let (res, _) = compact_with(vec![
        stopped("HALF", StopReason::Cut),
        stopped("PART", StopReason::Cut),
    ])
    .await;
    let summary = res.unwrap().unwrap().summary;
    assert!(
        summary.starts_with("PART\n[summary was cut off"),
        "{summary}"
    );
}

#[tokio::test]
async fn a_blocked_summary_is_not_stored() {
    let (res, reqs) = compact_with(vec![stopped("I can", StopReason::Blocked)]).await;
    assert!(res.unwrap_err().to_string().contains("filtered"));
    assert_eq!(reqs.len(), 1);
}
