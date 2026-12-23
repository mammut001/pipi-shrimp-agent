use crate::claude::message::{Artifact, ChatResponse, Message, ToolCall, UsageInfo};
use crate::claude::provider::{ApiFormat, ProviderId, ResolvedProviderConfig};
use crate::events::SharedEventSink;
use crate::utils::{AppError, AppResult};
use serde::{Deserialize, Serialize};

mod anthropic;
mod openai;

pub use anthropic::AnthropicAdapter;
pub use openai::OpenAIAdapter;

tokio::task_local! {
    /// Names of the tools the current request offers. Unset: not known.
    pub(crate) static OFFERED_TOOLS: Vec<String>;
}

/// Unified streaming events emitted to frontend.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum StreamEvent {
    Token(String),
    Reasoning(String),
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
    ToolCallComplete {
        id: String,
        name: String,
    },
    Artifact(Artifact),
    Usage {
        input_tokens: i32,
        output_tokens: i32,
    },
    Error(String),
    Done,
}

/// Context for streaming responses.
#[derive(Debug)]
pub struct StreamContext {
    pub estimated_input: i32,
    pub window: Option<SharedEventSink>,
    pub content: String,
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    #[allow(dead_code)]
    pub artifacts: Vec<Artifact>,
    pub usage: UsageInfo,
    pub model: String,
    pub session_id: Option<String>,
    pub in_think_tag: bool,
    pub emitted_tool_calls: usize,
    pub no_tools: bool,
    /// Last provider finish/stop reason observed while parsing the stream.
    pub finish_reason: Option<String>,
    /// The last content block was a tool call that got no arguments (Anthropic).
    pub blank_call: bool,
    /// A finished tool call block held broken JSON.
    pub garbled_call: bool,
    /// A provider usage object was seen. The input estimate alone is not usage.
    pub saw_provider_usage: bool,
}

impl StreamContext {
    pub fn new(
        estimated_input: i32,
        window: Option<SharedEventSink>,
        session_id: Option<String>,
    ) -> Self {
        Self::new_with_no_tools(estimated_input, window, session_id, false)
    }

    pub fn new_with_no_tools(
        estimated_input: i32,
        window: Option<SharedEventSink>,
        session_id: Option<String>,
        no_tools: bool,
    ) -> Self {
        Self {
            estimated_input,
            window,
            content: String::new(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            artifacts: Vec::new(),
            usage: UsageInfo {
                input_tokens: estimated_input,
                output_tokens: 0,
                ..Default::default()
            },
            model: String::new(),
            session_id,
            in_think_tag: false,
            emitted_tool_calls: 0,
            no_tools,
            finish_reason: None,
            blank_call: false,
            garbled_call: false,
            saw_provider_usage: false,
        }
    }

    /// Remember that this SSE payload carried a provider usage object.
    pub fn note_reported_usage(&mut self, data: &str) {
        if self.saw_provider_usage || !data.contains("\"usage\"") {
            return;
        }
        if chunk_reports_usage(data) {
            self.saw_provider_usage = true;
        }
    }

    pub fn emit_token(&self, content: &str) {
        if let Some(ref window) = self.window {
            let payload = serde_json::json!({
                "session_id": self.session_id.clone().unwrap_or_default(),
                "content": content,
            });
            window.emit("claude-token", payload);
        }
    }

    pub fn emit_reasoning(&self, content: &str) {
        if let Some(ref window) = self.window {
            let payload = serde_json::json!({
                "session_id": self.session_id.clone().unwrap_or_default(),
                "content": content,
            });
            window.emit("claude-reasoning", payload);
        }
    }

    pub fn emit_tool_use(&self, tool_call_id: &str, name: &str, arguments: &str) {
        if let Some(ref window) = self.window {
            let payload = serde_json::json!({
                "session_id": self.session_id.clone().unwrap_or_default(),
                "tool_call_id": tool_call_id,
                "name": name,
                "arguments": arguments,
            });
            window.emit("claude-tool-use", payload);
        }
    }

    pub fn emit_usage(&mut self) {
        // Emit the current total on every usage chunk so the listener keeps the latest one.
        if let Some(ref window) = self.window {
            let payload = serde_json::json!({
                "session_id": self.session_id.clone().unwrap_or_default(),
                "input_tokens": self.usage.input_tokens,
                "output_tokens": self.usage.output_tokens,
                "cache_read_tokens": self.usage.cache_read_tokens,
                "cache_write_tokens": self.usage.cache_write_tokens,
                "cache_write_1h_tokens": self.usage.cache_write_1h_tokens,
            });
            window.emit("claude-usage", payload);
        }
    }

    /// Emit the latest provider usage when the attempt is about to fail.
    pub fn emit_usage_on_failure(&mut self) {
        if self.saw_provider_usage {
            self.emit_usage();
        }
    }

    pub fn has_unfinalized_tool_calls(&self) -> bool {
        self.emitted_tool_calls < self.tool_calls.len()
    }

    pub fn emit_pending_tool_calls(&mut self) -> AppResult<Vec<StreamEvent>> {
        let mut events = Vec::new();
        let start_index = self.emitted_tool_calls;

        for pending_offset in 0..(self.tool_calls.len().saturating_sub(start_index)) {
            let tool_index = start_index + pending_offset;
            let tool_call = &mut self.tool_calls[tool_index];
            finalize_pending_tool_call(tool_call, tool_index)?;

            let tool_call_id = tool_call.tool_call_id.clone();
            let name = tool_call.name.clone();
            let arguments = tool_call.arguments.clone();

            self.emit_tool_use(&tool_call_id, &name, &arguments);
            events.push(StreamEvent::ToolCall {
                id: tool_call_id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
            });
            events.push(StreamEvent::ToolCallComplete {
                id: tool_call_id,
                name,
            });
        }

        self.emitted_tool_calls = self.tool_calls.len();
        Ok(events)
    }
}

/// Top-level `usage` (OpenAI, Anthropic `message_delta`) or `message.usage` (`message_start`).
fn chunk_reports_usage(data: &str) -> bool {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(data) else {
        return false;
    };
    json.get("usage")
        .or_else(|| json.pointer("/message/usage"))
        .is_some_and(serde_json::Value::is_object)
}

fn finalize_pending_tool_call(tool_call: &mut ToolCall, fallback_index: usize) -> AppResult<()> {
    let name = tool_call.name.trim();
    if name.is_empty() {
        return Err(AppError::ProcessError(
            "malformed_tool_call: Missing function name in streamed tool call.".to_string(),
        ));
    }

    let arguments = tool_call.arguments.trim();
    if arguments.is_empty() {
        return Err(AppError::ProcessError(format!(
            "malformed_tool_call: Missing JSON arguments for streamed tool call '{}'.",
            name
        )));
    }

    let parsed_arguments = serde_json::from_str::<serde_json::Value>(arguments).map_err(|error| {
        AppError::ProcessError(format!(
            "malformed_tool_call: Incomplete or invalid JSON arguments for streamed tool call '{}': {}",
            name, error
        ))
    })?;

    if !parsed_arguments.is_object() {
        return Err(AppError::ProcessError(format!(
            "malformed_tool_call: Streamed tool call '{}' arguments must decode to a JSON object.",
            name
        )));
    }

    if tool_call.tool_call_id.trim().is_empty() {
        tool_call.tool_call_id = format!("generated_tool_call_{}", fallback_index);
    }

    Ok(())
}

/// The finish reasons that mean the reply ran into a length limit.
pub(crate) fn is_output_limit(finish_reason: Option<&str>) -> bool {
    matches!(
        finish_reason,
        Some("length" | "max_tokens" | "model_context_window_exceeded")
    )
}

/// A tool call cut off by that limit: sending the same request again would cut it again, so
/// the caller tells the model instead (it matches on `output_limit_tool_call`).
fn output_limit_error() -> AppError {
    AppError::ProcessError(
        "output_limit_tool_call: The reply reached the output limit inside a tool call."
            .to_string(),
    )
}

/// A tool that takes no arguments may stream none at all; its arguments are the empty object.
fn default_empty_tool_arguments(ctx: &mut StreamContext) {
    let start = ctx.emitted_tool_calls;
    for tool_call in ctx.tool_calls.iter_mut().skip(start) {
        if tool_call.arguments.trim().is_empty() {
            tool_call.arguments = "{}".to_string();
        }
    }
}

/// Provider adapter trait implemented by each protocol family.
pub trait ProviderAdapter: Send + Sync {
    #[allow(dead_code)]
    fn provider_id(&self) -> ProviderId;

    #[allow(dead_code)]
    fn api_format(&self) -> ApiFormat;

    fn build_url(&self, config: &ResolvedProviderConfig) -> String;

    fn build_headers(&self, config: &ResolvedProviderConfig) -> reqwest::header::HeaderMap;

    fn build_body(
        &self,
        config: &ResolvedProviderConfig,
        messages: &[Message],
        system_prompt: Option<&str>,
        no_tools: bool,
    ) -> serde_json::Value;

    fn build_stream_body(
        &self,
        config: &ResolvedProviderConfig,
        messages: &[Message],
        system_prompt: Option<&str>,
        no_tools: bool,
    ) -> serde_json::Value;

    fn parse_response(
        &self,
        body: serde_json::Value,
        config: &ResolvedProviderConfig,
    ) -> AppResult<ChatResponse>;

    fn parse_stream_chunk(
        &self,
        data: &str,
        ctx: &mut StreamContext,
    ) -> AppResult<Vec<StreamEvent>>;

    fn finalize_stream(
        &self,
        mut ctx: StreamContext,
        _config: &ResolvedProviderConfig,
    ) -> AppResult<ChatResponse> {
        let artifacts = detect_artifacts(&ctx.content);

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

    #[allow(dead_code)]
    fn get_max_tokens(&self, config: &ResolvedProviderConfig) -> i32 {
        if config.capabilities.supports_thinking {
            config.capabilities.thinking_budget.unwrap_or(5000) + 1000
        } else {
            2048
        }
    }
}

pub fn detect_artifacts(content: &str) -> Vec<Artifact> {
    super::request_builder::detect_artifacts(content)
}

pub fn get_adapter(provider: ProviderId) -> Box<dyn ProviderAdapter> {
    match provider {
        ProviderId::Anthropic => Box::new(AnthropicAdapter::new()),
        ProviderId::OpenAI => Box::new(OpenAIAdapter::openai()),
        ProviderId::MiniMax => Box::new(OpenAIAdapter::minimax()),
        ProviderId::Gemini => Box::new(OpenAIAdapter::custom()),
        ProviderId::DeepSeek => Box::new(OpenAIAdapter::new(ProviderId::DeepSeek)),
        ProviderId::Custom => Box::new(OpenAIAdapter::custom()),
    }
}

pub fn get_adapter_for_config(config: &ResolvedProviderConfig) -> Box<dyn ProviderAdapter> {
    // The wire format wins over the guessed provider id: an Anthropic-style endpoint at a custom URL
    // is detected as `Custom` (an OpenAI-style adapter) although its api format says Anthropic.
    match (config.api_format, config.provider_id) {
        (ApiFormat::Anthropic, _) => Box::new(AnthropicAdapter::new()),
        (ApiFormat::OpenAI, ProviderId::Anthropic) => Box::new(OpenAIAdapter::custom()),
        (ApiFormat::OpenAI, id) => get_adapter(id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_adapter_follows_the_api_format_not_only_the_guessed_provider() {
        use crate::claude::http::resolve_provider_config;
        // an Anthropic-style proxy at a custom URL
        let c = resolve_provider_config(
            "k",
            "some-model",
            Some("https://proxy.example.com"),
            None,
            Some("anthropic"),
            None,
        );
        assert_eq!(
            get_adapter_for_config(&c).api_format(),
            ApiFormat::Anthropic
        );
        // an OpenAI-style endpoint for a model whose name looks like Anthropic's
        let c = resolve_provider_config(
            "k",
            "claude-x",
            Some("https://proxy.example.com"),
            Some("anthropic"),
            Some("openai"),
            None,
        );
        assert_eq!(get_adapter_for_config(&c).api_format(), ApiFormat::OpenAI);
        // unchanged when both agree
        let c = resolve_provider_config("sk-ant-x", "claude-3-7-sonnet", None, None, None, None);
        assert_eq!(
            get_adapter_for_config(&c).provider_id(),
            ProviderId::Anthropic
        );
    }

    #[test]
    fn resolves_known_adapter_variants() {
        assert_eq!(
            get_adapter(ProviderId::Anthropic).provider_id(),
            ProviderId::Anthropic
        );
        assert_eq!(
            get_adapter(ProviderId::MiniMax).provider_id(),
            ProviderId::MiniMax
        );
        assert_eq!(
            get_adapter(ProviderId::OpenAI).provider_id(),
            ProviderId::OpenAI
        );
    }

    #[test]
    fn note_reported_usage_skips_non_usage_chunks_and_sticks_once_true() {
        let mut ctx = StreamContext::new(0, None, None);
        ctx.note_reported_usage(r#"{"choices":[{"delta":{"content":"hi"}}]}"#);
        ctx.note_reported_usage(r#"{"usage":null}"#);
        assert!(!ctx.saw_provider_usage);

        ctx.note_reported_usage(r#"{"usage":{"prompt_tokens":5}}"#);
        assert!(ctx.saw_provider_usage);

        // Already true: malformed payload is skipped and keeps the flag set.
        ctx.note_reported_usage("not json");
        assert!(ctx.saw_provider_usage);

        let mut ctx2 = StreamContext::new(0, None, None);
        ctx2.note_reported_usage(
            r#"{"type":"message_start","message":{"usage":{"input_tokens":3}}}"#,
        );
        assert!(ctx2.saw_provider_usage);
    }
}
