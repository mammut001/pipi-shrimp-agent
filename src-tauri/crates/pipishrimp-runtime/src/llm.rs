//! `LlmClient` over the engine's streaming HTTP client (both the Anthropic
//! and the OpenAI endpoint styles).
//!
//! The engine streams by emitting `claude-token` / `claude-reasoning` events
//! into an `EventSink` and returns the assembled `ChatResponse` (including
//! complete tool calls) at the end. We run that in a task with an in-process
//! sink that forwards deltas into a channel, then append the tool calls and
//! usage as final chunks. Dropping the stream aborts the task (and thereby the
//! HTTP request).

use crate::provider::{ProviderConfig, ProviderStyle, SharedProvider};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use pipishrimp_core::{
    ChatRequest, LlmChunk, LlmClient, LlmStream, Role, StopReason, ABANDONED_USAGE,
};
use pipishrimp_engine::claude::http::executor::{
    build_streaming_http_client, send_streaming_request,
};
use pipishrimp_engine::claude::http::request_builder::host_of;
use pipishrimp_engine::claude::http::{ClaudeHttpError, EXTRA_TOOLS, REQUEST_EFFORT};
use pipishrimp_engine::claude::message::{
    ChatResponse, ImageAttachment, Message, ToolCall as EngineToolCall,
};
use pipishrimp_engine::events::EventSink;
use pipishrimp_protocol::{TokenUsage, ToolCall};
use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

type Item = Result<LlmChunk>;

#[derive(Debug)]
struct ChannelSink {
    tx: UnboundedSender<Item>,
    request_id: String,
    /// Latest `claude-usage` for this attempt. Not forwarded until the attempt
    /// fails: a success already sends the `ChatResponse` total once.
    usage: Arc<Mutex<Option<TokenUsage>>>,
}

fn event_tokens(payload: &serde_json::Value, key: &str) -> u64 {
    payload
        .get(key)
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .max(0) as u64
}

fn usage_from_event(payload: &serde_json::Value) -> TokenUsage {
    let model = payload
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    TokenUsage {
        input_tokens: event_tokens(payload, "input_tokens"),
        output_tokens: event_tokens(payload, "output_tokens"),
        cache_read_tokens: event_tokens(payload, "cache_read_tokens"),
        cache_write_tokens: event_tokens(payload, "cache_write_tokens"),
        cache_write_1h_tokens: event_tokens(payload, "cache_write_1h_tokens"),
        model,
        context_tokens: 0,
        context_window: 0,
    }
}

fn usage_of(resp: &ChatResponse, model: &str) -> TokenUsage {
    TokenUsage {
        input_tokens: resp.usage.input_tokens.max(0) as u64,
        output_tokens: resp.usage.output_tokens.max(0) as u64,
        cache_read_tokens: resp.usage.cache_read_tokens.max(0) as u64,
        cache_write_tokens: resp.usage.cache_write_tokens.max(0) as u64,
        cache_write_1h_tokens: resp.usage.cache_write_1h_tokens.max(0) as u64,
        model: Some(if resp.model.is_empty() {
            model.to_string()
        } else {
            resp.model.clone()
        }),
        context_tokens: 0,
        context_window: 0,
    }
}

fn reported(usage: &TokenUsage) -> bool {
    usage.input_tokens > 0
        || usage.output_tokens > 0
        || usage.cache_read_tokens > 0
        || usage.cache_write_tokens > 0
        || usage.cache_write_1h_tokens > 0
}

/// One usage chunk for an attempt that will not return a `ChatResponse`.
fn forward_stashed_usage(sink: &ChannelSink, tx: &UnboundedSender<Item>, model: &str) {
    let Some(mut usage) = sink.usage.lock().unwrap().take() else {
        return;
    };
    if !reported(&usage) {
        return;
    }
    if usage.model.as_deref().unwrap_or("").is_empty() {
        usage.model = Some(model.to_string());
    }
    let _ = tx.send(Ok(LlmChunk::Usage(usage)));
}

impl EventSink for ChannelSink {
    fn emit_value(&self, event: &str, payload: serde_json::Value) {
        if payload.get("session_id").and_then(|v| v.as_str()) != Some(self.request_id.as_str()) {
            return;
        }
        if event == "claude-usage" {
            // Replace, don't add: message_start and message_delta are one merged total.
            *self.usage.lock().unwrap() = Some(usage_from_event(&payload));
            return;
        }
        let content = payload
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if content.is_empty() {
            return;
        }
        let chunk = match event {
            "claude-token" => LlmChunk::Text(content.to_string()),
            "claude-reasoning" => LlmChunk::Reasoning(content.to_string()),
            _ => return,
        };
        let _ = self.tx.send(Ok(chunk));
    }
}

struct AbortOnDrop {
    task: tokio::task::JoinHandle<()>,
    /// The sink's stash alone: the sink also holds the sender, and the stream only ends once
    /// every sender is gone.
    stash: Arc<Mutex<Option<TokenUsage>>>,
    /// The caller's [`ABANDONED_USAGE`] slot, when it set one.
    abandoned: Option<Arc<Mutex<Option<TokenUsage>>>>,
    model: String,
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.task.abort();
        // Every finished or failed attempt has emptied the stash: what is left was never sent.
        let Some(slot) = &self.abandoned else { return };
        let Some(mut usage) = self.stash.lock().unwrap().take() else {
            return;
        };
        if reported(&usage) {
            usage.model.get_or_insert_with(|| self.model.clone());
            *slot.lock().unwrap() = Some(usage);
        }
    }
}

pub struct EngineLlmClient {
    provider: SharedProvider,
    http: reqwest::Client,
}

impl EngineLlmClient {
    pub fn new(provider: SharedProvider) -> Self {
        Self {
            provider,
            http: build_streaming_http_client(),
        }
    }
}

fn convert_messages(request: &ChatRequest) -> (Vec<Message>, Option<String>) {
    let mut system: Vec<String> = request.system.iter().cloned().collect();
    let mut out = Vec::new();
    let plain = |role: &str, content: String| Message {
        role: role.to_string(),
        content,
        attachments: None,
        tool_calls: None,
        tool_call_id: None,
        reasoning: None,
    };
    for m in &request.messages {
        match m.role {
            Role::System => system.push(m.content.clone()),
            Role::User => {
                let mut msg = plain("user", m.content.clone());
                // Checked like tool images: one a provider rejects would fail every request.
                let mut ok = Vec::new();
                for img in &m.images {
                    match crate::tool_image::check(&img.data) {
                        Ok(checked) => ok.push(checked),
                        Err(why) => msg.content.push_str(&format!("\n[image not shown: {why}]")),
                    }
                }
                if !ok.is_empty() {
                    msg.attachments = Some(ok.iter().map(attachment).collect());
                }
                out.push(msg);
            }
            Role::Assistant => {
                let mut msg = plain("assistant", m.content.clone());
                if !m.tool_calls.is_empty() {
                    msg.reasoning = m.reasoning.clone();
                    msg.tool_calls = Some(
                        m.tool_calls
                            .iter()
                            .map(|c| EngineToolCall {
                                tool_call_id: c.id.clone(),
                                name: c.name.clone(),
                                arguments: c.arguments.clone(),
                                extra_content: c.extra_content.clone(),
                            })
                            .collect(),
                    );
                }
                out.push(msg);
            }
            Role::Tool => {
                let id = m.tool_call_id.clone().unwrap_or_default();
                let body = if m.is_error {
                    format!("Error: {}", m.content)
                } else {
                    m.content.clone()
                };
                // The id travels in `tool_call_id`. The engine strips everything up to the first ':'
                // after the prefix, so an id that itself holds one (`functions.get_weather:0`) must
                // not be written into the text: the prefix then carries an empty id.
                let text_id = if id.contains(':') { "" } else { id.as_str() };
                let mut msg = plain("user", format!("__TOOL_RESULT__:{text_id}:{body}"));
                msg.tool_call_id = Some(id);
                if !m.images.is_empty() {
                    msg.attachments = Some(m.images.iter().map(attachment).collect());
                }
                out.push(msg);
            }
        }
    }
    let system = (!system.is_empty()).then(|| system.join("\n\n"));
    (out, system)
}

/// Sent for a tool call whose reasoning is not stored (older history, another model's). The
/// engine leaves out blank values, so it has to say something.
const NO_REASONING: &str = "(reasoning not recorded)";

/// Moonshot / Kimi refuse a tool-call message without `reasoning_content`. Other strict
/// servers (Groq) refuse the field itself.
fn needs_reasoning_passback(cfg: &ProviderConfig, model: &str) -> bool {
    let host = host_of(&cfg.base_url);
    let on = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
    cfg.style == ProviderStyle::OpenAi
        && !on("groq.com")
        && (on("moonshot.cn")
            || on("moonshot.ai")
            || on("kimi.com")
            || model.to_ascii_lowercase().contains("kimi"))
}

/// Keep the reasoning on tool-call messages only for an endpoint that needs it.
fn pass_back_reasoning(messages: &mut [Message], needed: bool) {
    for m in messages.iter_mut().filter(|m| m.tool_calls.is_some()) {
        if !needed {
            m.reasoning = None;
        } else if m.reasoning.as_deref().is_none_or(|r| r.trim().is_empty()) {
            m.reasoning = Some(NO_REASONING.to_string());
        }
    }
}

/// A tool's image in the engine's attachment shape (the engine leaves it out for models
/// that cannot read images).
fn attachment(img: &pipishrimp_core::ToolImage) -> ImageAttachment {
    ImageAttachment {
        id: String::new(),
        source: "tool".into(),
        mime: img.mime_type.clone(),
        bytes: img.data.len() * 3 / 4,
        width: None,
        height: None,
        encoding: "base64".into(),
        data: img.data.clone(),
        origPath: None,
        caption: None,
        createdAt: 0,
    }
}

/// `base_url|model` pairs whose endpoint rejected a request with images.
fn refuses_images() -> &'static Mutex<HashSet<String>> {
    static SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(Default::default)
}

/// Replace every image with a note; false when there was none.
fn drop_images(messages: &mut [Message]) -> bool {
    let mut dropped = false;
    for m in messages.iter_mut() {
        if m.attachments.take().is_some_and(|a| !a.is_empty()) {
            m.content
                .push_str("\n[image not shown: this model does not accept images]");
            dropped = true;
        }
    }
    dropped
}

fn mentions_images(error: &str) -> bool {
    let e = error.to_lowercase();
    ["image", "vision", "multimodal"]
        .iter()
        .any(|k| e.contains(k))
}

/// True only when a 400/422 response says this model does not accept image input at all
/// (not rate limits, server errors, or a single oversized/corrupt image).
fn refuses_image_input(error: &ClaudeHttpError) -> bool {
    let ClaudeHttpError::Validation { message, .. } = error else {
        return false;
    };
    says_images_unsupported(message)
}

/// The wording of "this model takes no images", as opposed to one bad image.
fn says_images_unsupported(message: &str) -> bool {
    let e = message.to_lowercase();
    if !mentions_images(&e) {
        return false;
    }
    const PER_IMAGE_OR_TRANSIENT: &[&str] = &[
        "size",
        "large",
        "exceed",
        "too big",
        "dimension",
        "pixel",
        "resolution",
        "corrupt",
        "decode",
        "invalid base64",
        "could not process image",
        "could not load",
        "image format",
        "mime",
    ];
    if PER_IMAGE_OR_TRANSIENT.iter().any(|k| e.contains(k)) {
        return false;
    }
    const UNSUPPORTED: &[&str] = &[
        "not support",
        "does not support",
        "doesn't support",
        "unsupported",
        "only supported by",
        "cannot read",
        "not a vision",
        "no vision",
        "without vision",
        "text-only",
        "text only",
        "not multimodal",
        "invalid content type",
        "unknown variant `image",
        "unknown variant \"image",
        "unknown type `image",
        "unknown type \"image",
    ];
    UNSUPPORTED.iter().any(|k| e.contains(k))
}

/// Whether a failed request may be sent again without its images. Rate limit and server error
/// texts carry the provider's body, which can name a "vision" model or an image service.
fn retry_without_images(error: &ClaudeHttpError) -> bool {
    match error {
        ClaudeHttpError::RateLimit { .. } => false,
        ClaudeHttpError::Network { detail, .. } => {
            detail.as_deref().is_some_and(says_images_unsupported)
        }
        ClaudeHttpError::Provider { message, .. } if message.starts_with("insufficient_quota") => {
            false
        }
        _ => mentions_images(&error.to_string()),
    }
}

/// Known provider ids the engine can use as a hint. Any other OpenAI-style provider stays
/// `custom`: guessed from the key (`sk-ant-`) or the URL it could lose its tools. An
/// Anthropic-style one is still guessed, which is what turns thinking on.
fn provider_hint(cfg: &ProviderConfig) -> Option<&str> {
    match (cfg.id.as_str(), cfg.style) {
        (id @ ("anthropic" | "openai" | "minimax" | "deepseek" | "gemini"), _) => Some(id),
        (_, ProviderStyle::OpenAi) => Some("custom"),
        _ => None,
    }
}

/// Effective provider for one request: the per-turn override (missing fields
/// fall back to the global provider) or the global provider itself.
fn resolve_provider(
    global: Option<ProviderConfig>,
    over: Option<&pipishrimp_protocol::ProviderConfig>,
) -> Result<ProviderConfig> {
    let Some(o) = over else {
        return global.ok_or_else(|| {
            anyhow!("no provider configured (client must send config.set provider)")
        });
    };
    let style = match o.style.as_str() {
        "anthropic" => ProviderStyle::Anthropic,
        "openai" => ProviderStyle::OpenAi,
        other => {
            return Err(anyhow!(
                "unsupported provider style `{other}` in turn override"
            ))
        }
    };
    let pick = |ov: &Option<String>, fallback: Option<&String>| {
        ov.clone()
            .filter(|s| !s.is_empty())
            .or_else(|| fallback.cloned())
    };
    let base_url = pick(&o.base_url, global.as_ref().map(|g| &g.base_url));
    let model = pick(&o.model, global.as_ref().map(|g| &g.model));
    let api_key = pick(&o.api_key, global.as_ref().map(|g| &g.api_key));
    match (base_url, model, api_key) {
        (Some(base_url), Some(model), Some(api_key)) => Ok(ProviderConfig {
            id: o.id.clone(),
            style,
            base_url,
            model,
            api_key,
        }),
        _ => Err(anyhow!(
            "incomplete provider override (needs baseUrl, model and apiKey, directly or from the global provider)"
        )),
    }
}

#[async_trait]
impl LlmClient for EngineLlmClient {
    async fn stream_chat(&self, request: ChatRequest) -> Result<LlmStream> {
        let global = self
            .provider
            .read()
            .map_err(|_| anyhow!("provider lock poisoned"))?
            .clone();
        let cfg = resolve_provider(global, request.provider.as_ref())?;
        let model = request
            .model
            .clone()
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| cfg.model.clone());
        let (mut messages, system) = convert_messages(&request);
        pass_back_reasoning(&mut messages, needs_reasoning_passback(&cfg, &model));
        // An endpoint that refused images once gets none for the rest of the process.
        let image_key = format!("{}|{model}", cfg.base_url);
        if refuses_images().lock().unwrap().contains(&image_key) {
            drop_images(&mut messages);
        }
        let allowed: Vec<String> = request.tools.iter().map(|t| t.name.clone()).collect();
        let no_tools = allowed.is_empty();
        // The engine only knows its built-in tool catalog and filters it by name. Tools the core
        // defines itself (edit_file, spawn_agent, ...) must be handed over with their full spec,
        // otherwise the model never sees them. Catalog tools of the same name keep winning.
        let extra_tools: Vec<serde_json::Value> = request
            .tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.input_schema,
                })
            })
            .collect();

        let request_id = format!("cli-llm-{}", uuid::Uuid::new_v4());
        let (tx, rx) = unbounded_channel::<Item>();
        let sink = Arc::new(ChannelSink {
            tx: tx.clone(),
            request_id: request_id.clone(),
            usage: Arc::default(),
        });
        let http = self.http.clone();
        let abandoned = ABANDONED_USAGE.try_with(Arc::clone).ok();
        let (guard_stash, guard_model) = (sink.usage.clone(), model.clone());

        let effort = request.effort.clone();
        let send = EXTRA_TOOLS.scope(extra_tools, async move {
            let mut malformed_retries = 0;
            let mut messages = messages;
            let res = loop {
                // A retry must not inherit the previous attempt's event.
                sink.usage.lock().unwrap().take();
                let attempt = send_streaming_request(
                    &http,
                    &messages,
                    &cfg.api_key,
                    &model,
                    Some(cfg.base_url.as_str()),
                    system.as_deref(),
                    no_tools,
                    sink.clone(),
                    &request_id,
                    provider_hint(&cfg),
                    Some(cfg.style.as_str()),
                    None,
                    None,
                    Some(&allowed),
                    None,
                )
                .await;
                // A garbled tool call (bad JSON, missing name) is the model's slip, not a
                // reason to abandon the run: ask again before giving up.
                match &attempt {
                    Err(e)
                        if malformed_retries < 2
                            && e.to_string().contains("malformed_tool_call") =>
                    {
                        malformed_retries += 1;
                        // The dropped attempt's text already streamed: the core discards it.
                        // Its tokens were still spent.
                        forward_stashed_usage(&sink, &tx, &model);
                        let _ = tx.send(Ok(LlmChunk::Restart(
                            "the reply had a malformed tool call".into(),
                        )));
                    }
                    // A model we guessed reads images may not: retry once without them.
                    // Only remember the endpoint as non-vision when a 400/422 says so.
                    Err(e) if retry_without_images(e) && drop_images(&mut messages) => {
                        if refuses_image_input(e) {
                            refuses_images().lock().unwrap().insert(image_key.clone());
                        }
                        forward_stashed_usage(&sink, &tx, &model);
                        let _ = tx.send(Ok(LlmChunk::Restart(
                            "the model does not read images; sent again without them".into(),
                        )));
                    }
                    _ => break attempt,
                }
            };
            match res {
                // The stream ended with no finish reason at all: the connection dropped mid-reply.
                // Handing the fragment on would report half an answer (or half a tool call) as done.
                // Emit only provider-reported usage, never estimates filled in by finalize_stream.
                Ok(resp) if resp.truncated && resp.finish_reason.is_none() => {
                    forward_stashed_usage(&sink, &tx, &model);
                    let _ = tx.send(Err(anyhow!(
                        "the connection closed before the model finished its answer"
                    )));
                }
                Ok(resp) => {
                    // Success already reports usage here. Drop the mid-stream event so it
                    // is not counted a second time.
                    sink.usage.lock().unwrap().take();
                    let usage = usage_of(&resp, &model);
                    // Not `truncated`: that is also set for harmless reasons we do not know.
                    let stop = match resp.finish_reason.as_deref() {
                        Some("length" | "max_tokens" | "model_context_window_exceeded") => {
                            Some(StopReason::Cut)
                        }
                        Some("refusal" | "content_filter") => Some(StopReason::Blocked),
                        _ => None,
                    };
                    for c in resp.tool_calls {
                        let _ = tx.send(Ok(LlmChunk::ToolCall(ToolCall {
                            id: c.tool_call_id,
                            name: c.name,
                            arguments: if c.arguments.trim().is_empty() {
                                "{}".into()
                            } else {
                                c.arguments
                            },
                            extra_content: c.extra_content,
                        })));
                    }
                    if let Some(stop) = stop {
                        let _ = tx.send(Ok(LlmChunk::Stop(stop)));
                    }
                    let _ = tx.send(Ok(LlmChunk::Usage(usage)));
                }
                // Not retried as it is: the core tells the model why its call was lost.
                Err(e) if e.to_string().contains("output_limit_tool_call") => {
                    forward_stashed_usage(&sink, &tx, &model);
                    let _ = tx.send(Ok(LlmChunk::Stop(StopReason::CutToolCall)));
                }
                Err(e) => {
                    forward_stashed_usage(&sink, &tx, &model);
                    let _ = tx.send(Err(anyhow!("{e}")));
                }
            }
        });
        // The turn's thinking effort (`ChatRequest::effort`) for the engine's request body.
        let handle = tokio::spawn(REQUEST_EFFORT.scope(effort, send));

        let guard = AbortOnDrop {
            task: handle,
            stash: guard_stash,
            abandoned,
            model: guard_model,
        };
        Ok(Box::pin(futures::stream::unfold(
            (rx, guard),
            |(mut rx, guard)| async move { rx.recv().await.map(|item| (item, (rx, guard))) },
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::new_shared;
    use futures::StreamExt;
    use pipishrimp_core::{ChatMessage, ToolSpec};
    use pipishrimp_protocol::RiskLevel;
    use wiremock::matchers::{header, method, path};

    #[tokio::test]
    async fn reasoning_is_passed_back_to_kimi_only() {
        let call = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
            extra_content: None,
        };
        for (model, expected) in [("kimi-k3", true), ("llama-3.3-70b", false)] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(sse(&[
                    r#"data: {"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
                    "data: [DONE]",
                ]))
                .mount(&server)
                .await;
            let c = client(ProviderStyle::OpenAi, "moonshot", server.uri());
            let mut request = req();
            request.model = Some(model.into());
            request.messages = vec![
                ChatMessage::user("go"),
                ChatMessage {
                    reasoning: Some("I should read it.".into()),
                    ..ChatMessage::assistant("", vec![call.clone()])
                },
                ChatMessage::tool_result("c1", "out", false),
                // stored before reasoning was kept
                ChatMessage::assistant("", vec![call.clone()]),
                ChatMessage::tool_result("c1", "out", false),
            ];
            let mut s = c.stream_chat(request).await.unwrap();
            while let Some(i) = s.next().await {
                i.unwrap();
            }
            let sent = &server.received_requests().await.unwrap()[0];
            let body: serde_json::Value = serde_json::from_slice(&sent.body).unwrap();
            let reasoning: Vec<_> = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] == "assistant")
                .map(|m| m.get("reasoning_content").and_then(|r| r.as_str()))
                .collect();
            let want = if expected {
                vec![Some("I should read it."), Some(NO_REASONING)]
            } else {
                vec![None, None]
            };
            assert_eq!(reasoning, want, "{model}");
        }
    }

    #[test]
    fn a_tool_call_id_with_a_colon_does_not_eat_the_result() {
        let req = ChatRequest {
            model: None,
            system: None,
            messages: vec![
                ChatMessage::assistant(
                    "",
                    vec![pipishrimp_protocol::ToolCall {
                        id: "functions.get_weather:0".into(),
                        name: "get_weather".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                ),
                ChatMessage::tool_result("functions.get_weather:0", "sunny: 21C", false),
            ],
            tools: vec![],
            provider: None,
            effort: None,
        };
        let (out, _) = convert_messages(&req);
        let m = out.last().unwrap();
        assert_eq!(m.tool_call_id.as_deref(), Some("functions.get_weather:0"));
        // what the engine's stripper leaves is exactly the output
        let rest = m.content.strip_prefix("__TOOL_RESULT__:").unwrap();
        assert_eq!(&rest[rest.find(':').unwrap() + 1..], "sunny: 21C");
    }
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn sse(lines: &[&str]) -> ResponseTemplate {
        let mut body = String::new();
        for l in lines {
            body.push_str(l);
            body.push_str("\n\n");
        }
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(body)
    }

    fn client(style: ProviderStyle, id: &str, base: String) -> EngineLlmClient {
        let p = new_shared();
        *p.write().unwrap() = Some(ProviderConfig {
            id: id.into(),
            style,
            base_url: base,
            model: "test-model".into(),
            api_key: "k-123".into(),
        });
        EngineLlmClient::new(p)
    }

    fn req() -> ChatRequest {
        ChatRequest {
            model: None,
            system: Some("be brief".into()),
            messages: vec![ChatMessage::user("hi")],
            tools: vec![ToolSpec::new("read_file", true, RiskLevel::Low)],
            provider: None,
            effort: None,
        }
    }

    async fn collect(c: &EngineLlmClient) -> Vec<LlmChunk> {
        let mut s = c.stream_chat(req()).await.unwrap();
        let mut v = vec![];
        while let Some(i) = s.next().await {
            v.push(i.unwrap());
        }
        v
    }

    fn text_of(chunks: &[LlmChunk]) -> String {
        chunks
            .iter()
            .filter_map(|c| {
                if let LlmChunk::Text(t) = c {
                    Some(t.as_str())
                } else {
                    None
                }
            })
            .collect()
    }

    fn calls_of(chunks: &[LlmChunk]) -> Vec<ToolCall> {
        chunks
            .iter()
            .filter_map(|c| {
                if let LlmChunk::ToolCall(t) = c {
                    Some(t.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Regression: tools the core defines itself (edit_file, spawn_agent, ...) are not in the
    /// engine's built-in catalog. They must still reach the model with their full spec.
    fn core_defined_request() -> ChatRequest {
        let mut spawn = ToolSpec::new("spawn_agent", true, RiskLevel::Low);
        spawn.description = "Spawn a worker".into();
        spawn.input_schema = serde_json::json!({
            "type": "object",
            "properties": {"task": {"type": "string"}},
            "required": ["task"]
        });
        ChatRequest {
            model: None,
            system: None,
            messages: vec![ChatMessage::user("hi")],
            tools: vec![ToolSpec::new("read_file", true, RiskLevel::Low), spawn],
            provider: None,
            effort: None,
        }
    }

    async fn sent_tools(server: &MockServer) -> Vec<serde_json::Value> {
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
        body["tools"].as_array().cloned().unwrap_or_default()
    }

    #[tokio::test]
    async fn a_reply_cut_at_the_output_limit_says_so() {
        for (finish, delta, stop) in [
            ("length", r#"{"content":"half"}"#, StopReason::Cut),
            ("content_filter", r#"{"content":"no"}"#, StopReason::Blocked),
            (
                "length",
                r#"{"tool_calls":[{"index":0,"id":"c","function":{"name":"read_file","arguments":"{\"pa"}}]}"#,
                StopReason::CutToolCall,
            ),
        ] {
            let server = MockServer::start().await;
            let first = format!(r#"data: {{"choices":[{{"index":0,"delta":{delta}}}]}}"#);
            let last = format!(
                r#"data: {{"choices":[{{"index":0,"delta":{{}},"finish_reason":"{finish}"}}]}}"#
            );
            Mock::given(method("POST"))
                .respond_with(sse(&[&first, &last, "data: [DONE]"]))
                // never the same request again
                .expect(1)
                .mount(&server)
                .await;
            let c = client(ProviderStyle::OpenAi, "custom", server.uri());
            let chunks = collect(&c).await;
            assert!(chunks.contains(&LlmChunk::Stop(stop)), "{chunks:?}");
        }
    }

    #[tokio::test]
    async fn a_garbled_tool_call_is_retried_not_fatal() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(sse(&[
                r#"data: {"type":"message_start","message":{"id":"m","model":"test-model","usage":{"input_tokens":1,"output_tokens":0}}}"#,
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"read_file","input":{}}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{not json"}}"#,
                r#"data: {"type":"content_block_stop","index":0}"#,
                r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":3}}"#,
                r#"data: {"type":"message_stop"}"#,
            ]))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(sse(&[
                r#"data: {"type":"message_start","message":{"id":"m2","model":"test-model","usage":{"input_tokens":1,"output_tokens":0}}}"#,
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"second try"}}"#,
                r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#,
                r#"data: {"type":"message_stop"}"#,
            ]))
            .mount(&server)
            .await;
        let c = client(
            ProviderStyle::Anthropic,
            "anthropic",
            format!("{}/v1", server.uri()),
        );
        let mut s = c.stream_chat(core_defined_request()).await.unwrap();
        let mut text = String::new();
        while let Some(item) = s.next().await {
            if let LlmChunk::Text(t) = item.expect("the garbled call must not surface as an error")
            {
                text.push_str(&t);
            }
        }
        assert_eq!(text, "second try");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_stream_that_ends_without_finishing_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(sse(&[
                r#"data: {"type":"message_start","message":{"id":"m","model":"test-model","usage":{"input_tokens":1,"output_tokens":0}}}"#,
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"half an ans"}}"#,
            ]))
            .mount(&server)
            .await;
        let c = client(
            ProviderStyle::Anthropic,
            "anthropic",
            format!("{}/v1", server.uri()),
        );
        let mut s = c.stream_chat(core_defined_request()).await.unwrap();
        let mut failed = None;
        while let Some(item) = s.next().await {
            if let Err(e) = item {
                failed = Some(e.to_string());
            }
        }
        let message = failed.expect("a cut stream must surface as an error");
        assert!(message.contains("connection closed"), "{message}");
    }

    #[tokio::test]
    async fn truncated_openai_stream_without_usage_emits_no_usage() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(&[
                r#"data: {"id":"1","model":"test-model","choices":[{"index":0,"delta":{"role":"assistant","content":"half an answer"}}]}"#,
            ]))
            .mount(&server)
            .await;
        let c = client(
            ProviderStyle::OpenAi,
            "openai",
            format!("{}/v1", server.uri()),
        );
        let mut s = c.stream_chat(req()).await.unwrap();
        let mut items = Vec::new();
        while let Some(item) = s.next().await {
            items.push(item);
        }
        let err = items
            .iter()
            .find_map(|item| item.as_ref().err())
            .expect("expected error");
        assert!(err.to_string().contains("connection closed"), "{err}");
        assert!(
            items
                .iter()
                .all(|item| !matches!(item, Ok(LlmChunk::Usage(_)))),
            "estimated usage must not be emitted: {items:?}"
        );
    }

    #[tokio::test]
    async fn truncated_openai_stream_reports_provider_usage_without_estimates() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(&[
                r#"data: {"id":"1","model":"test-model","choices":[{"index":0,"delta":{"role":"assistant","content":"half an answer"}}],"usage":{"prompt_tokens":0,"completion_tokens":3}}"#,
            ]))
            .mount(&server)
            .await;
        let c = client(
            ProviderStyle::OpenAi,
            "openai",
            format!("{}/v1", server.uri()),
        );
        let mut s = c.stream_chat(req()).await.unwrap();
        let mut items = Vec::new();
        while let Some(item) = s.next().await {
            items.push(item);
        }
        let err_pos = items
            .iter()
            .position(Result::is_err)
            .expect("expected error");
        let usages: Vec<_> = items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| match item {
                Ok(LlmChunk::Usage(u)) => Some((i, u)),
                _ => None,
            })
            .collect();
        assert_eq!(usages.len(), 1, "{items:?}");
        assert!(usages[0].0 < err_pos, "{items:?}");
        assert_eq!(
            (usages[0].1.input_tokens, usages[0].1.output_tokens),
            (0, 3)
        );
    }

    #[tokio::test]
    async fn truncated_anthropic_stream_reports_message_start_usage_without_estimates() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(sse(&[
                r#"data: {"type":"message_start","message":{"id":"m","model":"test-model","usage":{"input_tokens":17,"output_tokens":0}}}"#,
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"half an answer"}}"#,
            ]))
            .mount(&server)
            .await;
        let c = client(
            ProviderStyle::Anthropic,
            "anthropic",
            format!("{}/v1", server.uri()),
        );
        let mut s = c.stream_chat(req()).await.unwrap();
        let mut items = Vec::new();
        while let Some(item) = s.next().await {
            items.push(item);
        }
        let err_pos = items
            .iter()
            .position(Result::is_err)
            .expect("expected error");
        let usages: Vec<_> = items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| match item {
                Ok(LlmChunk::Usage(u)) => Some((i, u)),
                _ => None,
            })
            .collect();
        assert_eq!(usages.len(), 1, "{items:?}");
        assert!(usages[0].0 < err_pos, "{items:?}");
        assert_eq!(
            (usages[0].1.input_tokens, usages[0].1.output_tokens),
            (17, 0)
        );
    }

    #[tokio::test]
    async fn anthropic_request_includes_core_defined_tools() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(sse(&[
                r#"data: {"type":"message_start","message":{"id":"m","model":"test-model","usage":{"input_tokens":1,"output_tokens":0}}}"#,
                r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
                r#"data: {"type":"message_stop"}"#,
            ]))
            .mount(&server)
            .await;
        let c = client(
            ProviderStyle::Anthropic,
            "anthropic",
            format!("{}/v1", server.uri()),
        );
        let mut s = c.stream_chat(core_defined_request()).await.unwrap();
        while s.next().await.is_some() {}
        let tools = sent_tools(&server).await;
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(
            names.contains(&"read_file") && names.contains(&"spawn_agent"),
            "{names:?}"
        );
        let spawn = tools.iter().find(|t| t["name"] == "spawn_agent").unwrap();
        assert_eq!(spawn["input_schema"]["required"][0], "task");
        assert_eq!(
            names.iter().filter(|n| **n == "read_file").count(),
            1,
            "no duplicates"
        );
        assert!(
            !names.contains(&"write_file"),
            "catalog tools not allowed stay filtered out: {names:?}"
        );
    }

    /// The turn's effort reaches the request body of an adaptive-thinking Claude model.
    #[tokio::test]
    async fn the_turn_effort_reaches_the_request_body() {
        for (effort, want) in [(Some("low"), Some("low")), (None, None)] {
            if effort.is_none() && std::env::var("PIPISHRIMP_EFFORT").is_ok() {
                continue; // the env var would set one
            }
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/messages"))
                .respond_with(sse(&[
                    r#"data: {"type":"message_start","message":{"id":"m","model":"test-model","usage":{"input_tokens":1,"output_tokens":0}}}"#,
                    r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
                    r#"data: {"type":"message_stop"}"#,
                ]))
                .mount(&server)
                .await;
            let c = client(
                ProviderStyle::Anthropic,
                "anthropic",
                format!("{}/v1", server.uri()),
            );
            let mut s = c
                .stream_chat(ChatRequest {
                    model: Some("claude-haiku-5-5".into()),
                    effort: effort.map(Into::into),
                    ..req()
                })
                .await
                .unwrap();
            while s.next().await.is_some() {}
            let reqs = server.received_requests().await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
            assert_eq!(
                body["output_config"]["effort"].as_str(),
                want,
                "{}",
                body["output_config"]
            );
        }
    }

    /// The core's schema of a tool reaches the model, not the engine catalog's older one
    /// (`read_file` there has no offset/limit, `search_files` an `extensions` the tool rejects).
    #[tokio::test]
    async fn the_cores_tool_schema_replaces_the_catalog_one() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(sse(&[
                r#"data: {"type":"message_start","message":{"id":"m","model":"test-model","usage":{"input_tokens":1,"output_tokens":0}}}"#,
                r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
                r#"data: {"type":"message_stop"}"#,
            ]))
            .mount(&server)
            .await;
        let c = client(
            ProviderStyle::Anthropic,
            "anthropic",
            format!("{}/v1", server.uri()),
        );
        let tools =
            pipishrimp_core::ToolExecutor::list_tools(&crate::tools::EngineToolExecutor::new());
        let mut s = c
            .stream_chat(ChatRequest {
                model: None,
                system: None,
                messages: vec![ChatMessage::user("hi")],
                tools,
                provider: None,
                effort: None,
            })
            .await
            .unwrap();
        while s.next().await.is_some() {}
        let sent = sent_tools(&server).await;
        let read = sent.iter().find(|t| t["name"] == "read_file").unwrap();
        assert!(
            read["input_schema"]["properties"]["offset"].is_object(),
            "{read}"
        );
        let search = sent.iter().find(|t| t["name"] == "search_files").unwrap();
        assert!(
            search["input_schema"]["properties"]["extensions"].is_null(),
            "{search}"
        );
        assert!(
            search["input_schema"]["properties"]["glob"].is_object(),
            "{search}"
        );
    }

    #[tokio::test]
    async fn openai_request_includes_core_defined_tools() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(&[
                r#"data: {"id":"1","model":"test-model","choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                "data: [DONE]",
            ]))
            .mount(&server)
            .await;
        let c = client(
            ProviderStyle::OpenAi,
            "openai",
            format!("{}/v1", server.uri()),
        );
        let mut s = c.stream_chat(core_defined_request()).await.unwrap();
        while s.next().await.is_some() {}
        let tools = sent_tools(&server).await;
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert!(
            names.contains(&"read_file") && names.contains(&"spawn_agent"),
            "{names:?}"
        );
        let spawn = tools
            .iter()
            .find(|t| t["function"]["name"] == "spawn_agent")
            .unwrap();
        assert_eq!(spawn["type"], "function");
        assert_eq!(spawn["function"]["parameters"]["required"][0], "task");
        assert!(!names.contains(&"write_file"), "{names:?}");
    }

    #[tokio::test]
    async fn anthropic_text_and_tool_call() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "k-123"))
            .respond_with(sse(&[
                r#"data: {"type":"message_start","message":{"id":"m","model":"test-model","usage":{"input_tokens":11,"output_tokens":0}}}"#,
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}"#,
                r#"data: {"type":"content_block_stop","index":0}"#,
                r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"read_file","input":{}}}"#,
                r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
                r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"a.txt\"}"}}"#,
                r#"data: {"type":"content_block_stop","index":1}"#,
                r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}"#,
                r#"data: {"type":"message_stop"}"#,
            ]))
            .mount(&server)
            .await;
        let c = client(
            ProviderStyle::Anthropic,
            "anthropic",
            format!("{}/v1", server.uri()),
        );
        let chunks = collect(&c).await;
        assert_eq!(text_of(&chunks), "Hello");
        let calls = calls_of(&chunks);
        assert_eq!(calls.len(), 1, "{chunks:?}");
        assert_eq!(calls[0].id, "toolu_1");
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&calls[0].arguments).unwrap()["path"],
            "a.txt"
        );
        let usages: Vec<_> = chunks
            .iter()
            .filter_map(|c| match c {
                LlmChunk::Usage(u) => Some(u),
                _ => None,
            })
            .collect();
        assert_eq!(usages.len(), 1, "{chunks:?}");
        assert!(usages[0].output_tokens > 0);
    }

    #[tokio::test]
    async fn openai_error_reports_latest_usage_once_before_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(&[
                r#"data: {"id":"1","model":"test-model","choices":[{"index":0,"delta":{"content":"a"}}],"usage":{"prompt_tokens":10,"completion_tokens":2}}"#,
                r#"data: {"id":"1","choices":[{"index":0,"delta":{"content":"b"}}],"usage":{"prompt_tokens":10,"completion_tokens":7}}"#,
                r#"data: {"id":"1","choices":[{"index":0,"delta":{"content":"c"}}],"usage":{"prompt_tokens":10,"completion_tokens":15}}"#,
                r#"data: {"error":{"message":"boom"}}"#,
            ]))
            .mount(&server)
            .await;
        let c = client(
            ProviderStyle::OpenAi,
            "openai",
            format!("{}/v1", server.uri()),
        );
        let mut s = c.stream_chat(req()).await.unwrap();
        let mut items = Vec::new();
        while let Some(item) = s.next().await {
            items.push(item);
        }
        let err_pos = items
            .iter()
            .position(Result::is_err)
            .expect("expected error");
        let usages: Vec<_> = items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| match item {
                Ok(LlmChunk::Usage(u)) => Some((i, u)),
                _ => None,
            })
            .collect();
        assert_eq!(usages.len(), 1, "{items:?}");
        assert!(usages[0].0 < err_pos, "{items:?}");
        assert_eq!(
            (usages[0].1.input_tokens, usages[0].1.output_tokens),
            (10, 15)
        );
    }

    #[tokio::test]
    async fn malformed_tool_call_reports_usage_once_before_restart() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(sse(&[
                r#"data: {"type":"message_start","message":{"id":"m","model":"test-model","usage":{"input_tokens":17,"output_tokens":0}}}"#,
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"read_file","input":{}}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{not json"}}"#,
                r#"data: {"type":"content_block_stop","index":0}"#,
            ]))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(sse(&[
                r#"data: {"type":"message_start","message":{"id":"m2","model":"test-model","usage":{"input_tokens":20,"output_tokens":0}}}"#,
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#,
                r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}"#,
                r#"data: {"type":"message_stop"}"#,
            ]))
            .mount(&server)
            .await;
        let c = client(
            ProviderStyle::Anthropic,
            "anthropic",
            format!("{}/v1", server.uri()),
        );
        let chunks = collect(&c).await;
        let restart_pos = chunks
            .iter()
            .position(|c| matches!(c, LlmChunk::Restart(_)))
            .expect("expected restart");
        let usages: Vec<_> = chunks
            .iter()
            .enumerate()
            .filter_map(|(i, c)| match c {
                LlmChunk::Usage(u) => Some((i, u)),
                _ => None,
            })
            .collect();
        assert_eq!(usages.len(), 2, "{chunks:?}");
        assert!(usages[0].0 < restart_pos, "{chunks:?}");
        assert_eq!(
            (usages[0].1.input_tokens, usages[0].1.output_tokens),
            (17, 0)
        );
        assert!(usages[1].0 > restart_pos, "{chunks:?}");
        assert_eq!(
            (usages[1].1.input_tokens, usages[1].1.output_tokens),
            (20, 5)
        );
    }

    #[tokio::test]
    async fn openai_text_and_tool_call() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer k-123"))
            .respond_with(sse(&[
                r#"data: {"id":"1","model":"test-model","choices":[{"index":0,"delta":{"role":"assistant","content":"Hi "}}]}"#,
                r#"data: {"id":"1","choices":[{"index":0,"delta":{"content":"there"}}]}"#,
                r#"data: {"id":"1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"read_file","arguments":""}}]}}]}"#,
                r#"data: {"id":"1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}}]}}]}"#,
                r#"data: {"id":"1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.txt\"}"}}]}}]}"#,
                r#"data: {"id":"1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":3}}"#,
                "data: [DONE]",
            ]))
            .mount(&server)
            .await;
        let c = client(
            ProviderStyle::OpenAi,
            "openai",
            format!("{}/v1", server.uri()),
        );
        let chunks = collect(&c).await;
        assert_eq!(text_of(&chunks), "Hi there");
        let calls = calls_of(&chunks);
        assert_eq!(calls.len(), 1, "{chunks:?}");
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&calls[0].arguments).unwrap()["path"],
            "a.txt"
        );
    }

    #[tokio::test]
    async fn http_error_surfaces_as_stream_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(401).set_body_string("{\"error\":{\"message\":\"bad key\"}}"),
            )
            .mount(&server)
            .await;
        let c = client(
            ProviderStyle::OpenAi,
            "openai",
            format!("{}/v1", server.uri()),
        );
        let mut s = c.stream_chat(req()).await.unwrap();
        let mut saw_err = false;
        while let Some(i) = s.next().await {
            if i.is_err() {
                saw_err = true;
            }
        }
        assert!(saw_err);
    }

    #[tokio::test]
    async fn missing_provider_is_an_error() {
        let c = EngineLlmClient::new(new_shared());
        assert!(c.stream_chat(req()).await.is_err());
    }

    #[test]
    fn provider_override_wins_and_falls_back_field_by_field() {
        let global = ProviderConfig {
            id: "g".into(),
            style: ProviderStyle::Anthropic,
            base_url: "http://global".into(),
            model: "gm".into(),
            api_key: "gk".into(),
        };
        let over = pipishrimp_protocol::ProviderConfig {
            id: "agent".into(),
            style: "openai".into(),
            base_url: Some("http://agent/v1".into()),
            model: None,
            api_key: Some("ak".into()),
        };
        let got = resolve_provider(Some(global.clone()), Some(&over)).unwrap();
        assert_eq!(got.style, ProviderStyle::OpenAi);
        assert_eq!(got.base_url, "http://agent/v1");
        assert_eq!(got.model, "gm"); // fell back
        assert_eq!(got.api_key, "ak");
        // no override: global as is; nothing at all: error
        assert_eq!(resolve_provider(Some(global), None).unwrap().id, "g");
        assert!(resolve_provider(None, None).is_err());
        // incomplete override without a global provider
        assert!(resolve_provider(None, Some(&over)).is_err());
        // bad style
        let bad = pipishrimp_protocol::ProviderConfig {
            style: "weird".into(),
            ..over
        };
        assert!(resolve_provider(None, Some(&bad)).is_err());
    }

    /// A screenshot from a tool, then the request as each provider style sends it.
    async fn sent_with_screenshot(style: ProviderStyle, id: &str) -> serde_json::Value {
        let server = MockServer::start().await;
        let done_openai = sse(&[
            r#"data: {"id":"1","model":"test-model","choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
            "data: [DONE]",
        ]);
        let done_anthropic = sse(&[
            r#"data: {"type":"message_start","message":{"id":"m","model":"test-model","usage":{"input_tokens":1,"output_tokens":0}}}"#,
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
            r#"data: {"type":"message_stop"}"#,
        ]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(done_openai)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(done_anthropic)
            .mount(&server)
            .await;
        let c = client(style, id, format!("{}/v1", server.uri()));
        let call = ToolCall {
            id: "c1".into(),
            name: "browser_take_screenshot".into(),
            arguments: "{}".into(),
            extra_content: None,
        };
        let mut r = req();
        r.messages = vec![
            ChatMessage::user("what is on the page?"),
            ChatMessage::assistant("", vec![call]),
            ChatMessage {
                images: vec![pipishrimp_core::ToolImage {
                    mime_type: "image/png".into(),
                    data: "iVBORw0KGgo=".into(),
                }],
                ..ChatMessage::tool_result("c1", "[image attached: image/png, 0 KB]", false)
            },
        ];
        let mut s = c.stream_chat(r).await.unwrap();
        while s.next().await.is_some() {}
        let reqs = server.received_requests().await.unwrap();
        serde_json::from_slice(&reqs[0].body).unwrap()
    }

    #[tokio::test]
    async fn tool_screenshots_reach_vision_models() {
        let body = sent_with_screenshot(ProviderStyle::Anthropic, "anthropic").await;
        let result = &body["messages"][2]["content"][0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["content"][1]["source"]["media_type"], "image/png");
        assert_eq!(result["content"][1]["source"]["data"], "iVBORw0KGgo=");

        let body = sent_with_screenshot(ProviderStyle::OpenAi, "openai").await;
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[4]["role"], "user");
        assert_eq!(
            msgs[4]["content"][1]["image_url"]["url"],
            "data:image/png;base64,iVBORw0KGgo="
        );

        // DeepSeek reads no images: the request stays valid and says so.
        let body = sent_with_screenshot(ProviderStyle::OpenAi, "deepseek").await;
        assert!(!body.to_string().contains("iVBORw0KGgo="));
        assert!(body["messages"][3]["content"]
            .as_str()
            .unwrap()
            .contains("image not shown"));
    }

    #[tokio::test]
    async fn an_endpoint_that_refuses_images_is_retried_and_remembered_without_them() {
        use wiremock::matchers::body_string_contains;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("image_url"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"error":{"message":"Invalid content type. image_url is only supported by certain models."}}"#,
            ))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(&[
                r#"data: {"id":"1","model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                "data: [DONE]",
            ]))
            .mount(&server)
            .await;
        // A custom endpoint serving a model we guess reads images.
        let p = new_shared();
        *p.write().unwrap() = Some(ProviderConfig {
            id: "custom".into(),
            style: ProviderStyle::OpenAi,
            base_url: format!("{}/v1", server.uri()),
            model: "some/claude-lookalike".into(),
            api_key: "k".into(),
        });
        let c = EngineLlmClient::new(p);
        let call = ToolCall {
            id: "c1".into(),
            name: "shot".into(),
            arguments: "{}".into(),
            extra_content: None,
        };
        let mut r = req();
        r.messages = vec![
            ChatMessage::user("look"),
            ChatMessage::assistant("", vec![call]),
            ChatMessage {
                images: vec![pipishrimp_core::ToolImage {
                    mime_type: "image/png".into(),
                    data: "iVBORw0KGgo=".into(),
                }],
                ..ChatMessage::tool_result("c1", "[image attached]", false)
            },
        ];
        for _ in 0..2 {
            let mut s = c.stream_chat(r.clone()).await.unwrap();
            let mut text = String::new();
            while let Some(item) = s.next().await {
                if let LlmChunk::Text(t) = item.expect("the refusal must not surface") {
                    text.push_str(&t);
                }
            }
            assert_eq!(text, "ok");
        }
        let bodies: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect();
        // Refused once, retried without the image; the second turn skips the image up front.
        assert_eq!(bodies.len(), 3);
        assert!(bodies[0].contains("image_url"));
        assert!(!bodies[1].contains("image_url") && bodies[1].contains("image not shown"));
        assert!(!bodies[2].contains("image_url"));
    }

    #[tokio::test]
    async fn compatible_provider_with_anthropic_key_and_deepseek_url_keeps_tools_and_limits() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/deepseek/v1/chat/completions"))
            .respond_with(sse(&[
                r#"data: {"id":"1","model":"deepseek-reasoner","choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                "data: [DONE]",
            ]))
            .mount(&server)
            .await;
        let p = new_shared();
        *p.write().unwrap() = Some(ProviderConfig {
            id: "openai-compatible".into(),
            style: ProviderStyle::OpenAi,
            base_url: format!("{}/deepseek/v1", server.uri()),
            model: "deepseek-reasoner".into(),
            api_key: "sk-ant-proxy-key".into(),
        });
        let c = EngineLlmClient::new(p);
        let mut s = c.stream_chat(core_defined_request()).await.unwrap();
        while s.next().await.is_some() {}
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
        let names: Vec<&str> = body["tools"]
            .as_array()
            .expect("tools must not be stripped")
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert!(
            names.contains(&"read_file") && names.contains(&"spawn_agent"),
            "{names:?}"
        );
        assert_eq!(body["max_tokens"], 32_768, "{body}");
    }

    #[test]
    fn refuses_image_input_requires_unsupported_client_error() {
        let val = |m: &str| ClaudeHttpError::Validation {
            field: "request".into(),
            message: m.into(),
        };
        assert!(refuses_image_input(&val(
            "Invalid content type. image_url is only supported by certain models."
        )));
        assert!(refuses_image_input(&val(
            "This model does not support image input."
        )));
        assert!(refuses_image_input(&val(
            "model does not support multimodal"
        )));
        assert!(refuses_image_input(&val("vision is not supported")));
        assert!(refuses_image_input(&val(
            "unknown variant `image_url`, expected `text`"
        )));

        assert!(!refuses_image_input(&val("image exceeds 5 MB")));
        assert!(!refuses_image_input(&val("could not decode image data")));
        assert!(!refuses_image_input(&val("image too large")));
        assert!(!refuses_image_input(&val(
            "unsupported image format: image/bmp"
        )));
        assert!(!refuses_image_input(&ClaudeHttpError::RateLimit {
            retry_after: Some(1),
            detail: None,
        }));
        assert!(!refuses_image_input(&ClaudeHttpError::Network {
            retryable: true,
            detail: Some("HTTP 500: vision backend down".into()),
        }));
        assert!(!refuses_image_input(&ClaudeHttpError::Provider {
            provider: "http".into(),
            message: "HTTP 413: image too large".into(),
        }));
    }

    #[tokio::test]
    async fn transient_image_error_retries_without_disabling_future_images() {
        use wiremock::matchers::body_string_contains;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("image_url"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_string(r#"{"error":{"message":"image exceeds 5 MB maximum size"}}"#),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(sse(&[
                r#"data: {"id":"1","model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                "data: [DONE]",
            ]))
            .mount(&server)
            .await;
        let p = new_shared();
        *p.write().unwrap() = Some(ProviderConfig {
            id: "custom".into(),
            style: ProviderStyle::OpenAi,
            base_url: format!("{}/v1", server.uri()),
            model: "some/claude-transient-test".into(),
            api_key: "k".into(),
        });
        let c = EngineLlmClient::new(p);
        let call = ToolCall {
            id: "c1".into(),
            name: "shot".into(),
            arguments: "{}".into(),
            extra_content: None,
        };
        let mut r = req();
        r.messages = vec![
            ChatMessage::user("look"),
            ChatMessage::assistant("", vec![call]),
            ChatMessage {
                images: vec![pipishrimp_core::ToolImage {
                    mime_type: "image/png".into(),
                    data: "iVBORw0KGgo=".into(),
                }],
                ..ChatMessage::tool_result("c1", "[image attached]", false)
            },
        ];
        for _ in 0..2 {
            let mut s = c.stream_chat(r.clone()).await.unwrap();
            let mut text = String::new();
            while let Some(item) = s.next().await {
                if let LlmChunk::Text(t) = item.expect("retry without images should succeed") {
                    text.push_str(&t);
                }
            }
            assert_eq!(text, "ok");
        }
        let bodies: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect();
        // Both turns still try the image first (endpoint was NOT added to refuses_images).
        assert_eq!(bodies.len(), 4);
        assert!(bodies[0].contains("image_url"));
        assert!(!bodies[1].contains("image_url"));
        assert!(bodies[2].contains("image_url"));
        assert!(!bodies[3].contains("image_url"));
    }

    #[test]
    fn a_server_error_drops_images_only_when_it_says_they_are_unsupported() {
        let server = |d: &str| ClaudeHttpError::Network {
            retryable: true,
            detail: Some(d.into()),
        };
        assert!(!retry_without_images(&server(
            "HTTP 503: image service unavailable"
        )));
        assert!(retry_without_images(&server(
            "HTTP 500: this model does not support image input"
        )));
    }

    #[tokio::test]
    async fn a_rate_limit_or_empty_account_naming_vision_keeps_the_images() {
        for body in [
            r#"{"error":{"message":"Rate limit reached for model `x-vision`"}}"#,
            r#"{"error":{"message":"No credit for `x-vision`","code":"insufficient_quota"}}"#,
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(429)
                        .insert_header("retry-after", "0")
                        .set_body_string(body),
                )
                .mount(&server)
                .await;
            let p = new_shared();
            *p.write().unwrap() = Some(ProviderConfig {
                id: "custom".into(),
                style: ProviderStyle::OpenAi,
                base_url: format!("{}/v1", server.uri()),
                model: "some/claude-vision-429-test".into(),
                api_key: "k".into(),
            });
            let call = ToolCall {
                id: "c1".into(),
                name: "shot".into(),
                arguments: "{}".into(),
                extra_content: None,
            };
            let mut r = req();
            r.messages = vec![
                ChatMessage::user("look"),
                ChatMessage::assistant("", vec![call]),
                ChatMessage {
                    images: vec![pipishrimp_core::ToolImage {
                        mime_type: "image/png".into(),
                        data: "iVBORw0KGgo=".into(),
                    }],
                    ..ChatMessage::tool_result("c1", "[image attached]", false)
                },
            ];
            let mut s = EngineLlmClient::new(p).stream_chat(r).await.unwrap();
            let mut failed = false;
            while let Some(item) = s.next().await {
                failed |= item.is_err();
            }
            assert!(failed, "{body}");
            for sent in server.received_requests().await.unwrap() {
                let sent = String::from_utf8_lossy(&sent.body).into_owned();
                assert!(sent.contains("image_url"), "{sent}");
            }
        }
    }

    #[test]
    fn tool_results_become_engine_tool_messages() {
        let r = ChatRequest {
            model: None,
            system: None,
            messages: vec![
                ChatMessage::user("q"),
                ChatMessage::assistant(
                    "",
                    vec![ToolCall {
                        id: "c1".into(),
                        name: "n".into(),
                        arguments: "{}".into(),
                        extra_content: None,
                    }],
                ),
                ChatMessage::tool_result("c1", "out", false),
            ],
            tools: vec![],
            provider: None,
            effort: None,
        };
        let (m, sys) = convert_messages(&r);
        assert!(sys.is_none());
        assert_eq!(m.len(), 3);
        assert_eq!(m[2].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(m[2].content, "__TOOL_RESULT__:c1:out");
        assert_eq!(m[1].tool_calls.as_ref().unwrap()[0].tool_call_id, "c1");
    }

    #[tokio::test]
    async fn dropping_an_anthropic_reply_leaves_its_reported_usage() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 8192];
            let _ = socket.read(&mut request).await;
            let reply = concat!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
                r#"data: {"type":"message_start","message":{"id":"m","model":"test-model","usage":{"input_tokens":17,"output_tokens":0}}}"#,
                "\n\n",
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"half"}}"#,
                "\n\n",
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
            // The reply stays open until the test ends.
            std::future::pending::<()>().await;
            drop(socket);
        });
        let c = client(
            ProviderStyle::Anthropic,
            "anthropic",
            format!("http://{addr}/v1"),
        );
        let slot = Arc::new(Mutex::new(None));
        let mut s = ABANDONED_USAGE
            .scope(slot.clone(), c.stream_chat(req()))
            .await
            .unwrap();
        assert!(matches!(s.next().await, Some(Ok(LlmChunk::Text(_)))));
        drop(s);
        let usage: TokenUsage = slot.lock().unwrap().take().expect("usage left behind");
        assert_eq!(usage.input_tokens, 17);
    }
}
