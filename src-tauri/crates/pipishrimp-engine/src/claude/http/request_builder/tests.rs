//! Unit tests for request_builder.rs moved verbatim out of request_builder.rs.

use super::*;

fn sample_message(role: &str, content: &str) -> Message {
    Message {
        role: role.to_string(),
        content: content.to_string(),
        attachments: None,
        tool_calls: None,
        tool_call_id: None,
        reasoning: None,
    }
}

#[test]
fn detects_artifacts_from_code_html_and_mermaid() {
    assert_eq!(
        detect_artifacts("```mermaid\nA-->B\n```")[0].artifact_type,
        "mermaid"
    );
    assert_eq!(
        detect_artifacts("<!DOCTYPE html><html><body>ok</body></html>")[0].artifact_type,
        "html"
    );
    let large_code = format!("```rust\n{}\n```", "x".repeat(240));
    assert_eq!(detect_artifacts(&large_code)[0].artifact_type, "code");
}

#[test]
fn formats_tool_calls_for_openai_and_anthropic() {
    let messages = vec![Message {
        role: "assistant".to_string(),
        content: "".to_string(),
        attachments: None,
        tool_calls: Some(vec![ToolCall {
            tool_call_id: "tool-1".to_string(),
            name: "read_file".to_string(),
            arguments: "{\"path\":\"/tmp/a\"}".to_string(),
            extra_content: None,
        }]),
        tool_call_id: None,
        reasoning: None,
    }];
    let anthropic = format_messages_for_anthropic(&messages);
    let openai = format_messages_for_openai(&messages);
    assert_eq!(anthropic[0]["role"], "assistant");
    assert_eq!(openai[0]["role"], "assistant");
    assert!(openai[0]["tool_calls"].is_array());
}

#[test]
fn formats_image_attachments_for_anthropic_and_openai() {
    let messages = vec![Message {
        role: "user".to_string(),
        content: "describe this".to_string(),
        attachments: Some(vec![crate::claude::message::ImageAttachment {
            id: "img-1".to_string(),
            source: "upload".to_string(),
            mime: "image/png".to_string(),
            bytes: 42,
            width: None,
            height: None,
            encoding: "base64".to_string(),
            data: "ZmFrZQ==".to_string(),
            origPath: Some("a.png".to_string()),
            caption: None,
            createdAt: 1,
        }]),
        tool_calls: None,
        tool_call_id: None,
        reasoning: None,
    }];

    let anthropic = format_messages_for_anthropic(&messages);
    let openai = format_messages_for_openai(&messages);

    assert_eq!(anthropic[0]["content"][0]["type"], "text");
    assert_eq!(anthropic[0]["content"][1]["type"], "image");
    assert_eq!(openai[0]["content"][0]["type"], "text");
    assert_eq!(openai[0]["content"][1]["type"], "image_url");
}

#[test]
fn builds_provider_specific_urls_and_headers() {
    let config = ResolvedProviderConfig::resolve(
        "gpt-4o",
        "token",
        Some("https://api.example.com/v1"),
        None,
    );
    assert_eq!(
        build_openai_url(&config),
        "https://api.example.com/v1/chat/completions"
    );
    assert!(build_openai_headers("token").is_ok());
    assert_eq!(
        build_anthropic_url("https://api.anthropic.com/"),
        "https://api.anthropic.com/v1/messages"
    );
    // Callers that supply the conventional ".../v1" base URL must NOT end
    // up with a doubled "/v1/v1/messages" path.
    assert_eq!(
        build_anthropic_url("https://api.anthropic.com/v1"),
        "https://api.anthropic.com/v1/messages"
    );
    assert_eq!(
        build_anthropic_url("https://api.anthropic.com/v1/"),
        "https://api.anthropic.com/v1/messages"
    );
    // A proxy mounted under a subpath is still handled correctly.
    assert_eq!(
        build_anthropic_url("https://proxy.example.com/anthropic/v1"),
        "https://proxy.example.com/anthropic/v1/messages"
    );
    assert!(build_anthropic_headers("sk-ant-test", true, false).is_ok());
}

#[test]
fn sanitizes_openai_history_keeps_reasoning_content_without_request_params() {
    let mut messages = vec![serde_json::json!({
        "role": "assistant",
        "content": "visible answer",
        "reasoning_content": "internal trace",
        "reasoning": { "type": "chain_of_thought" },
        "reasoning_effort": "high",
        "thinking": "draft",
        "reasoning_trace": ["a", "b"],
        "tool_calls": [{
            "id": "call_1",
            "type": "function",
            "function": {
                "name": "execute_command",
                "arguments": "{\"command\":\"ls -la\"}"
            }
        }]
    })];

    sanitize_openai_history_messages(
        &mut messages,
        &ProviderCapabilities {
            supports_thinking: false,
            supports_reasoning: false,
            supports_reasoning_stream: false,
            supports_tool_calls: true,
            supports_tool_openai: true,
            supports_streaming: true,
            supports_response_format: false,
            supports_response_format_json_schema: false,
            supports_json_mode: false,
            accepts_response_format: false,
            accepts_reasoning_param: false,
            supports_vision: false,
            uses_responses_api: false,
            requires_tool_ordering: false,
            thinking_budget: None,
            max_output_tokens: Some(8192),
        },
    );

    // Message-history reasoning_content must survive even when the provider
    // capability map says supports_reasoning=false (DeepSeek flash via Custom).
    assert_eq!(
        messages[0].get("reasoning_content"),
        Some(&serde_json::json!("internal trace"))
    );
    // Request-level / hidden reasoning params stay stripped.
    assert_eq!(messages[0].get("reasoning"), None);
    assert_eq!(messages[0].get("reasoning_effort"), None);
    assert_eq!(messages[0].get("thinking"), None);
    assert_eq!(messages[0].get("reasoning_trace"), None);
    assert_eq!(messages[0]["content"], "visible answer");
    assert_eq!(
        messages[0]["tool_calls"][0]["function"]["name"],
        "execute_command"
    );
}

#[test]
fn preserves_assistant_reasoning_content_for_deepseek_tool_continuation() {
    let messages = vec![
        sample_message("user", "list files"),
        Message {
            role: "assistant".to_string(),
            content: "".to_string(),
            attachments: None,
            tool_calls: Some(vec![ToolCall {
                tool_call_id: "call_1".to_string(),
                name: "execute_command".to_string(),
                arguments: "{\"command\":\"ls -la\"}".to_string(),
                extra_content: None,
            }]),
            tool_call_id: None,
            reasoning: Some("I should list the directory.".to_string()),
        },
        Message {
            role: "user".to_string(),
            content: "__TOOL_RESULT__:call_1:README.md".to_string(),
            attachments: None,
            tool_calls: None,
            tool_call_id: Some("call_1".to_string()),
            reasoning: None,
        },
    ];

    let config = ResolvedProviderConfig {
        provider_id: ProviderId::DeepSeek,
        api_format: super::super::provider_adapter::ApiFormat::OpenAI,
        base_url: "https://api.deepseek.com".to_string(),
        api_key: "token".to_string(),
        model: "deepseek-v4-pro".to_string(),
        capabilities: ProviderCapabilities {
            supports_thinking: false,
            supports_reasoning: true,
            supports_reasoning_stream: true,
            supports_tool_calls: true,
            supports_tool_openai: true,
            supports_streaming: true,
            supports_response_format: false,
            supports_response_format_json_schema: false,
            supports_json_mode: true,
            accepts_response_format: false,
            accepts_reasoning_param: false,
            supports_vision: false,
            uses_responses_api: false,
            requires_tool_ordering: false,
            thinking_budget: None,
            max_output_tokens: Some(8192),
        },
        effort: None,
    };

    let body = build_openai_body(&config, &messages, Some("system"), false, true);
    let history = body["messages"].as_array().expect("messages array");
    let assistant = history
        .iter()
        .find(|message| message.get("role") == Some(&serde_json::json!("assistant")))
        .expect("assistant message");

    assert_eq!(
        assistant.get("reasoning_content"),
        Some(&serde_json::json!("I should list the directory."))
    );
    assert!(assistant.get("tool_calls").is_some());
}

#[test]
fn keeps_assistant_reasoning_content_even_when_supports_reasoning_false() {
    let mut messages = vec![serde_json::json!({
        "role": "assistant",
        "content": null,
        "reasoning_content": "internal trace",
        "tool_calls": [{
            "id": "call_1",
            "type": "function",
            "function": {
                "name": "execute_command",
                "arguments": "{\"command\":\"ls -la\"}"
            }
        }]
    })];

    sanitize_openai_history_messages(
        &mut messages,
        &ProviderCapabilities {
            supports_thinking: false,
            supports_reasoning: false,
            supports_reasoning_stream: false,
            supports_tool_calls: true,
            supports_tool_openai: true,
            supports_streaming: true,
            supports_response_format: false,
            supports_response_format_json_schema: false,
            supports_json_mode: false,
            accepts_response_format: false,
            accepts_reasoning_param: false,
            supports_vision: false,
            uses_responses_api: false,
            requires_tool_ordering: false,
            thinking_budget: None,
            max_output_tokens: Some(8192),
        },
    );

    assert_eq!(
        messages[0].get("reasoning_content"),
        Some(&serde_json::json!("internal trace"))
    );
    assert!(messages[0].get("tool_calls").is_some());
}

#[test]
fn builds_deepseek_openai_body_with_tools_and_tool_choice() {
    let config = ResolvedProviderConfig {
        provider_id: ProviderId::DeepSeek,
        api_format: super::super::provider_adapter::ApiFormat::OpenAI,
        base_url: "https://api.deepseek.com".to_string(),
        api_key: "token".to_string(),
        model: "deepseek-v4-pro".to_string(),
        capabilities: ProviderCapabilities {
            supports_thinking: false,
            supports_reasoning: true,
            supports_reasoning_stream: true,
            supports_tool_calls: true,
            supports_tool_openai: true,
            supports_streaming: true,
            supports_response_format: false,
            supports_response_format_json_schema: false,
            supports_json_mode: true,
            accepts_response_format: false,
            accepts_reasoning_param: false,
            supports_vision: false,
            uses_responses_api: false,
            requires_tool_ordering: false,
            thinking_budget: None,
            max_output_tokens: Some(8192),
        },
        effort: None,
    };

    let body = build_openai_body(
        &config,
        &[sample_message("user", "ping")],
        Some("system"),
        false,
        true,
    );

    assert_eq!(body["tool_choice"], "auto");
    assert!(body["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty()));
    let system_text = body["messages"][0]["content"].as_str().unwrap_or_default();
    assert!(system_text.contains("OpenAI function-calling channel named tool_calls"));
}

#[test]
fn builds_minimax_m3_body_with_reasoning_split() {
    let config = ResolvedProviderConfig::resolve(
        "minimax-m3",
        "token",
        Some("https://api.minimaxi.com/v1"),
        Some(ProviderId::MiniMax),
    );

    let body = build_openai_body(&config, &[sample_message("user", "ping")], None, true, true);

    assert_eq!(body["reasoning_split"], serde_json::json!(true));
}

#[test]
fn builds_openai_body_with_strict_tools_when_supported() {
    let config = ResolvedProviderConfig::resolve("gpt-4o", "sk-test", None, None);

    let body = build_openai_body(
        &config,
        &[sample_message("user", "ping")],
        None,
        false,
        true,
    );

    let tools = body["tools"].as_array().expect("tools array");
    assert!(!tools.is_empty());
    assert!(
        tools
            .iter()
            .all(|tool| tool["function"]["strict"] == serde_json::json!(true)),
        "OpenAI provider should emit strict tool definitions"
    );
}

fn anthropic_thinking_body(model: &str) -> Value {
    let config = crate::claude::provider::ResolvedProviderConfig::resolve(
        model,
        "token",
        None,
        Some(ProviderId::Anthropic),
    );
    let body = build_anthropic_body(&config, &[sample_message("user", "hi")], None, true, true);
    body.get("thinking").cloned().unwrap_or(Value::Null)
}

#[test]
fn anthropic_body_sends_adaptive_thinking_to_models_that_reject_budgets() {
    for model in [
        "claude-opus-5",
        "claude-opus-5-5",
        "claude-sonnet-5",
        "claude-fable-5-1",
        "claude-opus-4-8",
    ] {
        assert_eq!(
            anthropic_thinking_body(model),
            serde_json::json!({ "type": "adaptive", "display": "summarized" }),
            "{model}"
        );
    }
    assert_eq!(
        anthropic_thinking_body("claude-sonnet-4-6"),
        serde_json::json!({ "type": "adaptive" })
    );
}

#[test]
fn anthropic_body_keeps_budget_thinking_for_older_models() {
    let thinking = anthropic_thinking_body("claude-haiku-4-5-20251001");
    assert_eq!(thinking["type"], "enabled");
    assert!(thinking["budget_tokens"].as_u64().is_some());
    assert_eq!(
        anthropic_thinking_body("claude-3-5-sonnet-20241022"),
        Value::Null
    );
}

fn anthropic_output_config(model: &str, effort: Option<&str>) -> Value {
    let mut config = crate::claude::provider::ResolvedProviderConfig::resolve(
        model,
        "token",
        None,
        Some(ProviderId::Anthropic),
    );
    config.effort = effort.map(str::to_string);
    // The environment values are passed in (none): the test does not depend on the process env.
    let body = build_anthropic_body_with(
        &config,
        &[sample_message("user", "hi")],
        None,
        true,
        true,
        None,
        None,
    );
    body.get("output_config").cloned().unwrap_or(Value::Null)
}

fn body_with_budget(
    model: &str,
    effort: Option<&str>,
    provider: ProviderId,
    budget: &str,
) -> Value {
    let mut config = crate::claude::provider::ResolvedProviderConfig::resolve(
        model,
        "token",
        None,
        Some(provider),
    );
    config.effort = effort.map(str::to_string);
    build_anthropic_body_with(
        &config,
        &[sample_message("user", "hi")],
        None,
        true,
        true,
        None,
        Some(budget),
    )
}

#[test]
fn the_built_body_carries_effort_and_task_budget_together() {
    // The wiring, not only the helper: both keys in one output_config.
    let body = body_with_budget(
        "claude-sonnet-5-5",
        Some("low"),
        ProviderId::Anthropic,
        "25000",
    );
    assert_eq!(
        body["output_config"],
        serde_json::json!({"effort": "low", "task_budget": {"type": "tokens", "total": 25000}})
    );
    // A model without task budgets (Sonnet 5), a too-small value: effort alone, no budget.
    let body = body_with_budget(
        "claude-sonnet-5",
        Some("low"),
        ProviderId::Anthropic,
        "25000",
    );
    assert!(body["output_config"].get("task_budget").is_none(), "{body}");
    let body = body_with_budget(
        "claude-sonnet-5-5",
        Some("low"),
        ProviderId::Anthropic,
        "19999",
    );
    assert!(body["output_config"].get("task_budget").is_none(), "{body}");
    // A budget alone (effort not applicable to this model) still creates output_config.
    let body = body_with_budget("claude-opus-4-8", None, ProviderId::Anthropic, "30000");
    assert_eq!(body["output_config"]["task_budget"]["total"], 30000);
}

#[test]
fn pick_effort_prefers_valid_explicit_then_env_then_model_default() {
    // Explicit wins over env and the Sonnet 5.5 default.
    assert_eq!(
        pick_effort(Some("low"), Some("high"), "claude-sonnet-5-5"),
        Some("low".to_string())
    );
    // Invalid explicit falls through to env, then to the default.
    assert_eq!(
        pick_effort(Some("turbo"), Some("high"), "claude-sonnet-5-5"),
        Some("high".to_string())
    );
    assert_eq!(
        pick_effort(Some("turbo"), Some("bogus"), "claude-sonnet-5-5"),
        Some("medium".to_string())
    );
    // Trimmed and case-insensitive.
    assert_eq!(
        pick_effort(Some("  MAX "), None, "claude-opus-5"),
        Some("max".to_string())
    );
    // Sonnet 5.5 default with no overrides; other adaptive models have none.
    assert_eq!(
        pick_effort(None, None, "claude-sonnet-5-5-20261001"),
        Some("medium".to_string())
    );
    assert_eq!(
        pick_effort(None, None, "claude-sonnet-5.5"),
        Some("medium".to_string())
    );
    assert_eq!(pick_effort(None, None, "claude-haiku-5-5"), None);
    assert_eq!(pick_effort(None, None, "claude-opus-5-5"), None);
}

#[test]
fn anthropic_body_sends_effort_from_config_for_adaptive_models_only() {
    assert_eq!(
        anthropic_output_config("claude-sonnet-5-5", Some("low")),
        serde_json::json!({ "effort": "low" })
    );
    // Explicit effort on a model without adaptive thinking is never sent.
    assert_eq!(
        anthropic_output_config("claude-sonnet-4-5", Some("low")),
        Value::Null
    );
}

#[test]
fn anthropic_body_defaults_effort_when_env_is_unset() {
    if std::env::var("PIPISHRIMP_EFFORT").is_ok() {
        return; // the env var would change the expected values
    }
    assert_eq!(
        anthropic_output_config("claude-sonnet-5-5", None),
        serde_json::json!({ "effort": "medium" })
    );
    assert_eq!(
        anthropic_output_config("claude-haiku-5-5", None),
        Value::Null
    );
}

#[test]
fn pick_task_budget_accepts_valid_value_for_supported_anthropic_model() {
    assert_eq!(
        pick_task_budget(Some("25000"), ProviderId::Anthropic, "claude-opus-5"),
        Some(25_000)
    );
    // Trimmed before parsing.
    assert_eq!(
        pick_task_budget(Some("  20000 "), ProviderId::Anthropic, "claude-opus-4-8"),
        Some(20_000)
    );
    for model in [
        "claude-opus-5-5",
        "claude-fable-5",
        "claude-fable-5-1",
        "claude-fable-5-2",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
        "claude-opus-4-7",
    ] {
        assert_eq!(
            pick_task_budget(Some("30000"), ProviderId::Anthropic, model),
            Some(30_000),
            "{model}"
        );
    }
}

#[test]
fn pick_task_budget_rejects_small_or_non_numeric_values() {
    assert_eq!(
        pick_task_budget(None, ProviderId::Anthropic, "claude-opus-5"),
        None
    );
    assert_eq!(
        pick_task_budget(Some("19999"), ProviderId::Anthropic, "claude-opus-5"),
        None
    );
    assert_eq!(
        pick_task_budget(Some("0"), ProviderId::Anthropic, "claude-opus-5"),
        None
    );
    for value in ["", "abc", "25k", "-25000", "25000.5"] {
        assert_eq!(
            pick_task_budget(Some(value), ProviderId::Anthropic, "claude-opus-5"),
            None,
            "{value:?}"
        );
    }
}

#[test]
fn pick_task_budget_rejects_unsupported_models() {
    for model in [
        "claude-sonnet-5",
        "claude-sonnet-4-6",
        "claude-opus-4-6",
        "claude-haiku-4-5-20251001",
        "claude-3-5-sonnet-20241022",
        "claude-fable-5-3",
    ] {
        assert_eq!(
            pick_task_budget(Some("25000"), ProviderId::Anthropic, model),
            None,
            "{model}"
        );
    }
}

#[test]
fn pick_task_budget_rejects_non_anthropic_providers() {
    assert_eq!(
        pick_task_budget(Some("25000"), ProviderId::OpenAI, "claude-opus-5"),
        None
    );
    assert_eq!(
        pick_task_budget(Some("25000"), ProviderId::Custom, "claude-opus-5"),
        None
    );
}

#[test]
fn anthropic_headers_add_task_budget_beta_only_when_enabled() {
    let off = build_anthropic_headers("sk-ant-test", false, false).unwrap();
    assert!(off.get("anthropic-beta").is_none());

    let on = build_anthropic_headers("sk-ant-test", false, true).unwrap();
    assert_eq!(on.get("anthropic-beta").unwrap(), "task-budgets-2026-03-13");
}

#[test]
fn anthropic_headers_combine_thinking_and_task_budget_betas() {
    let both = build_anthropic_headers("sk-ant-test", true, true).unwrap();
    assert_eq!(
        both.get("anthropic-beta").unwrap(),
        "interleaved-thinking-2025-05-14,task-budgets-2026-03-13"
    );
    let thinking_only = build_anthropic_headers("sk-ant-test", true, false).unwrap();
    assert_eq!(
        thinking_only.get("anthropic-beta").unwrap(),
        "interleaved-thinking-2025-05-14"
    );
}

#[test]
fn merge_task_budget_keeps_effort_in_output_config() {
    let mut config = crate::claude::provider::ResolvedProviderConfig::resolve(
        "claude-sonnet-5-5",
        "token",
        None,
        Some(ProviderId::Anthropic),
    );
    config.effort = Some("low".to_string());
    let mut body = build_anthropic_body(&config, &[sample_message("user", "hi")], None, true, true);
    merge_task_budget(&mut body, 25_000);
    assert_eq!(
        body["output_config"],
        serde_json::json!({ "effort": "low", "task_budget": { "type": "tokens", "total": 25000 } })
    );

    // No output_config yet (model without effort): the object is created.
    let mut bare = serde_json::json!({ "model": "claude-haiku-5-5" });
    merge_task_budget(&mut bare, 20_000);
    assert_eq!(
        bare["output_config"],
        serde_json::json!({ "task_budget": { "type": "tokens", "total": 20000 } })
    );
}

fn screenshot() -> crate::claude::message::ImageAttachment {
    crate::claude::message::ImageAttachment {
        id: "shot".to_string(),
        source: "tool".to_string(),
        mime: "image/png".to_string(),
        bytes: 3,
        width: None,
        height: None,
        encoding: "base64".to_string(),
        data: "AAAA".to_string(),
        origPath: None,
        caption: None,
        createdAt: 0,
    }
}

/// assistant calls two tools; the first returns a screenshot; then the user speaks.
fn tool_round_with_screenshot() -> Vec<Message> {
    let call = |id: &str| ToolCall {
        tool_call_id: id.to_string(),
        name: "browser_take_screenshot".to_string(),
        arguments: "{}".to_string(),
        extra_content: None,
    };
    let result = |id: &str, images: bool| Message {
        tool_call_id: Some(id.to_string()),
        attachments: images.then(|| vec![screenshot()]),
        ..sample_message("user", &format!("__TOOL_RESULT__:{id}:Took a screenshot"))
    };
    vec![
        sample_message("user", "look at the page"),
        Message {
            tool_calls: Some(vec![call("t1"), call("t2")]),
            ..sample_message("assistant", "")
        },
        result("t1", true),
        result("t2", false),
        sample_message("user", "and now?"),
    ]
}

#[test]
fn anthropic_tool_results_carry_their_images() {
    let out = format_messages_for_anthropic(&tool_round_with_screenshot());
    let block = &out[2]["content"][0];
    assert_eq!(block["type"], "tool_result");
    assert_eq!(block["tool_use_id"], "t1");
    assert_eq!(block["content"][0]["text"], "Took a screenshot");
    assert_eq!(block["content"][1]["type"], "image");
    assert_eq!(block["content"][1]["source"]["data"], "AAAA");
    assert_eq!(out[3]["content"][0]["content"], "Took a screenshot");
}

#[test]
fn openai_tool_images_follow_the_tool_messages_as_one_user_message() {
    let out = format_messages_for_openai(&tool_round_with_screenshot());
    let roles: Vec<&str> = out.iter().map(|m| m["role"].as_str().unwrap()).collect();
    // Tool messages stay contiguous after the assistant's tool_calls.
    assert_eq!(roles, ["user", "assistant", "tool", "tool", "user", "user"]);
    assert_eq!(out[2]["content"], "Took a screenshot");
    assert_eq!(out[4]["content"][1]["type"], "image_url");
    assert_eq!(
        out[4]["content"][1]["image_url"]["url"],
        "data:image/png;base64,AAAA"
    );
    assert_eq!(out[5]["content"], "and now?");
    // Also when the tool round is the end of the history.
    let mut tail = tool_round_with_screenshot();
    tail.pop();
    let out = format_messages_for_openai(&tail);
    assert_eq!(out.last().unwrap()["content"][1]["type"], "image_url");
}

#[test]
fn models_without_vision_get_a_note_instead_of_tool_images() {
    let deepseek = ResolvedProviderConfig::resolve(
        "deepseek-chat",
        "token",
        Some("https://api.deepseek.com"),
        Some(ProviderId::DeepSeek),
    );
    assert!(!deepseek.capabilities.supports_vision);
    let body = build_openai_body(&deepseek, &tool_round_with_screenshot(), None, false, true);
    let text = body.to_string();
    assert!(!text.contains("image_url"));
    assert!(text.contains("image not shown: this model does not accept images"));

    let openai = ResolvedProviderConfig::resolve(
        "gpt-4.1",
        "token",
        Some("https://api.openai.com/v1"),
        Some(ProviderId::OpenAI),
    );
    let body = build_openai_body(&openai, &tool_round_with_screenshot(), None, false, true);
    assert!(body.to_string().contains("data:image/png;base64,AAAA"));

    let claude = ResolvedProviderConfig::resolve(
        "claude-sonnet-4-5",
        "token",
        Some("https://api.anthropic.com"),
        Some(ProviderId::Anthropic),
    );
    let body = build_anthropic_body(&claude, &tool_round_with_screenshot(), None, false, true);
    assert_eq!(
        body["messages"][2]["content"][0]["content"][1]["type"],
        "image"
    );
}

#[test]
fn mythos_takes_a_task_budget_like_fable() {
    use crate::claude::provider::supports_task_budget;
    for m in [
        "claude-mythos-5",
        "claude-mythos-5-1",
        "claude-mythos-5-2",
        "claude-fable-5-2",
    ] {
        assert!(supports_task_budget(m), "{m}");
    }
    assert!(!supports_task_budget("claude-mythos-6"));
}

fn config_for(base_url: &str, model: &str, hint: &str) -> ResolvedProviderConfig {
    crate::claude::http::resolve_provider_config(
        "test-key",
        model,
        Some(base_url),
        Some(hint),
        Some("openai"),
        None,
    )
}

#[test]
fn openai_itself_takes_max_completion_tokens() {
    let messages = [sample_message("user", "hi")];
    let body = |base: &str, model: &str, hint: &str| {
        build_openai_body(&config_for(base, model, hint), &messages, None, true, true)
    };
    for (base, hint) in [
        ("https://api.openai.com/v1", "openai"),
        ("https://api.openai.com/v1", "custom"),
    ] {
        let out = body(base, "gpt-6.2-sol", hint);
        assert_eq!(out["max_completion_tokens"], 32_768, "{out}");
        assert!(out.get("max_tokens").is_none(), "{out}");
        // an older model keeps its own, lower limit
        let out = body(base, "gpt-4o", hint);
        assert!(out.get("max_tokens").is_none(), "{out}");
        assert!(out.get("max_completion_tokens").is_none(), "{out}");
    }
    let out = body("https://proxy.example.com/v1", "gpt-6.2-sol", "custom");
    assert_eq!(out["max_tokens"], 32_768, "{out}");
}

#[test]
fn text_beside_a_tool_call_stays_in_the_history() {
    let mut messages = tool_round_with_screenshot();
    messages[1].content = "Let me look.".to_string();
    assert_eq!(
        format_messages_for_openai(&messages)[1]["content"],
        "Let me look."
    );
    messages[1].content = " \n".to_string();
    assert!(format_messages_for_openai(&messages)[1]["content"].is_null());
    let anthropic = format_messages_for_anthropic(&messages);
    assert_eq!(anthropic[1]["content"][0]["type"], "tool_use");
}

#[test]
fn thought_signatures_go_back_to_gemini_only() {
    let signed = serde_json::json!({ "google": { "thought_signature": "sig-1" } });
    let gemini = config_for(
        "https://generativelanguage.googleapis.com/v1beta/openai",
        "gemini-3.8-flash",
        "gemini",
    );
    let calls = |config: &ResolvedProviderConfig, messages: &[Message]| {
        let body = build_openai_body(config, messages, None, true, true);
        body["messages"][2]["tool_calls"].clone()
    };

    let mut messages = tool_round_with_screenshot();
    // none stored: the placeholder, on the first call of the step only
    let out = calls(&gemini, &messages);
    assert_eq!(
        out[0]["extra_content"]["google"]["thought_signature"],
        "skip_thought_signature_validator"
    );
    assert!(out[1].get("extra_content").is_none(), "{out}");

    messages[1].tool_calls.as_mut().unwrap()[0].extra_content = Some(signed.clone());
    assert_eq!(calls(&gemini, &messages)[0]["extra_content"], signed);
    let other = config_for("https://api.deepseek.com", "deepseek-chat", "deepseek");
    let out = calls(&other, &messages);
    assert!(out[0].get("extra_content").is_none(), "{out}");
}

#[test]
fn a_small_limit_model_behind_a_proxy_gets_no_output_limit() {
    let messages = [sample_message("user", "hi")];
    for model in ["gpt-4o", "openai/gpt-4o"] {
        let config = config_for("https://proxy.example.com/v1", model, "custom");
        let out = build_openai_body(&config, &messages, None, true, true);
        assert!(out.get("max_tokens").is_none(), "{out}");
        assert!(out.get("max_completion_tokens").is_none(), "{out}");
    }
}

#[test]
fn thinking_is_only_disabled_for_deepseek_like_requests() {
    let messages = [sample_message("user", "hi")];
    let disabled = |base: &str, model: &str| {
        let config = config_for(base, model, "custom");
        build_openai_body(&config, &messages, None, true, true)
            .get("thinking")
            .is_some()
    };
    let proxy = "https://proxy.example.com/v1";
    for model in ["deepseek-v4-pro", "flash", "my-v4", "x-reasoner"] {
        assert!(disabled(proxy, model), "{model}");
    }
    for model in [
        "gemini-3.8-flash",
        "google/gemini-3.8-flash",
        "glm-5.3-flash",
        "step-3.7-flash",
        "qwen3.8-flash",
    ] {
        assert!(!disabled(proxy, model), "{model}");
    }
    for base in [
        "https://generativelanguage.googleapis.com/v1beta/openai",
        "https://open.bigmodel.cn/api/paas/v4",
        "https://api.z.ai/api/paas/v4",
        "https://dashscope.aliyuncs.com/compatible-mode/v1",
    ] {
        assert!(!disabled(base, "renamed-flash"), "{base}");
    }
    assert!(disabled("https://api.deepseek.com/v1", "gpt-flash"));
}
