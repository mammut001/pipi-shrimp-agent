use std::collections::HashMap;
use std::time::Duration;

use crate::events::SharedEventSink;
use once_cell::sync::Lazy;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::claude::composer::normalize_messages;
use crate::claude::message::{ChatResponse, Message, UsageInfo};
use crate::utils::{AppError, AppResult};

use super::{
    apply_allowed_tools_to_body, estimate_request_input_tokens, get_adapter_for_config,
    map_http_status, parse_plain_response, resolve_provider_config, run_with_retry,
    stream_response, ClaudeHttpError, ClaudeHttpTelemetry, ProviderId, DEFAULT_RETRY_POLICY,
};

static CANCEL_TOKENS: Lazy<Mutex<HashMap<String, CancellationToken>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// AUDIT-FIX [fix-2#3] — Default per-request timeout is now 300s for the HTTP
/// client. Per-call timeouts can still be requested by the caller via
/// `send_request_impl` (which is a private helper); for streaming and chat
/// we explicitly use the client default. This avoids a single global 300s
/// timeout that crashes long-running generations.
pub const DEFAULT_HTTP_TIMEOUT_SECS: u64 = 300;

pub fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(DEFAULT_HTTP_TIMEOUT_SECS))
        .build()
        .expect("Failed to build HTTP client")
}

/// Client for streaming replies. No total timeout: a long generation is not a failure, and
/// `stream_response` already ends a stream that goes quiet. Only connecting is bounded here
/// (and waiting for the response headers, in `send_streaming_request`).
pub fn build_streaming_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()
        .expect("Failed to build HTTP client")
}

/// AUDIT-FIX [fix-2#17] — Strip the `key=`, `api_key=`, and `token=` query
/// parameters from a URL before logging. We keep the rest of the URL intact
/// (path, host, port) so operators can still see the endpoint.
pub fn sanitize_url_for_log(url: &str) -> String {
    // AUDIT-FIX [fix-7-pre-url] — Avoid pulling in the `url` crate for this
    // one helper: we only need to filter the query string, not parse the
    // whole URL. The split-on-`?` strategy below is sufficient for the
    // logging use case and removes a build-time dependency.
    let (base, query) = match url.find('?') {
        Some(idx) => (&url[..idx], &url[idx + 1..]),
        None => return url.to_string(),
    };
    let filtered: Vec<&str> = query
        .split('&')
        .filter(|seg| {
            let lower = seg.split('=').next().unwrap_or("").to_ascii_lowercase();
            lower != "key" && lower != "api_key" && lower != "apikey" && lower != "token"
        })
        .collect();
    if filtered.is_empty() {
        base.to_string()
    } else {
        format!("{}?{}", base, filtered.join("&"))
    }
}

async fn post_with_retry(
    client: &reqwest::Client,
    url: &std::sync::Arc<String>,
    headers: &std::sync::Arc<reqwest::header::HeaderMap>,
    body: std::sync::Arc<serde_json::Value>,
    api_key: &str,
) -> Result<reqwest::Response, ClaudeHttpError> {
    run_with_retry(
        |_| {
            let url = std::sync::Arc::clone(url);
            let headers = std::sync::Arc::clone(headers);
            let body = std::sync::Arc::clone(&body);
            async move {
                let response = tokio::time::timeout(
                    Duration::from_secs(DEFAULT_HTTP_TIMEOUT_SECS),
                    client
                        .post((*url).clone())
                        .headers((*headers).clone())
                        .json(&*body)
                        .send(),
                )
                .await
                .map_err(|_| ClaudeHttpError::Timeout { retryable: true })?
                .map_err(ClaudeHttpError::from)?;

                let status = response.status();
                if status.is_success() {
                    Ok(response)
                } else {
                    let retry_after = response
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse::<u64>().ok());
                    let mut body_text = response.text().await.unwrap_or_default();
                    // A gateway may echo the request: no key format is assumed.
                    if api_key.len() >= 8 {
                        body_text = body_text.replace(api_key, "[redacted]");
                    }
                    Err(map_http_status(status.as_u16(), Some(&body_text))
                        .with_retry_after_header(retry_after))
                }
            }
        },
        DEFAULT_RETRY_POLICY,
    )
    .await
}

/// Swap `max_tokens` and `max_completion_tokens` when a refusal asks for it; false when the
/// message is about something else.
fn rename_output_limit(body: &mut serde_json::Value, message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    let Some(record) = body.as_object_mut() else {
        return false;
    };
    let (old, new) = if record.contains_key("max_tokens") {
        ("max_tokens", "max_completion_tokens")
    } else {
        ("max_completion_tokens", "max_tokens")
    };
    // A server that does not know the new name; a value it finds too large is not that.
    let unknown_name = [
        "unsupported",
        "unrecognized",
        "unknown",
        "not supported",
        "extra",
    ]
    .iter()
    .any(|k| message.contains(k));
    if !message.contains("max_completion_tokens") || (new == "max_tokens" && !unknown_name) {
        return false;
    }
    let Some(value) = record.remove(old) else {
        return false;
    };
    record.insert(new.to_string(), value);
    true
}

/// Remove the output limit when a refusal says the model or server allows less; false when the
/// message is about something else (a prompt that is too long on its own, a rename).
fn drop_output_limit(body: &mut serde_json::Value, message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| message.contains(w));
    let too_large = has(&[
        "max_tokens",
        "max_completion_tokens",
        "maximum context length",
    ]) && has(&[
        "too large",
        "at most",
        "exceed",
        "less than or equal",
        "valid range",
        // DashScope: "Range of max_tokens should be [1, 8192]"
        "range of max_",
    ]);
    // "maximum context length is N, however you requested M (.. in the completion)"
    let asked_too_much =
        has(&["maximum context length"]) && has(&["in the completion", "in the output"]);
    let Some(record) = body.as_object_mut() else {
        return false;
    };
    (too_large || asked_too_much)
        && (record.remove("max_tokens").is_some()
            || record.remove("max_completion_tokens").is_some())
}

/// Names of the tools a request body offers.
fn offered_tool_names(body: &serde_json::Value) -> Vec<String> {
    body.get("tools")
        .and_then(|value| value.as_array())
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| {
                    tool.get("function")
                        .and_then(|value| value.get("name"))
                        .or_else(|| tool.get("name"))
                        .and_then(|value| value.as_str())
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
pub async fn send_request_impl(
    client: &reqwest::Client,
    messages: &[Message],
    api_key: &str,
    model: &str,
    base_url: Option<&str>,
    system_prompt: Option<&str>,
    streaming: bool,
    no_tools: bool,
    window: Option<SharedEventSink>,
    session_id: Option<&str>,
    provider_hint: Option<&str>,
    api_format_hint: Option<&str>,
    provider_capabilities: Option<super::ProviderCapabilities>,
    response_format: Option<serde_json::Value>,
    allowed_tools: Option<&[String]>,
    work_dir: Option<&str>,
) -> Result<ChatResponse, ClaudeHttpError> {
    let _ = work_dir;
    let mut config = resolve_provider_config(
        api_key,
        model,
        base_url,
        provider_hint,
        api_format_hint,
        provider_capabilities,
    );
    if config.effort.is_none() {
        config.effort = super::tool_catalog::REQUEST_EFFORT
            .try_with(|e| e.clone())
            .ok()
            .flatten();
    }
    let adapter = get_adapter_for_config(&config);
    let url = adapter.build_url(&config);
    let headers = adapter.build_headers(&config);
    // Both builders always set content-type: an empty map means the key could not be made into a
    // header value (a pasted full-width or invisible character). Say so instead of sending a
    // request without credentials and reporting the provider's 401.
    if headers.is_empty() {
        return Err(ClaudeHttpError::Validation {
            field: "api_key".to_string(),
            message: "the API key contains a character that cannot be sent in an HTTP header (a pasted invisible or full-width character?); enter it again".to_string(),
        });
    }

    // AUDIT-FIX [fix-2#1][fix-2#17] — Never log the API key, not even a
    // prefix/suffix preview, and never log a URL that contains an API key
    // query parameter. We log the key *length* only so operators can sanity
    // check that a key was actually attached.
    #[cfg(debug_assertions)]
    {
        let sanitized_url = sanitize_url_for_log(&url);
        crate::engine_log!(
            "[claude-http] provider={:?} format={:?} url={} api_key_len={} provider_hint={:?} format_hint={:?}",
            config.provider_id, config.api_format, sanitized_url, config.api_key.len(), provider_hint, api_format_hint
        );
        for (name, _value) in headers.iter() {
            if name == "authorization" || name == "x-api-key" {
                crate::engine_log!("[claude-http]   header {} set (value redacted)", name);
            }
        }
    }
    let mut body = if streaming {
        adapter.build_stream_body(&config, messages, system_prompt, no_tools)
    } else {
        adapter.build_body(&config, messages, system_prompt, no_tools)
    };
    if let Some(record) = body.as_object_mut() {
        if !config.capabilities.accepts_reasoning_param {
            record.remove("reasoning");
            record.remove("reasoning_effort");
        }
    }
    if body.get("tools").is_some() {
        if !config.capabilities.supports_tool_calls
            || (config.api_format == super::ApiFormat::OpenAI
                && !config.capabilities.supports_tool_openai)
        {
            if let Some(record) = body.as_object_mut() {
                record.remove("tools");
                record.remove("tool_choice");
            }
        } else {
            apply_allowed_tools_to_body(&mut body, allowed_tools);
            let has_tools = body
                .get("tools")
                .and_then(|value| value.as_array())
                .map(|tools| !tools.is_empty())
                .unwrap_or(false);

            if !has_tools {
                if let Some(record) = body.as_object_mut() {
                    record.remove("tools");
                    record.remove("tool_choice");
                }
            }
        }
    }
    // Request-scoped extra tool definitions (tools defined by the caller, not in the catalog).
    if !no_tools
        && config.capabilities.supports_tool_calls
        && (config.api_format != super::ApiFormat::OpenAI
            || config.capabilities.supports_tool_openai)
    {
        if let Ok(extras) = super::tool_catalog::EXTRA_TOOLS.try_with(|e| e.clone()) {
            if !extras.is_empty() {
                let openai = config.api_format == super::ApiFormat::OpenAI;
                if super::tool_catalog::append_extra_tools(&mut body, &extras, openai) > 0
                    && openai
                    && body.get("tool_choice").is_none()
                {
                    body["tool_choice"] = serde_json::json!("auto");
                }
            }
        }
    }
    if config.api_format == super::ApiFormat::OpenAI && config.capabilities.accepts_response_format
    {
        if let Some(response_format) = response_format {
            body["response_format"] = response_format;
        }
    }
    #[cfg(debug_assertions)]
    {
        let tool_names = offered_tool_names(&body);

        crate::engine_log!(
            "[claude-http] request_summary={}",
            serde_json::json!({
                "provider": provider_label(config.provider_id),
                "model": config.model,
                "hasTools": !tool_names.is_empty(),
                "toolNames": tool_names,
                "tool_choice": body.get("tool_choice").cloned().unwrap_or(serde_json::Value::Null),
                "hasResponseFormat": body.get("response_format").is_some(),
                "hasReasoningParam": body.get("reasoning").is_some() || body.get("reasoning_effort").is_some(),
                "messageCount": body.get("messages").and_then(|value| value.as_array()).map(|messages| messages.len()).unwrap_or(0),
            })
        );
    }
    let estimated_input =
        estimate_request_input_tokens(config.provider_id, messages, system_prompt);
    let telemetry = ClaudeHttpTelemetry::start(provider_label(config.provider_id), model, &url);

    // AUDIT-FIX [fix-2#4][fix-2#9] — Share the request body across retries
    // via `Arc<serde_json::Value>` so each retry attempt clones the Arc
    // (O(1)) rather than deep-cloning the entire JSON payload.
    let mut body = std::sync::Arc::new(body);
    let url = std::sync::Arc::new(url);
    let headers = std::sync::Arc::new(headers);

    let api_key = config.api_key.trim();
    let post = |body| post_with_retry(client, &url, &headers, body, api_key);
    let mut response = post(std::sync::Arc::clone(&body)).await;
    // Azure and proxies differ in which name of the output limit they take.
    let renamed = match &response {
        Err(ClaudeHttpError::Validation { message, .. }) => {
            config.api_format == super::ApiFormat::OpenAI
                && rename_output_limit(std::sync::Arc::make_mut(&mut body), message)
        }
        _ => false,
    };
    if renamed {
        response = post(std::sync::Arc::clone(&body)).await;
    }
    // Then, once, a value the model or server finds too large (Azure may first ask for the rename).
    let dropped = match &response {
        Err(ClaudeHttpError::Validation { message, .. }) => {
            config.api_format == super::ApiFormat::OpenAI
                && drop_output_limit(std::sync::Arc::make_mut(&mut body), message)
        }
        _ => false,
    };
    if dropped {
        response = post(std::sync::Arc::clone(&body)).await;
    }

    let response = match response {
        Ok(response) => response,
        Err(error) => {
            #[cfg(debug_assertions)]
            crate::engine_log!("[claude-http] {:?}", telemetry.finish_error(&error));
            return Err(error);
        }
    };

    let result = if streaming {
        let stream = stream_response(
            response,
            &config,
            window,
            estimated_input,
            session_id.map(|value| value.to_string()),
            no_tools,
        );
        super::adapters::OFFERED_TOOLS
            .scope(offered_tool_names(&body), stream)
            .await
            .map_err(|error| map_app_error(provider_label(config.provider_id), error))
    } else {
        let value: serde_json::Value = response.json().await.map_err(ClaudeHttpError::from)?;
        parse_plain_response(value, &config)
            .map_err(|error| map_app_error(provider_label(config.provider_id), error))
    };

    #[cfg(debug_assertions)]
    match &result {
        Ok(_) => crate::engine_log!("[claude-http] {:?}", telemetry.finish_success()),
        Err(error) => crate::engine_log!("[claude-http] {:?}", telemetry.finish_error(error)),
    }

    result
}

#[allow(clippy::too_many_arguments)]
pub async fn send_streaming_request(
    client: &reqwest::Client,
    messages: &[Message],
    api_key: &str,
    model: &str,
    base_url: Option<&str>,
    system_prompt: Option<&str>,
    no_tools: bool,
    window: SharedEventSink,
    session_id: &str,
    provider_hint: Option<&str>,
    api_format_hint: Option<&str>,
    provider_capabilities: Option<super::ProviderCapabilities>,
    response_format: Option<serde_json::Value>,
    allowed_tools: Option<&[String]>,
    work_dir: Option<&str>,
) -> Result<ChatResponse, ClaudeHttpError> {
    let cancel_token = CancellationToken::new();
    {
        // AUDIT-FIX [fix-2#16] — Use scoped locking so the guard is
        // definitely dropped before we go into `tokio::select!`, even if a
        // panic happens between insert and select.
        let mut tokens_guard = CANCEL_TOKENS.lock().await;
        tokens_guard.insert(session_id.to_string(), cancel_token.clone());
    }

    // AUDIT-FIX [fix-2#2] — Wrap the entire request in a guard struct that
    // *always* removes the entry from `CANCEL_TOKENS` on drop (success,
    // cancellation, panic, or early return). Previously a panic inside
    // `send_request_impl` would leave the cancel token in the map forever,
    // leaking a `HashMap` slot per session.
    struct CancelGuard<'a> {
        session_id: &'a str,
    }
    impl<'a> Drop for CancelGuard<'a> {
        fn drop(&mut self) {
            let session_id = self.session_id.to_string();
            // Best-effort sync cleanup; if the runtime is shutting down we
            // simply leak the slot — preferable to blocking Drop.
            if let Ok(mut tokens_guard) = CANCEL_TOKENS.try_lock() {
                tokens_guard.remove(&session_id);
            }
        }
    }
    let _cancel_guard = CancelGuard { session_id };

    let result = tokio::select! {
        _ = cancel_token.cancelled() => Ok(empty_response()),
        response = send_request_impl(
            client,
            messages,
            api_key,
            model,
            base_url,
            system_prompt,
            true,
            no_tools,
            Some(window),
            Some(session_id),
            provider_hint,
            api_format_hint,
            provider_capabilities,
            response_format,
            allowed_tools,
            work_dir,
        ) => response,
    };

    result
}

pub async fn stop_current_request(session_id: Option<String>) -> AppResult<()> {
    let mut tokens_guard = CANCEL_TOKENS.lock().await;
    if let Some(session_id) = session_id {
        if let Some(token) = tokens_guard.remove(&session_id) {
            token.cancel();
        }
    } else {
        for (_, token) in tokens_guard.drain() {
            token.cancel();
        }
    }
    Ok(())
}

#[allow(dead_code)]
pub async fn has_running_request(session_id: Option<&str>) -> bool {
    let tokens_guard = CANCEL_TOKENS.lock().await;
    match session_id {
        Some(session_id) => tokens_guard.contains_key(session_id),
        None => !tokens_guard.is_empty(),
    }
}

pub fn validate_messages(messages: Vec<Message>, surface: &str) -> AppResult<Vec<Message>> {
    let (normalized, validation) = normalize_messages(&messages);
    if !validation.errors.is_empty() {
        return Err(AppError::InvalidInput(format!(
            "Message validation failed: {}",
            validation.errors.join(", ")
        )));
    }

    // AUDIT-FIX — `normalize_messages` only *warns* on unclosed tool calls
    // (an assistant message with tool_calls but no matching tool results).
    // Sending such a sequence to the API causes a provider 400 / protocol
    // error, which surfaces as an opaque "Chat request failed". Promote the
    // unclosed-tool-call warning to a hard error so the caller gets a clear,
    // actionable message instead. Other warnings stay non-fatal.
    let unclosed: Vec<&String> = validation
        .warnings
        .iter()
        .filter(|w| w.contains("Unclosed tool calls"))
        .collect();
    if !unclosed.is_empty() {
        return Err(AppError::InvalidInput(format!(
            "Message validation failed: {}",
            unclosed
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }

    if !validation.warnings.is_empty() {
        crate::engine_log!(
            "[{}] Validation warnings: {:?}",
            surface,
            validation.warnings
        );
    }

    Ok(normalized)
}

pub fn empty_response() -> ChatResponse {
    ChatResponse {
        content: String::new(),
        artifacts: Vec::new(),
        model: String::new(),
        usage: UsageInfo {
            input_tokens: 0,
            output_tokens: 0,
            ..Default::default()
        },
        tool_calls: Vec::new(),
        finish_reason: None,
        truncated: false,
    }
    .with_finish(Some("cancelled".to_string()))
}

fn provider_label(provider_id: ProviderId) -> &'static str {
    match provider_id {
        ProviderId::Anthropic => "anthropic",
        ProviderId::OpenAI => "openai",
        ProviderId::MiniMax => "minimax",
        ProviderId::Gemini => "gemini",
        ProviderId::DeepSeek => "deepseek",
        ProviderId::Custom => "custom",
    }
}

fn map_app_error(provider: &str, error: AppError) -> ClaudeHttpError {
    match error.code.as_str() {
        "config_error" => ClaudeHttpError::Auth {
            provider_message: Some(error.message),
        },
        "invalid_input" => ClaudeHttpError::Validation {
            field: "request".to_string(),
            message: error.message,
        },
        "process_error" | "file_error" | "internal_error" | "not_found" | "security_error" => {
            ClaudeHttpError::Provider {
                provider: provider.to_string(),
                message: error.message,
            }
        }
        _ => ClaudeHttpError::Provider {
            provider: provider.to_string(),
            message: error.message,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_app_errors_into_http_errors() {
        assert!(matches!(
            map_app_error("anthropic", AppError::ConfigError("bad key".to_string())),
            ClaudeHttpError::Auth { .. }
        ));
        assert!(matches!(
            map_app_error("openai", AppError::InvalidInput("bad request".to_string())),
            ClaudeHttpError::Validation { .. }
        ));
    }

    #[test]
    fn creates_empty_response_for_cancelled_requests() {
        let response = empty_response();
        assert!(response.content.is_empty());
        assert_eq!(response.usage.input_tokens, 0);
        assert!(response.tool_calls.is_empty());
    }

    #[test]
    fn validate_messages_rejects_unclosed_tool_calls() {
        use crate::claude::message::ToolCall;
        let assistant_with_tools = Message {
            role: "assistant".to_string(),
            content: String::new(),
            attachments: None,
            tool_calls: Some(vec![ToolCall {
                tool_call_id: "call_1".to_string(),
                name: "read_file".to_string(),
                arguments: "{}".to_string(),
                extra_content: None,
            }]),
            tool_call_id: None,
            reasoning: None,
        };
        // No matching tool result follows → unclosed tool call.
        let messages = vec![assistant_with_tools];

        let result = validate_messages(messages, "test");
        assert!(
            result.is_err(),
            "unclosed tool calls must be rejected before hitting the provider"
        );
        let err = result.unwrap_err();
        assert!(err.message.contains("Unclosed tool calls"));
    }

    #[test]
    fn validate_messages_accepts_closed_tool_chain() {
        use crate::claude::message::ToolCall;
        let assistant_with_tools = Message {
            role: "assistant".to_string(),
            content: String::new(),
            attachments: None,
            tool_calls: Some(vec![ToolCall {
                tool_call_id: "call_1".to_string(),
                name: "read_file".to_string(),
                arguments: "{}".to_string(),
                extra_content: None,
            }]),
            tool_call_id: None,
            reasoning: None,
        };
        let tool_result = Message {
            role: "user".to_string(),
            content: "__TOOL_RESULT__:call_1:file contents".to_string(),
            attachments: None,
            tool_calls: None,
            tool_call_id: Some("call_1".to_string()),
            reasoning: None,
        };
        let messages = vec![assistant_with_tools, tool_result];
        assert!(validate_messages(messages, "test").is_ok());
    }

    #[test]
    fn the_output_limit_is_dropped_only_when_it_is_too_large() {
        for message in [
            "max_tokens is too large: 32768. This model supports at most 16384 completion tokens",
            "This model's maximum context length is 32768 tokens. However, you requested 33000 \
             tokens (232 in the messages, 32768 in the completion).",
            "<400> InternalError.Algo.InvalidParameter: Range of max_tokens should be [1, 8192]",
        ] {
            let mut body = serde_json::json!({ "max_tokens": 32768 });
            assert!(drop_output_limit(&mut body, message), "{message}");
            assert_eq!(body, serde_json::json!({}));
            assert!(!drop_output_limit(&mut body, message), "nothing left");
        }
        for message in [
            "prompt is too long: 210000 tokens > 200000 maximum",
            "This model's maximum context length is 8192 tokens. However, your messages resulted \
             in 9000 tokens.",
            "Unsupported parameter: 'max_tokens'. Use 'max_completion_tokens' instead",
            "<400> InternalError.Algo.InvalidParameter: Range of input length should be [1, 30720]",
        ] {
            let mut body = serde_json::json!({ "max_tokens": 32768 });
            assert!(!drop_output_limit(&mut body, message), "{message}");
        }
    }

    #[tokio::test]
    async fn a_too_large_output_limit_is_renamed_then_dropped() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let refusal = |m: &str| {
            ResponseTemplate::new(400).set_body_json(serde_json::json!({"error": {"message": m}}))
        };
        Mock::given(method("POST"))
            .respond_with(refusal(
                "Unsupported parameter: 'max_tokens'. Use 'max_completion_tokens' instead",
            ))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(refusal("max_completion_tokens is too large: 32768"))
            .up_to_n_times(1)
            .with_priority(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}]
            })))
            .with_priority(3)
            .mount(&server)
            .await;
        let response = send_request_impl(
            &build_http_client(),
            &[],
            "test-key",
            "some-model",
            Some(&server.uri()),
            None,
            false,
            true,
            None,
            None,
            Some("custom"),
            Some("openai"),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(response.content, "ok");
        let sent = server.received_requests().await.unwrap();
        assert_eq!(sent.len(), 3);
        let last: serde_json::Value = serde_json::from_slice(&sent[2].body).unwrap();
        assert!(last.get("max_tokens").is_none(), "{last}");
        assert!(last.get("max_completion_tokens").is_none(), "{last}");
    }

    #[test]
    fn the_output_limit_is_renamed_when_the_refusal_asks_for_it() {
        let asks = "Unsupported parameter: 'max_tokens'. Use 'max_completion_tokens' instead";
        let mut body = serde_json::json!({ "max_tokens": 10 });
        assert!(rename_output_limit(&mut body, asks));
        assert_eq!(body, serde_json::json!({ "max_completion_tokens": 10 }));
        assert!(rename_output_limit(
            &mut body,
            "Unrecognized request argument: max_completion_tokens"
        ));
        assert_eq!(body, serde_json::json!({ "max_tokens": 10 }));

        let mut body = serde_json::json!({ "max_completion_tokens": 10 });
        assert!(!rename_output_limit(
            &mut body,
            "max_completion_tokens is too large"
        ));
        assert!(!rename_output_limit(&mut body, "bad request"));
    }
}
