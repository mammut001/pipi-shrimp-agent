#![allow(dead_code)]
/**
 * Stream Parser
 *
 * Unified SSE streaming implementation that separates:
 * - SSE frame reading (bytes -> lines -> data strings)
 * - Semantic parsing (delegates to ProviderAdapter)
 *
 * Design goals:
 * - Single streaming implementation for all providers
 * - SSE reading is provider-agnostic
 * - Semantic parsing is delegated to adapter's parse_stream_chunk
 * - Unified event format: claude-token / claude-reasoning / claude-tool-use
 */
use futures::stream::StreamExt;
use reqwest::Response;
use crate::events::SharedEventSink;

use crate::utils::{AppError, AppResult};

use super::http::{get_adapter_for_config, StreamContext, StreamEvent};
use super::provider::ResolvedProviderConfig;

/// Parse a single SSE data line into a string
///
/// Handles:
/// - "data: " prefix removal
/// - "[DONE]" marker detection
/// - Empty line handling
pub fn parse_sse_data_line(line: &str) -> Option<String> {
    let line = line.trim();

    // SSE allows "data:" with an optional single space before the payload.
    // Some providers emit "data:{...}" without a space; accept both so a
    // format difference does not silently drop every streamed chunk.
    let data_str = line.strip_prefix("data:")?;
    let data_str = data_str.strip_prefix(' ').unwrap_or(data_str);

    // Empty or [DONE] marker — [DONE] is handled separately via `is_sse_done_line`.
    if data_str.is_empty() || data_str == "[DONE]" {
        return None;
    }

    Some(data_str.to_string())
}

/// True when the SSE line is the OpenAI-style stream terminator `data: [DONE]`.
pub fn is_sse_done_line(line: &str) -> bool {
    let line = line.trim();
    let Some(data_str) = line.strip_prefix("data:") else {
        return false;
    };
    let data_str = data_str.strip_prefix(' ').unwrap_or(data_str);
    data_str == "[DONE]"
}

/// Consume any leftover bytes that never saw a trailing newline when the
/// provider closed the socket. Without this, the last token(s) on a truncated
/// or newline-less final chunk are silently dropped.
pub fn take_sse_buffer_remainder(buffer: &mut Vec<u8>) -> Option<String> {
    if buffer.is_empty() {
        return None;
    }
    let line = String::from_utf8_lossy(buffer).trim().to_string();
    buffer.clear();
    if line.is_empty() {
        return None;
    }
    if is_sse_done_line(&line) {
        // Represent Done as a sentinel the caller can detect.
        return Some(String::from("[DONE]"));
    }
    parse_sse_data_line(&line)
}

/// Parse SSE data string into StreamEvents using the appropriate adapter
///
/// Returns events to emit to frontend and accumulates state in ctx.
pub fn parse_stream_data(
    data: &str,
    config: &ResolvedProviderConfig,
    ctx: &mut StreamContext,
) -> AppResult<Vec<StreamEvent>> {
    let adapter = get_adapter_for_config(config);
    adapter.parse_stream_chunk(data, ctx)
}

/// Stream a response using the unified stream parser
///
/// This function:
/// 1. Reads SSE frames from the response
/// 2. Parses each frame using the provider's adapter
/// 3. Emits events to the frontend window
///
/// Returns the final ChatResponse after all chunks are processed.
pub async fn stream_response(
    response: Response,
    config: &ResolvedProviderConfig,
    window: Option<SharedEventSink>,
    estimated_input: i32,
    session_id: Option<String>,
    no_tools: bool,
) -> AppResult<super::message::ChatResponse> {
    let adapter = get_adapter_for_config(config);
    let mut ctx = StreamContext::new_with_no_tools(estimated_input, window, session_id, no_tools);

    // Stream response body
    let mut stream = response.bytes_stream();
    let mut buffer = Vec::new();

    while let Some(chunk_result) = stream.next().await {
        let chunk = match chunk_result {
            Ok(c) => c,
            Err(e) => {
                return Err(AppError::ProcessError(format!("Stream error: {}", e)));
            }
        };

        buffer.extend_from_slice(&chunk);

        while let Some(newline_pos) = buffer.iter().position(|&byte| byte == b'\n') {
            let line_bytes = buffer.drain(..=newline_pos).collect::<Vec<u8>>();
            let line = String::from_utf8_lossy(&line_bytes).trim().to_string();

            if is_sse_done_line(&line) {
                if ctx.finish_reason.is_none() {
                    ctx.finish_reason = Some("done".to_string());
                }
                return adapter.finalize_stream(ctx, config);
            }

            let data_str = match parse_sse_data_line(&line) {
                Some(s) => s,
                None => continue,
            };

            match adapter.parse_stream_chunk(&data_str, &mut ctx) {
                Ok(events) => {
                    for event in &events {
                        match event {
                            // Soft terminal only: finish_reason may arrive before a
                            // usage-only trailing frame (`stream_options.include_usage`).
                            // Keep consuming until `[DONE]` / EOF so usage is not dropped.
                            StreamEvent::Done => {}
                            StreamEvent::Error(msg) => {
                                return Err(AppError::ProcessError(format!(
                                    "Stream error: {}",
                                    msg
                                )));
                            }
                            _ => {}
                        }
                    }
                }
                Err(e) => {
                    let is_tool_protocol_error = e.message.contains("malformed_tool_call");
                    if is_tool_protocol_error {
                        return Err(e);
                    }

                    // Log non-fatal parse errors but continue streaming
                    eprintln!("⚠️ Failed to parse stream chunk: {}", e);
                }
            }
        }
    }

    // Flush leftover bytes that never received a trailing newline (common on
    // abrupt provider close / truncated streams). Without this, the last
    // token(s) are silently dropped and the UI shows a half-visible reply.
    if let Some(remainder) = take_sse_buffer_remainder(&mut buffer) {
        if remainder == "[DONE]" {
            if ctx.finish_reason.is_none() {
                ctx.finish_reason = Some("done".to_string());
            }
        } else {
            match adapter.parse_stream_chunk(&remainder, &mut ctx) {
                Ok(events) => {
                    for event in &events {
                        if let StreamEvent::Error(msg) = event {
                            return Err(AppError::ProcessError(format!(
                                "Stream error: {}",
                                msg
                            )));
                        }
                    }
                }
                Err(e) => {
                    let is_tool_protocol_error = e.message.contains("malformed_tool_call");
                    if is_tool_protocol_error {
                        return Err(e);
                    }
                    eprintln!("⚠️ Failed to parse trailing stream chunk: {}", e);
                }
            }
        }
    }

    // Stream ended without explicit Done — finalize anyway (may be truncated).
    adapter.finalize_stream(ctx, config)
}

/// Extract content from a plain (non-SSE) response
pub fn parse_plain_response(
    body: serde_json::Value,
    config: &ResolvedProviderConfig,
) -> AppResult<super::message::ChatResponse> {
    let adapter = get_adapter_for_config(config);
    adapter.parse_response(body, config)
}

/// Split content that may contain inline <think>...</think> tags
///
/// Returns iterator of (segment, is_reasoning) tuples.
pub struct ThinkSegmentIter<'a> {
    content: &'a str,
    in_think: bool,
    pos: usize,
}

impl<'a> ThinkSegmentIter<'a> {
    pub fn new(content: &'a str) -> Self {
        Self {
            content,
            in_think: false,
            pos: 0,
        }
    }
}

impl<'a> Iterator for ThinkSegmentIter<'a> {
    type Item = (&'a str, bool);

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.content.len() {
            return None;
        }

        if self.in_think {
            // Looking for </think>
            if let Some(end) = self.content[self.pos..].find("</think>") {
                let segment = &self.content[self.pos..self.pos + end];
                self.pos += end + 8; // Skip </think>
                self.in_think = false;
                Some((segment, true))
            } else {
                // No closing tag, rest is thinking
                let segment = &self.content[self.pos..];
                self.pos = self.content.len();
                Some((segment, true))
            }
        } else {
            // Looking for <think>
            if let Some(start) = self.content[self.pos..].find("<think>") {
                if start > 0 {
                    // Text before <think>
                    let segment = &self.content[self.pos..self.pos + start];
                    self.pos += start;
                    return Some((segment, false));
                }
                // <think> at current position
                self.pos += 7; // Skip <think>
                self.in_think = true;
                self.next() // Recurse to handle think content
            } else {
                // No more <think>, rest is text
                let segment = &self.content[self.pos..];
                self.pos = self.content.len();
                Some((segment, false))
            }
        }
    }
}

/// Split content with inline think tags, handling chunk boundaries
///
/// This is the stateful version used during streaming where a chunk may
/// start or end mid-tag.
///
/// Tags are treated as delimiters - only the content between them is returned.
///
/// AUDIT-FIX [fix-2#5] — Replaced the original implementation, which used
/// `&remaining[..].to_string()` inside a `while` loop (effectively an
/// O(N²) string copy for long chunks) with a single-pass iterator that
/// pushes only *new* bytes once per call.
pub fn split_think_content(content: &str, in_think: &mut bool) -> Vec<(String, bool)> {
    let mut result: Vec<(String, bool)> = Vec::new();
    const THINK_OPEN: &str = "<think>";
    const THINK_CLOSE: &str = "</think>";

    let mut current = std::string::String::new();
    let mut current_is_think = *in_think;
    let mut i = 0usize;
    let bytes = content.as_bytes();

    while i < bytes.len() {
        if current_is_think {
            if let Some(end) = content[i..].find(THINK_CLOSE) {
                current.push_str(&content[i..i + end]);
                if !current.is_empty() {
                    result.push((std::mem::take(&mut current), true));
                }
                i += end + THINK_CLOSE.len();
                current_is_think = false;
            } else {
                current.push_str(&content[i..]);
                i = bytes.len();
            }
        } else if let Some(start) = content[i..].find(THINK_OPEN) {
            current.push_str(&content[i..i + start]);
            if !current.is_empty() {
                result.push((std::mem::take(&mut current), false));
            }
            i += start + THINK_OPEN.len();
            current_is_think = true;
        } else {
            current.push_str(&content[i..]);
            i = bytes.len();
        }
    }

    if !current.is_empty() {
        result.push((current, current_is_think));
    }

    *in_think = current_is_think;
    result
}

// Think tag constants - using string constants to avoid HTML rendering issues
const THINK_OPEN: &str = "\u{003c}think\u{003e}"; // <think>
const THINK_CLOSE: &str = "\u{003c}\u{002f}think\u{003e}"; // </think>

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_sse_data_line() {
        assert_eq!(
            parse_sse_data_line("data: hello"),
            Some("hello".to_string())
        );
        assert_eq!(parse_sse_data_line("data: "), None);
        assert_eq!(parse_sse_data_line("data: [DONE]"), None);
        assert_eq!(parse_sse_data_line("hello"), None);
        assert_eq!(
            parse_sse_data_line("  data: hello  "),
            Some("hello".to_string())
        );
        // SSE allows "data:" without a space — must still parse.
        assert_eq!(
            parse_sse_data_line("data:{\"foo\":1}"),
            Some("{\"foo\":1}".to_string())
        );
        assert_eq!(parse_sse_data_line("data:[DONE]"), None);
    }

    #[test]
    fn test_is_sse_done_line() {
        assert!(is_sse_done_line("data: [DONE]"));
        assert!(is_sse_done_line("data:[DONE]"));
        assert!(is_sse_done_line("  data: [DONE]  "));
        assert!(!is_sse_done_line("data: hello"));
        assert!(!is_sse_done_line("data: "));
    }

    #[test]
    fn test_take_sse_buffer_remainder_flushes_trailing_data_without_newline() {
        let mut buffer = b"data: {\"choices\":[{\"delta\":{\"content\":\"-ok\"}}]}".to_vec();
        let remainder = take_sse_buffer_remainder(&mut buffer);
        assert_eq!(
            remainder,
            Some("{\"choices\":[{\"delta\":{\"content\":\"-ok\"}}]}".to_string())
        );
        assert!(buffer.is_empty());
    }

    #[test]
    fn test_take_sse_buffer_remainder_detects_trailing_done() {
        let mut buffer = b"data: [DONE]".to_vec();
        assert_eq!(take_sse_buffer_remainder(&mut buffer), Some("[DONE]".to_string()));
        assert!(buffer.is_empty());
    }

    #[test]
    fn test_think_segment_iter() {
        let content = format!(
            "Hello {} think1 {} world {} think2 {} end",
            THINK_OPEN, THINK_CLOSE, THINK_OPEN, THINK_CLOSE
        );
        let segments: Vec<(&str, bool)> = ThinkSegmentIter::new(&content).collect();
        assert_eq!(segments.len(), 5);
        assert_eq!(segments[0], ("Hello ", false));
        assert_eq!(segments[1], (" think1 ", true));
        assert_eq!(segments[2], (" world ", false));
        assert_eq!(segments[3], (" think2 ", true));
        assert_eq!(segments[4], (" end", false));
    }

    #[test]
    fn test_split_think_content_simple() {
        let mut in_think = false;
        let input = format!("Hello {} think {} world", THINK_OPEN, THINK_CLOSE);
        let result = split_think_content(&input, &mut in_think);
        assert_eq!(result.len(), 3, "Expected 3 segments, got {:?}", result);
        assert_eq!(result[0].0, "Hello ");
        assert!(!result[0].1);
        assert_eq!(result[1].0, " think ");
        assert!(result[1].1);
        assert_eq!(result[2].0, " world");
        assert!(!result[2].1);
    }

    #[test]
    fn test_split_think_content_chunk_boundary_start() {
        // Chunk starts mid-tag (already in think mode)
        let mut in_think = true;
        let input = format!("think {} world", THINK_CLOSE);
        let result = split_think_content(&input, &mut in_think);
        assert_eq!(result.len(), 2, "Expected 2 segments, got {:?}", result);
        assert_eq!(result[0].0, "think ");
        assert!(result[0].1);
        assert_eq!(result[1].0, " world");
        assert!(!result[1].1);
    }

    #[test]
    fn test_split_think_content_chunk_boundary_end() {
        // Chunk ends mid-tag (unclosed think block)
        let mut in_think = false;
        let input = format!("Hello {} think", THINK_OPEN);
        let result = split_think_content(&input, &mut in_think);
        assert_eq!(result.len(), 2, "Expected 2 segments, got {:?}", result);
        assert_eq!(result[0].0, "Hello ");
        assert!(!result[0].1);
        assert_eq!(result[1].0, " think");
        assert!(result[1].1);
    }

    #[test]
    fn test_split_think_content_unclosed() {
        // Unclosed think block
        let mut in_think = false;
        let input = format!("Hello {} unclosed", THINK_OPEN);
        let result = split_think_content(&input, &mut in_think);
        assert_eq!(result.len(), 2, "Expected 2 segments, got {:?}", result);
        assert_eq!(result[0].0, "Hello ");
        assert!(!result[0].1);
        assert_eq!(result[1].0, " unclosed");
        assert!(result[1].1);
    }
}
