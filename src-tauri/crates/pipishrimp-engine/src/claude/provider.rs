#![allow(dead_code)]
/**
 * Provider Resolver
 *
 * Centralized provider capability resolution.
 * Replaces scattered string-based provider checks with explicit capability lookup.
 *
 * Design goals:
 * - Provider-agnostic request handling
 * - Explicit apiFormat (anthropic vs openai)
 * - Capability-based routing
 * - Consistent baseURL resolution
 */
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Provider identifier
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    Anthropic,
    OpenAI,
    MiniMax,
    Gemini,
    DeepSeek,
    /// For custom providers that use OpenAI-compatible format
    Custom,
}

impl ProviderId {
    /// Detect provider from base URL or model name
    pub fn detect(base_url: Option<&str>, model: &str, api_key: &str) -> Self {
        // If api_key looks like Anthropic key, use Anthropic
        if api_key.starts_with("sk-ant-") {
            return ProviderId::Anthropic;
        }

        // Detect from base URL
        if let Some(url) = base_url {
            let url_lower = url.to_lowercase();
            if url_lower.contains("anthropic") {
                return ProviderId::Anthropic;
            }
            if url_lower.contains("minimax") || url_lower.contains("api.minimaxi") {
                return ProviderId::MiniMax;
            }
            if url_lower.contains("openai") || url_lower.contains("api.openai") {
                return ProviderId::OpenAI;
            }
            if url_lower.contains("gemini") {
                return ProviderId::Gemini;
            }
            if url_lower.contains("deepseek") {
                return ProviderId::DeepSeek;
            }
            // Any other URL is Custom (OpenAI-compatible)
            return ProviderId::Custom;
        }

        // Detect from model name
        let model_lower = model.to_lowercase();
        if model_lower.contains("claude") {
            return ProviderId::Anthropic;
        }
        if model_lower.contains("gpt") || model_lower.contains("o1") || model_lower.contains("o3") {
            return ProviderId::OpenAI;
        }
        if model_lower.contains("gemini") {
            return ProviderId::Gemini;
        }
        if model_lower.contains("minimax") || model_lower.contains("abab") {
            return ProviderId::MiniMax;
        }
        if model_lower.contains("deepseek") {
            return ProviderId::DeepSeek;
        }

        // Default to Anthropic (most common for this codebase)
        ProviderId::Anthropic
    }
}

/// API format for request serialization
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiFormat {
    Anthropic,
    OpenAI,
}

impl ApiFormat {
    /// Get the default API format for a provider
    pub fn for_provider(provider: ProviderId) -> Self {
        match provider {
            ProviderId::Anthropic => ApiFormat::Anthropic,
            ProviderId::OpenAI
            | ProviderId::MiniMax
            | ProviderId::Gemini
            | ProviderId::DeepSeek
            | ProviderId::Custom => ApiFormat::OpenAI,
        }
    }
}

/// Provider capabilities
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCapabilities {
    /// Model supports extended thinking/reasoning
    pub supports_thinking: bool,
    /// Provider accepts explicit reasoning request fields or reasoning traces.
    pub supports_reasoning: bool,
    /// Provider may stream reasoning over a dedicated channel.
    pub supports_reasoning_stream: bool,
    /// Model supports tool calls
    pub supports_tool_calls: bool,
    /// Provider accepts OpenAI-style `tools` / `tool_calls` payloads.
    #[serde(rename = "supportsToolOpenAI")]
    pub supports_tool_openai: bool,
    /// Provider supports streaming (SSE)
    pub supports_streaming: bool,
    /// Provider accepts `response_format` in the request body.
    pub supports_response_format: bool,
    /// Provider supports JSON schema style response formatting.
    pub supports_response_format_json_schema: bool,
    /// Provider supports JSON mode semantics.
    pub supports_json_mode: bool,
    /// Provider accepts `response_format` for this endpoint family.
    pub accepts_response_format: bool,
    /// Provider accepts explicit `reasoning` or `reasoning_effort` params.
    pub accepts_reasoning_param: bool,
    /// Provider supports image inputs.
    pub supports_vision: bool,
    /// Provider uses OpenAI Responses API (instead of Chat Completions)
    pub uses_responses_api: bool,
    /// Tool results must be ordered to match tool_calls
    pub requires_tool_ordering: bool,
    /// Maximum thinking budget (if supports_thinking)
    pub thinking_budget: Option<i32>,
    /// Hard cap on max_tokens the provider accepts. None means use the default (32768).
    pub max_output_tokens: Option<u32>,
}

impl Default for ProviderCapabilities {
    fn default() -> Self {
        Self {
            supports_thinking: false,
            supports_reasoning: false,
            supports_reasoning_stream: false,
            supports_tool_calls: true,
            supports_tool_openai: false,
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
            max_output_tokens: None,
        }
    }
}

/// Resolved provider configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedProviderConfig {
    /// Resolved provider ID
    pub provider_id: ProviderId,
    /// API format to use
    pub api_format: ApiFormat,
    /// Full base URL for the endpoint
    pub base_url: String,
    /// API key (resolved)
    pub api_key: String,
    /// Model name
    pub model: String,
    /// Provider capabilities
    pub capabilities: ProviderCapabilities,
    /// Thinking effort for this request; None = env/model default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

fn deepseek_model_is_reasoning(model_lower: &str) -> bool {
    // Classic reasoner-only ids (no tools). flash/v4-pro stream reasoning_content
    // but still support tools — handled separately via deepseek_model_streams_reasoning.
    model_lower.contains("reasoner")
        || model_lower
            .split(|value: char| !value.is_ascii_alphanumeric())
            .any(|part| part == "r1")
}

fn deepseek_model_streams_reasoning(model_lower: &str) -> bool {
    deepseek_model_is_reasoning(model_lower)
        || model_lower.contains("reasoning")
        || model_lower.contains("v4")
        || model_lower.contains("flash")
        || model_lower.contains("deepseek")
}

fn minimax_model_is_reasoning(model_lower: &str) -> bool {
    // MiniMax currently ships one reasoning model: MiniMax-M3 (adaptive thinking).
    // M2.x models are non-reasoning. Do NOT speculate about unreleased model
    // numbers (e.g. M4/M5) — match the real model id or an explicit "reasoning"
    // tag in the model name instead.
    model_lower.contains("reasoning") || model_lower.contains("minimax-m3")
}

impl ResolvedProviderConfig {
    /// Resolve provider configuration from raw parameters
    pub fn resolve(
        model: &str,
        api_key: &str,
        base_url: Option<&str>,
        provider_hint: Option<ProviderId>,
    ) -> Self {
        Self::resolve_with_hints(model, api_key, base_url, provider_hint, None, None)
    }

    pub fn resolve_with_hints(
        model: &str,
        api_key: &str,
        base_url: Option<&str>,
        provider_hint: Option<ProviderId>,
        api_format_hint: Option<ApiFormat>,
        capability_hint: Option<ProviderCapabilities>,
    ) -> Self {
        // Detect or use hinted provider
        let provider_id =
            provider_hint.unwrap_or_else(|| ProviderId::detect(base_url, model, api_key));

        // Determine API format
        let api_format = api_format_hint.unwrap_or_else(|| ApiFormat::for_provider(provider_id));

        // Resolve base URL based on provider
        let base_url = Self::resolve_base_url(provider_id, base_url);

        // Resolve capabilities
        let capabilities =
            capability_hint.unwrap_or_else(|| Self::resolve_capabilities(provider_id, model));

        Self {
            provider_id,
            api_format,
            base_url,
            api_key: api_key.to_string(),
            model: model.to_string(),
            capabilities,
            effort: None,
        }
    }

    /// Resolve base URL for the provider
    fn resolve_base_url(provider_id: ProviderId, provided_url: Option<&str>) -> String {
        if let Some(url) = provided_url {
            return url.trim_end_matches('/').to_string();
        }

        match provider_id {
            ProviderId::Anthropic => "https://api.anthropic.com".to_string(),
            ProviderId::OpenAI => "https://api.openai.com".to_string(),
            ProviderId::MiniMax => "https://api.minimaxi.com/v1".to_string(),
            ProviderId::Gemini => "https://generativelanguage.googleapis.com".to_string(),
            ProviderId::DeepSeek => "https://api.deepseek.com".to_string(),
            ProviderId::Custom => "https://api.openai.com/v1".to_string(),
        }
    }

    /// Resolve capabilities based on provider and model
    fn resolve_capabilities(provider_id: ProviderId, model: &str) -> ProviderCapabilities {
        let model_lower = model.to_lowercase();

        match provider_id {
            ProviderId::Anthropic => {
                // Anthropic models: check for thinking support
                let supports_thinking = supports_thinking(&model_lower);

                ProviderCapabilities {
                    supports_thinking,
                    supports_reasoning: supports_thinking,
                    supports_reasoning_stream: supports_thinking,
                    supports_tool_calls: true,
                    supports_tool_openai: false,
                    supports_streaming: true,
                    supports_response_format: false,
                    supports_response_format_json_schema: false,
                    supports_json_mode: false,
                    accepts_response_format: false,
                    accepts_reasoning_param: false,
                    supports_vision: true,
                    uses_responses_api: false,
                    requires_tool_ordering: false,
                    thinking_budget: if supports_thinking { Some(5000) } else { None },
                    max_output_tokens: None,
                }
            }
            ProviderId::OpenAI => {
                // OpenAI models: tool calls supported on most models
                let supports_tool_calls =
                    !model_lower.contains("o1-preview") && !model_lower.contains("o1-mini");

                ProviderCapabilities {
                    supports_thinking: false, // OpenAI reasoning is separate
                    supports_reasoning: false,
                    supports_reasoning_stream: false,
                    supports_tool_calls,
                    supports_tool_openai: true,
                    supports_streaming: true,
                    supports_response_format: true,
                    supports_response_format_json_schema: true,
                    supports_json_mode: true,
                    accepts_response_format: true,
                    accepts_reasoning_param: false,
                    supports_vision: true,
                    uses_responses_api: false,
                    requires_tool_ordering: false,
                    thinking_budget: None,
                    max_output_tokens: None,
                }
            }
            ProviderId::MiniMax => {
                // MiniMax: typically OpenAI-compatible
                let supports_reasoning = minimax_model_is_reasoning(&model_lower);
                ProviderCapabilities {
                    supports_thinking: false,
                    supports_reasoning,
                    supports_reasoning_stream: supports_reasoning,
                    supports_tool_calls: true,
                    supports_tool_openai: true,
                    supports_streaming: true,
                    supports_response_format: true,
                    supports_response_format_json_schema: false,
                    supports_json_mode: true,
                    accepts_response_format: true,
                    accepts_reasoning_param: false,
                    supports_vision: true,
                    uses_responses_api: false,
                    requires_tool_ordering: false,
                    thinking_budget: None,
                    max_output_tokens: None,
                }
            }
            ProviderId::Gemini => {
                // Gemini: different API structure
                ProviderCapabilities {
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
                    supports_vision: true,
                    uses_responses_api: true, // Gemini uses different API
                    requires_tool_ordering: false,
                    thinking_budget: None,
                    max_output_tokens: None,
                }
            }
            ProviderId::DeepSeek => {
                // DeepSeek: OpenAI-compatible, streams reasoning_content, max_tokens capped at 8192.
                // reasoner/r1: reasoning without tools. flash/v4: reasoning_content + tools.
                let reasoner_only = deepseek_model_is_reasoning(&model_lower);
                let supports_reasoning = deepseek_model_streams_reasoning(&model_lower);
                let supports_tool_calls = !model_lower.is_empty() && !reasoner_only;

                ProviderCapabilities {
                    supports_thinking: false,
                    supports_reasoning,
                    supports_reasoning_stream: supports_reasoning,
                    supports_tool_calls,
                    supports_tool_openai: supports_tool_calls,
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
                    max_output_tokens: Some(if model_lower.contains("v4") {
                        32_768
                    } else {
                        8192
                    }),
                }
            }
            ProviderId::Custom => {
                // Custom provider: assume OpenAI-compatible, no token cap assumed.
                // DeepSeek flash/v4 via openai-compatible still stream reasoning_content.
                let deepseek_like = model_lower.contains("deepseek")
                    || model_lower.contains("flash")
                    || model_lower.contains("reasoner")
                    || model_lower.contains("v4");
                let supports_reasoning = model_lower.contains("reasoning") || deepseek_like;
                ProviderCapabilities {
                    supports_thinking: false,
                    supports_reasoning,
                    supports_reasoning_stream: supports_reasoning,
                    supports_tool_calls: true,
                    supports_tool_openai: true,
                    supports_streaming: true,
                    supports_response_format: false,
                    supports_response_format_json_schema: false,
                    supports_json_mode: false,
                    accepts_response_format: false,
                    accepts_reasoning_param: false,
                    supports_vision: custom_model_reads_images(&model_lower),
                    uses_responses_api: false,
                    requires_tool_ordering: false,
                    thinking_budget: None,
                    max_output_tokens: None,
                }
            }
        }
    }

    /// Get the endpoint path for the resolved format
    pub fn endpoint_path(&self) -> &'static str {
        match self.api_format {
            ApiFormat::Anthropic => "/v1/messages",
            ApiFormat::OpenAI => "/chat/completions",
        }
    }
}

/// How an Anthropic model takes extended thinking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicThinking {
    /// `{type: "enabled", budget_tokens}` — Claude 3.7 through the 4.5 generation.
    Budget,
    /// `{type: "adaptive"}` — Claude 4.6 and later; 4.7+, 5.x and Fable reject
    /// `budget_tokens` with a 400. Those newer models also omit the thinking
    /// summary unless `display: "summarized"` is requested.
    Adaptive { summarized_by_default: bool },
}

static CLAUDE_VERSION: Lazy<Regex> = Lazy::new(|| {
    // claude-opus-4-8, claude-sonnet-5, claude-haiku-4-5-20251001, claude-opus-4.8
    Regex::new(r"claude-(opus|sonnet|haiku)-(\d+)(?:[-.](\d{1,2}))?(?:\D|$)").unwrap()
});

pub fn anthropic_thinking(model: &str) -> Option<AnthropicThinking> {
    let model_lower = model.to_lowercase();
    if model_lower.contains("claude-fable") || model_lower.contains("claude-mythos") {
        return Some(AnthropicThinking::Adaptive {
            summarized_by_default: false,
        });
    }
    if model_lower.contains("claude-3-7") {
        return Some(AnthropicThinking::Budget);
    }
    let captures = CLAUDE_VERSION.captures(&model_lower)?;
    let family = captures.get(1)?.as_str();
    let major: u32 = captures.get(2)?.as_str().parse().ok()?;
    let minor: u32 = captures
        .get(3)
        .and_then(|value| value.as_str().parse().ok())
        .unwrap_or(0);
    match (major, minor) {
        (major, _) if major >= 5 => Some(AnthropicThinking::Adaptive {
            summarized_by_default: false,
        }),
        (4, minor) if family != "haiku" && minor >= 6 => Some(AnthropicThinking::Adaptive {
            summarized_by_default: minor == 6,
        }),
        (4, _) => Some(AnthropicThinking::Budget),
        _ => None,
    }
}

/// Model families behind custom OpenAI-compatible endpoints (OpenRouter, proxies, local
/// servers) that read images. Conservative: a model missing here only loses screenshots, and
/// a wrong guess is caught by the caller's retry without images.
pub fn custom_model_reads_images(model_lower: &str) -> bool {
    const FAMILIES: &[&str] = &[
        "claude", "gpt-4o", "gpt-4.1", "gpt-5", "gemini", "pixtral", "vision", "-vl", "vl-", "4v",
        "4.5v",
    ];
    FAMILIES.iter().any(|f| model_lower.contains(f))
}

/// Thinking effort a model uses when neither the request nor `PIPISHRIMP_EFFORT` sets one.
/// Only Sonnet 5.5 has a non-default level; other models get None (the API default applies).
pub fn default_effort(model: &str) -> Option<&'static str> {
    let model_lower = model.to_lowercase();
    let captures = CLAUDE_VERSION.captures(&model_lower)?;
    let family = captures.get(1)?.as_str();
    let major: u32 = captures.get(2)?.as_str().parse().ok()?;
    let minor: u32 = captures
        .get(3)
        .and_then(|value| value.as_str().parse().ok())
        .unwrap_or(0);
    (family == "sonnet" && major == 5 && minor == 5).then_some("medium")
}

static CLAUDE_FABLE_5: Lazy<Regex> = Lazy::new(|| {
    // claude-fable-5, claude-fable-5-1, claude-fable-5.2-20261001; Claude Mythos is the same model
    Regex::new(r"claude-(?:fable|mythos)-5(?:[-.](\d{1,2}))?(?:\D|$)").unwrap()
});

/// Whether a model accepts `output_config.task_budget` (Anthropic task budgets beta).
/// Opus 5.x, Fable (and Mythos) 5 / 5-1 / 5-2, Sonnet 5.5, Haiku 5.5, Opus 4.7 and 4.8. Sonnet 5 and older
/// models are not listed.
pub fn supports_task_budget(model: &str) -> bool {
    let model_lower = model.to_lowercase();
    if let Some(captures) = CLAUDE_FABLE_5.captures(&model_lower) {
        return match captures.get(1) {
            None => true,
            Some(minor) => matches!(minor.as_str(), "1" | "2"),
        };
    }
    let Some(captures) = CLAUDE_VERSION.captures(&model_lower) else {
        return false;
    };
    let Some(family) = captures.get(1).map(|m| m.as_str()) else {
        return false;
    };
    let major: u32 = match captures.get(2).and_then(|m| m.as_str().parse().ok()) {
        Some(major) => major,
        None => return false,
    };
    let minor: u32 = captures
        .get(3)
        .and_then(|value| value.as_str().parse().ok())
        .unwrap_or(0);
    matches!(
        (family, major, minor),
        ("opus", 5, _) | ("sonnet", 5, 5) | ("haiku", 5, 5) | ("opus", 4, 7) | ("opus", 4, 8)
    )
}

/// Check if a model supports extended thinking
pub fn supports_thinking(model: &str) -> bool {
    anthropic_thinking(model).is_some()
}

/// Get default thinking budget for models that support it
pub fn thinking_budget(model: &str) -> Option<i32> {
    if supports_thinking(model) {
        Some(5000)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_anthropic_key() {
        let provider = ProviderId::detect(None, "claude-3-5-sonnet", "sk-ant-api03...");
        assert_eq!(provider, ProviderId::Anthropic);
    }

    #[test]
    fn test_detect_anthropic_url() {
        let provider = ProviderId::detect(Some("https://api.anthropic.com"), "gpt-4", "sk-...");
        assert_eq!(provider, ProviderId::Anthropic);
    }

    #[test]
    fn test_detect_minimax_url() {
        let provider = ProviderId::detect(Some("https://api.minimaxi.com/v1"), "abab6", "...");
        assert_eq!(provider, ProviderId::MiniMax);
    }

    #[test]
    fn test_detect_custom_url() {
        let provider = ProviderId::detect(Some("https://custom.ai/v1"), "custom-model", "sk-...");
        assert_eq!(provider, ProviderId::Custom);
    }

    #[test]
    fn test_resolve_anthropic_default() {
        let config =
            ResolvedProviderConfig::resolve("claude-3-5-sonnet-20241022", "sk-ant-...", None, None);

        assert_eq!(config.provider_id, ProviderId::Anthropic);
        assert_eq!(config.api_format, ApiFormat::Anthropic);
        assert!(config.capabilities.supports_tool_calls);
        assert!(!config.capabilities.supports_thinking);
    }

    #[test]
    fn test_resolve_anthropic_thinking_model() {
        let config =
            ResolvedProviderConfig::resolve("claude-3-7-sonnet-20250219", "sk-ant-...", None, None);

        assert_eq!(config.provider_id, ProviderId::Anthropic);
        assert!(config.capabilities.supports_thinking);
        assert_eq!(config.capabilities.thinking_budget, Some(5000));
    }

    #[test]
    fn test_resolve_openai() {
        let config = ResolvedProviderConfig::resolve("gpt-4o", "sk-...", None, None);

        assert_eq!(config.provider_id, ProviderId::OpenAI);
        assert_eq!(config.api_format, ApiFormat::OpenAI);
        assert!(config.capabilities.supports_tool_calls);
    }

    #[test]
    fn test_resolve_custom_provider() {
        let config = ResolvedProviderConfig::resolve(
            "custom-model",
            "sk-...",
            Some("https://custom.ai/v1"),
            None,
        );

        assert_eq!(config.provider_id, ProviderId::Custom);
        assert_eq!(config.api_format, ApiFormat::OpenAI);
        assert_eq!(config.base_url, "https://custom.ai/v1");
    }

    #[test]
    fn test_resolve_deepseek_tool_capabilities_by_model() {
        let chat = ResolvedProviderConfig::resolve(
            "deepseek-chat",
            "sk-...",
            Some("https://api.deepseek.com"),
            Some(ProviderId::DeepSeek),
        );
        assert!(chat.capabilities.supports_tool_calls);
        assert!(chat.capabilities.supports_tool_openai);
        // Legacy chat id still streams reasoning_content on current DeepSeek API.
        assert!(chat.capabilities.supports_reasoning);

        let reasoner = ResolvedProviderConfig::resolve(
            "deepseek-reasoner",
            "sk-...",
            Some("https://api.deepseek.com"),
            Some(ProviderId::DeepSeek),
        );
        assert!(!reasoner.capabilities.supports_tool_calls);
        assert!(!reasoner.capabilities.supports_tool_openai);
        assert!(reasoner.capabilities.supports_reasoning);

        let v4_pro = ResolvedProviderConfig::resolve(
            "deepseek-v4-pro",
            "sk-...",
            Some("https://api.deepseek.com"),
            Some(ProviderId::DeepSeek),
        );
        assert!(v4_pro.capabilities.supports_tool_calls);
        assert!(v4_pro.capabilities.supports_tool_openai);
        assert_eq!(v4_pro.capabilities.max_output_tokens, Some(32_768));
        assert!(v4_pro.capabilities.supports_reasoning);

        let flash = ResolvedProviderConfig::resolve(
            "deepseek-flash",
            "sk-...",
            Some("https://api.deepseek.com"),
            Some(ProviderId::DeepSeek),
        );
        assert!(flash.capabilities.supports_tool_calls);
        assert!(flash.capabilities.supports_reasoning);
    }

    #[test]
    fn test_resolve_minimax_reasoning_capabilities_by_model() {
        // MiniMax-M3 is the current reasoning model (adaptive thinking).
        let m3 = ResolvedProviderConfig::resolve(
            "MiniMax-M3",
            "sk-...",
            Some("https://api.minimaxi.com/v1"),
            Some(ProviderId::MiniMax),
        );
        assert_eq!(m3.provider_id, ProviderId::MiniMax);
        assert!(m3.capabilities.supports_reasoning);
        assert!(m3.capabilities.supports_reasoning_stream);
        assert!(m3.capabilities.supports_tool_calls);
        assert!(m3.capabilities.supports_tool_openai);

        // M2.x are non-reasoning models.
        let m27 = ResolvedProviderConfig::resolve(
            "MiniMax-M2.7",
            "sk-...",
            Some("https://api.minimaxi.com/v1"),
            Some(ProviderId::MiniMax),
        );
        assert!(!m27.capabilities.supports_reasoning);
        assert!(!m27.capabilities.supports_reasoning_stream);
        assert!(m27.capabilities.supports_tool_calls);

        // An unreleased/speculative model number must NOT be misclassified as
        // reasoning. Only the real M3 id or an explicit "reasoning" tag counts.
        let m4 = ResolvedProviderConfig::resolve(
            "MiniMax-M4",
            "sk-...",
            Some("https://api.minimaxi.com/v1"),
            Some(ProviderId::MiniMax),
        );
        assert!(!m4.capabilities.supports_reasoning);

        // Explicit "reasoning" in the name still flips reasoning on.
        let reasoning_tag = ResolvedProviderConfig::resolve(
            "MiniMax-M3-reasoning",
            "sk-...",
            Some("https://api.minimaxi.com/v1"),
            Some(ProviderId::MiniMax),
        );
        assert!(reasoning_tag.capabilities.supports_reasoning);
    }

    #[test]
    fn test_resolve_with_explicit_capability_hint() {
        let config = ResolvedProviderConfig::resolve_with_hints(
            "claude-3-7-sonnet-20250219",
            "sk-ant-...",
            Some("https://api.example.com"),
            Some(ProviderId::Anthropic),
            Some(ApiFormat::Anthropic),
            Some(ProviderCapabilities {
                supports_thinking: false,
                supports_reasoning: false,
                supports_reasoning_stream: false,
                supports_tool_calls: true,
                supports_tool_openai: false,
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
                max_output_tokens: None,
            }),
        );

        assert_eq!(config.provider_id, ProviderId::Anthropic);
        assert_eq!(config.api_format, ApiFormat::Anthropic);
        assert!(!config.capabilities.supports_thinking);
    }

    #[test]
    fn custom_endpoints_get_images_only_for_known_vision_families() {
        let vision = |model: &str| {
            ResolvedProviderConfig::resolve(model, "k", Some("https://openrouter.ai/api/v1"), None)
                .capabilities
                .supports_vision
        };
        for m in [
            "anthropic/claude-sonnet-4.5",
            "openai/gpt-4.1",
            "google/gemini-2.5-pro",
            "qwen/qwen2.5-vl-72b-instruct",
            "glm-4.5v",
        ] {
            assert!(vision(m), "{m}");
        }
        for m in [
            "deepseek/deepseek-chat",
            "kimi-k2-0905-preview",
            "glm-4.6",
            "openai/gpt-oss-120b",
            "llama-3.3-70b-versatile",
        ] {
            assert!(!vision(m), "{m}");
        }
    }

    #[test]
    fn test_supports_thinking() {
        assert!(super::supports_thinking("claude-3-7-sonnet-20250219"));
        assert!(super::supports_thinking("claude-opus-4-5-20250501"));
        assert!(!super::supports_thinking("claude-3-5-sonnet-20241022"));
        assert!(!super::supports_thinking("gpt-4o"));
    }

    #[test]
    fn test_anthropic_thinking_mode_per_generation() {
        use super::{anthropic_thinking, AnthropicThinking::*};
        let adaptive = Some(Adaptive {
            summarized_by_default: false,
        });

        // budget_tokens is still how 3.7 through 4.5 think.
        assert_eq!(
            anthropic_thinking("claude-3-7-sonnet-20250219"),
            Some(Budget)
        );
        assert_eq!(anthropic_thinking("claude-sonnet-4-20250514"), Some(Budget));
        assert_eq!(anthropic_thinking("claude-sonnet-4-5"), Some(Budget));
        assert_eq!(
            anthropic_thinking("claude-haiku-4-5-20251001"),
            Some(Budget)
        );
        // 4.6 is adaptive with summaries on; 4.7+ / 5.x / Fable reject budgets.
        assert_eq!(
            anthropic_thinking("claude-opus-4-6"),
            Some(Adaptive {
                summarized_by_default: true
            })
        );
        assert_eq!(anthropic_thinking("claude-opus-4-8"), adaptive);
        assert_eq!(anthropic_thinking("anthropic/claude-opus-4.7"), adaptive);
        assert_eq!(anthropic_thinking("claude-opus-5"), adaptive);
        assert_eq!(anthropic_thinking("claude-opus-5-5"), adaptive);
        assert_eq!(anthropic_thinking("claude-sonnet-5"), adaptive);
        assert_eq!(anthropic_thinking("claude-fable-5-1"), adaptive);
        assert_eq!(anthropic_thinking("claude-mythos-5-1"), adaptive);
        // No extended thinking.
        assert_eq!(anthropic_thinking("claude-3-5-sonnet-20241022"), None);
        assert_eq!(anthropic_thinking("gpt-5.5"), None);
    }
}
