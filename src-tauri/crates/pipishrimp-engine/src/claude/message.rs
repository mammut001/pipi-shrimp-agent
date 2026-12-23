// camelCase field names match legacy JSON protocol to Node.js subprocess
#![allow(dead_code, non_snake_case)]
/**
 * Claude API message types
 *
 * Defines all message, response, and artifact structures
 */
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageAttachment {
    pub id: String,
    pub source: String,
    pub mime: String,
    pub bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    pub encoding: String,
    pub data: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origPath: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    pub createdAt: u64,
}

/**
 * Single message in conversation
 */
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    /// "user" or "assistant"
    pub role: String,
    /// Message content
    pub content: String,
    /// Optional image attachments for multimodal requests
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<ImageAttachment>>,
    /// Tool calls made by assistant
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    /// Tool call ID (for tool result role)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Assistant reasoning / thinking trace (DeepSeek: serialized as reasoning_content).
    #[serde(
        default,
        alias = "reasoning_content",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning: Option<String>,
}

/**
 * Artifact in response (code, HTML, diagram, etc.)
 */
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Artifact {
    /// Type: code, html, mermaid, svg, react
    #[serde(rename = "type")]
    pub artifact_type: String,
    /// Artifact content
    pub content: String,
    /// Optional title
    pub title: Option<String>,
    /// For code artifacts
    pub language: Option<String>,
}

/**
 * Token usage information
 */
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageInfo {
    pub input_tokens: i32,
    pub output_tokens: i32,
    /// Part of `input_tokens` the provider served from its prompt cache (billed at a fraction).
    #[serde(default)]
    pub cache_read_tokens: i32,
    /// Part of `input_tokens` the provider wrote to its prompt cache (billed above the input price).
    #[serde(default)]
    pub cache_write_tokens: i32,
    /// Part of `cache_write_tokens` written with the one-hour lifetime (Anthropic reports it in
    /// `cache_creation.ephemeral_1h_input_tokens`).
    #[serde(default)]
    pub cache_write_1h_tokens: i32,
}

/**
 * Response from Claude API
 */
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatResponse {
    /// Response content
    pub content: String,
    /// Detected artifacts
    pub artifacts: Vec<Artifact>,
    /// Model name
    pub model: String,
    /// Token usage
    pub usage: UsageInfo,
    /// Tool calls (if finish_reason is "tool_calls")
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    /// Provider finish / stop reason when known (`stop`, `length`, `tool_calls`, …).
    /// Synthetic values: `done` (SSE `[DONE]` without finish_reason), `cancelled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    /// True when the stream ended without a clean terminal finish (EOF cutoff,
    /// `length`, `content_filter`, or unknown reason) while partial content exists.
    #[serde(default)]
    pub truncated: bool,
}

/// Classify whether a provider finish reason means the reply was cut short.
pub fn is_truncated_finish_reason(finish_reason: Option<&str>, has_partial_output: bool) -> bool {
    match finish_reason {
        Some("stop")
        | Some("tool_calls")
        | Some("function_call")
        | Some("tool_use")
        | Some("message_stop")
        | Some("end_turn")
        | Some("done")
        | Some("cancelled") => false,
        Some("length") | Some("content_filter") => true,
        // Unknown reasons default to truncated to avoid silent "success" on
        // partial cutoffs. Expand the clean allowlist above if a provider
        // introduces a new non-truncated terminal reason.
        Some(_) => true,
        None => has_partial_output,
    }
}

impl ChatResponse {
    pub fn with_finish(mut self, finish_reason: Option<String>) -> Self {
        let has_partial = !self.content.is_empty() || !self.tool_calls.is_empty();
        self.truncated = is_truncated_finish_reason(finish_reason.as_deref(), has_partial);
        self.finish_reason = finish_reason;
        self
    }
}

/**
 * Error response from Node.js process
 */
#[derive(Debug, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
    pub code: String,
}

/**
 * Chat request sent to Node.js subprocess
 */
#[derive(Debug, Serialize)]
pub struct ChatRequest {
    #[serde(rename = "type")]
    pub request_type: String, // "chat"
    pub apiKey: String,
    pub model: String,
    pub messages: Vec<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseURL: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub systemPrompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maxTokens: Option<i32>,
    /// Enable streaming mode
    #[serde(default)]
    pub stream: bool,
}

impl ChatRequest {
    /// Create a new chat request
    pub fn new(api_key: String, model: String, messages: Vec<Message>) -> Self {
        Self {
            request_type: "chat".to_string(),
            apiKey: api_key,
            model,
            messages,
            baseURL: None,
            systemPrompt: None,
            maxTokens: None,
            stream: false,
        }
    }

    /// Add base URL for custom API
    pub fn with_base_url(mut self, url: String) -> Self {
        self.baseURL = Some(url);
        self
    }

    /// Add system prompt
    pub fn with_system_prompt(mut self, prompt: String) -> Self {
        self.systemPrompt = Some(prompt);
        self
    }

    /// Set max tokens
    pub fn with_max_tokens(mut self, tokens: i32) -> Self {
        self.maxTokens = Some(tokens);
        self
    }

    /// Enable streaming mode
    pub fn with_streaming(mut self) -> Self {
        self.stream = true;
        self
    }
}

/**
 * Streaming chunk from Node.js process
 */
#[derive(Debug, Deserialize)]
pub struct StreamChunk {
    #[serde(rename = "type")]
    pub chunk_type: String,
    pub content: Option<String>,
    pub reasoning: Option<String>,
    pub error: Option<String>,
    pub model: Option<String>,
    pub artifacts: Option<Vec<Artifact>>,
    pub usage: Option<UsageInfo>,
    /// Tool call info (for tool_use events)
    pub tool_call_id: Option<String>,
    pub name: Option<String>,
    pub arguments: Option<String>,
    /// Finish reason (e.g., "tool_calls")
    pub finish_reason: Option<String>,
}

/**
 * Tool call request from AI
 */
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    /// Accepts both "id" (frontend/DB JSON) and "tool_call_id" (internal Rust) when deserializing.
    /// Serializes as "tool_call_id" for internal use; format_messages_for_openai uses "id" explicitly.
    #[serde(alias = "id", alias = "tool_call_id")]
    pub tool_call_id: String,
    pub name: String,
    pub arguments: String,
    /// Provider data that has to come back with the call (Gemini's thought signature).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_content: Option<serde_json::Value>,
}

/**
 * Tool result to send back to AI
 */
#[derive(Debug, Serialize)]
pub struct ToolResult {
    #[serde(rename = "type")]
    pub result_type: String,
    pub tool_call_id: String,
    pub result: String,
}

impl ToolResult {
    pub fn new(tool_call_id: String, result: String) -> Self {
        Self {
            result_type: "tool_result".to_string(),
            tool_call_id,
            result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_truncated_finish_reasons() {
        assert!(!is_truncated_finish_reason(Some("stop"), true));
        assert!(!is_truncated_finish_reason(Some("done"), true));
        assert!(!is_truncated_finish_reason(Some("cancelled"), false));
        assert!(is_truncated_finish_reason(Some("length"), true));
        assert!(is_truncated_finish_reason(None, true));
        assert!(!is_truncated_finish_reason(None, false));
    }

    #[test]
    fn with_finish_sets_truncated_flag() {
        let response = ChatResponse {
            content: "ping".to_string(),
            artifacts: vec![],
            model: "m".to_string(),
            usage: UsageInfo {
                input_tokens: 1,
                output_tokens: 1,
                ..Default::default()
            },
            tool_calls: vec![],
            finish_reason: None,
            truncated: false,
        }
        .with_finish(Some("length".to_string()));
        assert!(response.truncated);
        assert_eq!(response.finish_reason.as_deref(), Some("length"));
    }
}
