use crate::claude::message::{ChatResponse, ErrorResponse, Message, ToolCall, UsageInfo};
use crate::claude::provider::{ApiFormat, ProviderId, ResolvedProviderConfig};
use crate::utils::{AppError, AppResult};

use super::super::request_builder;
use super::{
    default_empty_tool_arguments, detect_artifacts, is_output_limit, output_limit_error,
    ProviderAdapter, StreamContext, StreamEvent,
};

pub struct AnthropicAdapter;

impl Default for AnthropicAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl AnthropicAdapter {
    pub fn new() -> Self {
        Self
    }
}

impl ProviderAdapter for AnthropicAdapter {
    fn provider_id(&self) -> ProviderId {
        ProviderId::Anthropic
    }

    fn api_format(&self) -> ApiFormat {
        ApiFormat::Anthropic
    }

    fn build_url(&self, config: &ResolvedProviderConfig) -> String {
        request_builder::build_anthropic_url(&config.base_url)
    }

    fn build_headers(&self, config: &ResolvedProviderConfig) -> reqwest::header::HeaderMap {
        request_builder::build_anthropic_headers(
            &config.api_key,
            config.capabilities.supports_thinking,
            request_builder::task_budget_tokens(config).is_some(),
        )
        .unwrap_or_default()
    }

    fn build_body(
        &self,
        config: &ResolvedProviderConfig,
        messages: &[Message],
        system_prompt: Option<&str>,
        no_tools: bool,
    ) -> serde_json::Value {
        request_builder::build_anthropic_body(config, messages, system_prompt, no_tools, false)
    }

    fn build_stream_body(
        &self,
        config: &ResolvedProviderConfig,
        messages: &[Message],
        system_prompt: Option<&str>,
        no_tools: bool,
    ) -> serde_json::Value {
        request_builder::build_anthropic_body(config, messages, system_prompt, no_tools, true)
    }

    fn parse_response(
        &self,
        body: serde_json::Value,
        config: &ResolvedProviderConfig,
    ) -> AppResult<ChatResponse> {
        if let Ok(error_resp) = serde_json::from_value::<ErrorResponse>(body.clone()) {
            return Err(AppError::InternalError(format!(
                "Claude API error: {} ({})",
                error_resp.error, error_resp.code
            )));
        }

        let content = body["content"]
            .as_array()
            .and_then(|arr| arr.iter().find(|c| c["type"] == "text"))
            .and_then(|c| c.get("text"))
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();

        let model_name = body["model"].as_str().unwrap_or(&config.model).to_string();

        let usage = UsageInfo {
            input_tokens: prompt_tokens(&body["usage"]),
            output_tokens: body["usage"]["output_tokens"].as_i64().unwrap_or(0) as i32,
            cache_read_tokens: cache_read_tokens(&body["usage"]),
            cache_write_tokens: cache_write_tokens(&body["usage"]),
            cache_write_1h_tokens: cache_write_1h_tokens(&body["usage"]),
        };

        let mut tool_calls = Vec::new();
        if let Some(content_arr) = body["content"].as_array() {
            for block in content_arr {
                if block["type"] == "tool_use" {
                    tool_calls.push(ToolCall {
                        tool_call_id: block["id"].as_str().unwrap_or("").to_string(),
                        name: block["name"].as_str().unwrap_or("").to_string(),
                        arguments: serde_json::to_string(&block["input"]).unwrap_or_default(),
                        extra_content: None,
                    });
                }
            }
        }

        let artifacts = detect_artifacts(&content);

        let finish_reason = body
            .get("stop_reason")
            .and_then(|value| value.as_str())
            .map(|value| value.to_string());

        Ok(ChatResponse {
            content,
            artifacts,
            model: model_name,
            usage,
            tool_calls,
            finish_reason: None,
            truncated: false,
        }
        .with_finish(finish_reason))
    }

    fn parse_stream_chunk(
        &self,
        data: &str,
        ctx: &mut StreamContext,
    ) -> AppResult<Vec<StreamEvent>> {
        let mut events = Vec::new();
        let json: serde_json::Value = serde_json::from_str(data)
            .map_err(|error| AppError::InternalError(format!("Parse error: {}", error)))?;

        let event_type = json
            .get("type")
            .and_then(|value| value.as_str())
            .unwrap_or("");

        #[allow(unreachable_patterns)]
        match event_type {
            // Real input usage (estimates only when a compatible endpoint sends none).
            "message_start" => {
                if let Some(usage) = json.pointer("/message/usage") {
                    log_raw_usage(
                        "start",
                        usage,
                        json.pointer("/message/model").and_then(|m| m.as_str()),
                    );
                    ctx.usage.input_tokens = prompt_tokens(usage);
                    ctx.usage.cache_read_tokens = cache_read_tokens(usage);
                    ctx.usage.cache_write_tokens = cache_write_tokens(usage);
                    ctx.usage.cache_write_1h_tokens = cache_write_1h_tokens(usage);
                    // Reported now too: a cancel during the reply leaves no later chance.
                    ctx.emit_usage();
                }
            }
            "content_block_delta" => {
                if let Some(delta) = json.get("delta") {
                    if delta.get("type").and_then(|value| value.as_str())
                        == Some("input_json_delta")
                    {
                        if let Some(arg_text) =
                            delta.get("partial_json").and_then(|value| value.as_str())
                        {
                            if let Some(last) = ctx.tool_calls.last_mut() {
                                last.arguments.push_str(arg_text);
                            }
                        }
                    } else {
                        if let Some(text) = delta.get("text").and_then(|value| value.as_str()) {
                            ctx.content.push_str(text);
                            ctx.emit_token(text);
                            events.push(StreamEvent::Token(text.to_string()));
                        }

                        if let Some(thinking) =
                            delta.get("thinking").and_then(|value| value.as_str())
                        {
                            ctx.reasoning.push_str(thinking);
                            ctx.emit_reasoning(thinking);
                            events.push(StreamEvent::Reasoning(thinking.to_string()));
                        }
                    }
                }
            }
            "content_block_start" => {
                ctx.blank_call = false;
                if let Some(content_block) = json.get("content_block") {
                    if content_block["type"] == "tool_use" {
                        let id = content_block["id"].as_str().unwrap_or("").to_string();
                        let name = content_block["name"].as_str().unwrap_or("").to_string();

                        ctx.tool_calls.push(ToolCall {
                            tool_call_id: id,
                            name,
                            arguments: initial_tool_arguments(content_block.get("input")),
                            extra_content: None,
                        });
                    }
                }
            }
            "content_block_stop" => {
                let pending = &ctx.tool_calls[ctx.emitted_tool_calls..];
                // Half-written JSON is judged later: `message_delta` says whether the output
                // limit cut it.
                let garbled = pending.iter().any(|c| {
                    !c.arguments.trim().is_empty()
                        && serde_json::from_str::<serde_json::Value>(&c.arguments).is_err()
                });
                if garbled {
                    ctx.garbled_call = true;
                } else {
                    ctx.blank_call |= pending.iter().any(|c| c.arguments.trim().is_empty());
                    default_empty_tool_arguments(ctx);
                    events.extend(ctx.emit_pending_tool_calls()?);
                }
            }
            "message_delta" => {
                if let Some(usage) = json.get("usage") {
                    log_raw_usage("delta", usage, None);
                    let prompt = prompt_tokens(usage);
                    if prompt > 0 {
                        ctx.usage.input_tokens = prompt;
                        ctx.usage.cache_read_tokens = cache_read_tokens(usage);
                        ctx.usage.cache_write_tokens = cache_write_tokens(usage);
                        // Only when this event carries the split (else keep message_start's).
                        if usage.get("cache_creation").is_some_and(|v| v.is_object()) {
                            ctx.usage.cache_write_1h_tokens = cache_write_1h_tokens(usage);
                        }
                    }
                    ctx.usage.output_tokens = usage["output_tokens"].as_i64().unwrap_or(0) as i32;
                    ctx.emit_usage();
                }
                if let Some(stop_reason) = json
                    .get("delta")
                    .and_then(|delta| delta.get("stop_reason"))
                    .and_then(|value| value.as_str())
                {
                    ctx.finish_reason = Some(stop_reason.to_string());
                }
            }
            "message_stop" => {
                if ctx.has_unfinalized_tool_calls()
                    && !is_output_limit(ctx.finish_reason.as_deref())
                {
                    default_empty_tool_arguments(ctx);
                    events.extend(ctx.emit_pending_tool_calls()?);
                }
                if ctx.finish_reason.is_none() {
                    ctx.finish_reason = Some("message_stop".to_string());
                }
                events.push(StreamEvent::Done);
            }
            // An error sent inside a 200 stream (`overloaded_error`, ...): it ends the answer and
            // must not read as an empty but complete one.
            "error" => {
                let e = &json["error"];
                let kind = e["type"].as_str().unwrap_or("error");
                let message = e["message"]
                    .as_str()
                    .unwrap_or("the provider ended the stream");
                events.push(StreamEvent::Error(format!("{kind}: {message}")));
            }
            _ => {}
        }

        Ok(events)
    }

    fn finalize_stream(
        &self,
        mut ctx: StreamContext,
        _config: &ResolvedProviderConfig,
    ) -> AppResult<ChatResponse> {
        if is_output_limit(ctx.finish_reason.as_deref())
            && (ctx.blank_call || ctx.has_unfinalized_tool_calls())
        {
            ctx.emit_usage_on_failure();
            return Err(output_limit_error());
        }
        default_empty_tool_arguments(&mut ctx);
        let emitted = ctx.emit_pending_tool_calls();
        // A finished block with broken JSON is asked for again, also when the stream then ends early.
        if ctx.finish_reason.is_some() || ctx.garbled_call {
            emitted?;
        }
        let artifacts = detect_artifacts(&ctx.content);

        if ctx.finish_reason.is_none() {
            // Send the latest provider-reported total before filling in estimates below.
            ctx.emit_usage_on_failure();
        }

        if ctx.usage.input_tokens == 0 {
            ctx.usage.input_tokens = ctx.estimated_input;
        }

        if ctx.usage.output_tokens == 0 {
            ctx.usage.output_tokens = crate::utils::token::estimate_tokens(&ctx.content)
                + crate::utils::token::estimate_tokens(&ctx.reasoning);
        }

        Ok(ChatResponse {
            content: ctx.content,
            artifacts,
            model: ctx.model,
            usage: ctx.usage,
            tool_calls: ctx.tool_calls,
            finish_reason: None,
            truncated: false,
        }
        .with_finish(ctx.finish_reason))
    }
}

/// Everything the model read: with prompt caching `input_tokens` counts only the part after
/// the last cache breakpoint, the cached part is reported separately.
/// The part of the prompt served from the cache.
/// Debugging aid (`PIPISHRIMP_USAGE_LOG=<file>`): one JSON line per usage object the API sends,
/// exactly as received (plain input, cache writes and reads, output, thinking), so what a request
/// really cost can be read off without going through our own accounting. The `start` line names
/// the model that answered (worker agents may use another model than the session).
fn log_raw_usage(kind: &str, usage: &serde_json::Value, model: Option<&str>) {
    use std::io::Write;
    let Ok(path) = std::env::var("PIPISHRIMP_USAGE_LOG") else {
        return;
    };
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let mut line = serde_json::json!({"t": t, "kind": kind, "usage": usage});
        if let Some(m) = model {
            line["model"] = serde_json::json!(m);
        }
        let _ = writeln!(f, "{line}");
    }
}

pub(crate) fn cache_read_tokens(usage: &serde_json::Value) -> i32 {
    usage["cache_read_input_tokens"].as_i64().unwrap_or(0) as i32
}

/// One-hour cache writes (`cache_creation.ephemeral_1h_input_tokens`; 0 when not reported).
pub(crate) fn cache_write_1h_tokens(usage: &serde_json::Value) -> i32 {
    usage["cache_creation"]["ephemeral_1h_input_tokens"]
        .as_i64()
        .unwrap_or(0) as i32
}

pub(crate) fn cache_write_tokens(usage: &serde_json::Value) -> i32 {
    usage["cache_creation_input_tokens"].as_i64().unwrap_or(0) as i32
}

pub(crate) fn prompt_tokens(usage: &serde_json::Value) -> i32 {
    [
        "input_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ]
    .iter()
    .map(|k| usage[*k].as_i64().unwrap_or(0))
    .sum::<i64>() as i32
}

/// Streamed `tool_use` blocks open with an `input: {}` placeholder and then
/// send the real arguments as `input_json_delta` fragments. Seeding the
/// arguments with that placeholder made the fragments append after it
/// (`{}{"path":...}`), so only a non-empty start `input` is kept.
fn initial_tool_arguments(input: Option<&serde_json::Value>) -> String {
    match input {
        Some(serde_json::Value::Object(map)) if !map.is_empty() => {
            serde_json::to_string(map).unwrap_or_default()
        }
        Some(serde_json::Value::String(text)) => text.clone(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn cache_write_is_read_from_the_usage_object() {
        let u = serde_json::json!({
            "input_tokens": 4,
            "cache_creation_input_tokens": 700,
            "cache_read_input_tokens": 2445,
            "output_tokens": 9
        });
        assert_eq!(cache_write_tokens(&u), 700);
        assert_eq!(cache_read_tokens(&u), 2445);
        // the whole prompt is the three input classes together
        assert_eq!(prompt_tokens(&u), 4 + 700 + 2445);
        assert_eq!(cache_write_tokens(&serde_json::json!({})), 0);
    }
}
