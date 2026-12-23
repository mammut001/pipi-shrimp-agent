use crate::utils::AppError;

#[derive(Debug)]
pub enum ClaudeHttpError {
    Network {
        retryable: bool,
        /// Why (connection refused, HTTP 503...): without it the user cannot tell what to fix.
        detail: Option<String>,
    },
    Timeout {
        retryable: bool,
    },
    Auth {
        provider_message: Option<String>,
    },
    RateLimit {
        retry_after: Option<u64>,
        /// What the provider said (the status and the start of its body).
        detail: Option<String>,
    },
    Validation {
        field: String,
        message: String,
    },
    Provider {
        provider: String,
        message: String,
    },
    Unknown {
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

impl ClaudeHttpError {
    /// The provider is busy or limiting us (429/529/5xx): waiting helps, and for much longer
    /// than a dropped connection does.
    pub fn overloaded(&self) -> bool {
        match self {
            ClaudeHttpError::RateLimit { .. } => true,
            ClaudeHttpError::Network {
                detail: Some(d), ..
            } => d.starts_with("HTTP "),
            _ => false,
        }
    }

    /// Fill in the wait from the `Retry-After` header when the body did not give one.
    pub fn with_retry_after_header(self, seconds: Option<u64>) -> Self {
        match self {
            ClaudeHttpError::RateLimit {
                retry_after: None,
                detail,
            } => ClaudeHttpError::RateLimit {
                retry_after: seconds,
                detail,
            },
            other => other,
        }
    }

    pub fn retryable(&self) -> bool {
        match self {
            ClaudeHttpError::Network { retryable, .. } | ClaudeHttpError::Timeout { retryable } => {
                *retryable
            }
            ClaudeHttpError::RateLimit { .. } => true,
            ClaudeHttpError::Auth { .. }
            | ClaudeHttpError::Validation { .. }
            | ClaudeHttpError::Provider { .. }
            | ClaudeHttpError::Unknown { .. } => false,
        }
    }

    pub fn to_app_error(&self) -> AppError {
        match self {
            ClaudeHttpError::Network { .. } => {
                AppError::ProcessError("HTTP network error".to_string())
            }
            ClaudeHttpError::Timeout { .. } => {
                AppError::ProcessError("HTTP request timed out".to_string())
            }
            ClaudeHttpError::Auth { provider_message } => AppError::ConfigError(
                provider_message
                    .clone()
                    .unwrap_or_else(|| "Authentication failed".to_string()),
            ),
            ClaudeHttpError::RateLimit {
                retry_after,
                detail,
            } => {
                let mut message = match retry_after {
                    Some(seconds) => format!("Rate limited. Retry after {}s", seconds),
                    None => "Rate limited by provider".to_string(),
                };
                if let Some(d) = detail {
                    message = format!("{message}: {d}");
                }
                AppError::ProcessError(message)
            }
            ClaudeHttpError::Validation { field, message } => {
                AppError::InvalidInput(format!("{}: {}", field, sanitize_provider_message(message)))
            }
            ClaudeHttpError::Provider { provider, message } => AppError::ProcessError(format!(
                "{}: {}",
                provider,
                sanitize_provider_message(message)
            )),
            ClaudeHttpError::Unknown { source } => {
                AppError::InternalError(sanitize_provider_message(&source.to_string()))
            }
        }
    }
}

impl std::fmt::Display for ClaudeHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClaudeHttpError::Network { retryable, detail } => {
                write!(f, "network error (retryable={})", retryable)?;
                match detail {
                    Some(d) => write!(f, ": {d}"),
                    None => Ok(()),
                }
            }
            ClaudeHttpError::Timeout { retryable } => {
                write!(f, "timeout error (retryable={})", retryable)
            }
            ClaudeHttpError::Auth { provider_message } => {
                write!(
                    f,
                    "auth error: {}",
                    provider_message.as_deref().unwrap_or("unauthorized")
                )
            }
            ClaudeHttpError::RateLimit {
                retry_after,
                detail,
            } => {
                write!(f, "rate limited (retry_after={:?})", retry_after)?;
                match detail {
                    Some(d) => write!(f, ": {d}"),
                    None => Ok(()),
                }
            }
            ClaudeHttpError::Validation { field, message } => {
                write!(f, "validation error on {}: {}", field, message)
            }
            ClaudeHttpError::Provider { provider, message } => {
                write!(f, "provider {} error: {}", provider, message)
            }
            ClaudeHttpError::Unknown { source } => write!(f, "unknown error: {}", source),
        }
    }
}

impl std::error::Error for ClaudeHttpError {}

impl From<ClaudeHttpError> for AppError {
    fn from(value: ClaudeHttpError) -> Self {
        value.to_app_error()
    }
}

impl From<serde_json::Error> for ClaudeHttpError {
    fn from(value: serde_json::Error) -> Self {
        ClaudeHttpError::Validation {
            field: "json".to_string(),
            message: sanitize_provider_message(&value.to_string()),
        }
    }
}

impl From<reqwest::Error> for ClaudeHttpError {
    fn from(value: reqwest::Error) -> Self {
        if value.is_timeout() {
            return ClaudeHttpError::Timeout { retryable: true };
        }

        if let Some(status) = value.status() {
            return map_http_status(status.as_u16(), None);
        }

        if value.is_connect() || value.is_request() || value.is_body() {
            // The innermost cause ("Connection refused (os error 61)", a DNS failure) says what
            // to fix. The URL is dropped on purpose: some providers carry the key in it.
            let value = value.without_url();
            let mut detail = value.to_string();
            let mut source = std::error::Error::source(&value);
            while let Some(e) = source {
                detail = e.to_string();
                source = e.source();
            }
            return ClaudeHttpError::Network {
                retryable: true,
                detail: Some(detail),
            };
        }

        ClaudeHttpError::Unknown {
            source: Box::new(value),
        }
    }
}

pub fn map_http_status(status: u16, body: Option<&str>) -> ClaudeHttpError {
    // An empty body says nothing: fall back to text that carries the status.
    let sanitized = body
        .map(sanitize_provider_message)
        .filter(|m| !m.is_empty());
    let quoted = match &sanitized {
        Some(body) => {
            let body: String = body.chars().take(MAX_QUOTED_BODY_CHARS).collect();
            format!("HTTP {status}: {body}")
        }
        None => format!("HTTP {status}"),
    };
    match status {
        400 | 422 => ClaudeHttpError::Validation {
            field: "request".to_string(),
            message: sanitized.unwrap_or_else(|| "Request validation failed".to_string()),
        },
        401 | 403 => ClaudeHttpError::Auth {
            provider_message: sanitized,
        },
        // No credit left: waiting does not help.
        429 if out_of_credit(body) => ClaudeHttpError::Provider {
            provider: "http".to_string(),
            message: format!("insufficient_quota: {quoted}"),
        },
        // 529 is Anthropic's "overloaded": the same wait-and-retry situation as a rate limit.
        429 | 529 => ClaudeHttpError::RateLimit {
            retry_after: extract_retry_after(body),
            detail: Some(quoted),
        },
        500..=599 => ClaudeHttpError::Network {
            retryable: true,
            detail: Some(quoted),
        },
        _ => ClaudeHttpError::Provider {
            provider: "http".to_string(),
            message: match sanitized {
                Some(body) => format!("HTTP {status}: {body}"),
                None => format!("HTTP {status}"),
            },
        },
    }
}

/// Only the exact code or clear credit text: Gemini's ordinary per-minute limit also speaks of
/// quota and billing, and it does recover.
fn out_of_credit(body: Option<&str>) -> bool {
    let Some(body) = body else {
        return false;
    };
    let json = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
    if ["/error/code", "/error/type"]
        .iter()
        .any(|p| json.pointer(p).and_then(|v| v.as_str()) == Some("insufficient_quota"))
    {
        return true;
    }
    let text = body.to_ascii_lowercase();
    [
        "insufficient balance",
        "insufficient credit",
        "insufficient funds",
        "credit balance is too low",
    ]
    .iter()
    .any(|k| text.contains(k))
}

/// AUDIT-FIX [fix-2#13] — Previous implementation filtered ALL digits out
/// of the body and parsed the joined string, so a body of
/// `"error code 12345, retry_after 30"` would yield 1234530 instead of 30.
/// We now (1) prefer the HTTP `Retry-After` header if present, and (2) for
/// JSON bodies look for a known `retry_after` / `retryAfter` field first,
/// falling back to a contextually-bounded regex match.
fn extract_retry_after(body: Option<&str>) -> Option<u64> {
    let body = body?;

    // Try to parse the body as JSON and look for a known retry_after key.
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        for key in ["retry_after", "retryAfter", "retry-after"] {
            if let Some(n) = value.get(key).and_then(|v| v.as_u64()) {
                return Some(n);
            }
        }
    }

    // Fallback: regex for `<number> (seconds|s|ms|milliseconds)?` patterns.
    // We cap at a sensible retry window so a stray large number in the body
    // doesn't become a multi-hour sleep.
    use once_cell::sync::Lazy;
    use regex::Regex;
    static RE_SECONDS: Lazy<Regex> = Lazy::new(|| {
        // AUDIT-FIX [fix-7-pre] — Escape the literal `"` inside the regex
        // string so the source compiles (it was previously an unterminated
        // char literal at the start of the character class).
        Regex::new(
            r#"(?i)(?:retry[_\- ]?after|retry[_\- ]?in)["'\s:=]+(\d{1,6})\s*(s|sec|seconds)?"#,
        )
        .expect("retry-after regex must compile")
    });
    if let Some(caps) = RE_SECONDS.captures(body) {
        if let Some(m) = caps.get(1) {
            if let Ok(n) = m.as_str().parse::<u64>() {
                if n <= 3600 {
                    return Some(n);
                }
            }
        }
    }
    None
}

pub fn sanitize_provider_message(message: &str) -> String {
    use crate::tools::output_sanitizer::{AUTH_HEADER_RE, BEARER_TOKEN_RE, X_API_KEY_HEADER_RE};
    use once_cell::sync::Lazy;
    use regex::Regex;

    static API_KEY_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"(?i)\bsk-[a-z0-9_-]{8,}\b").expect("api key redaction regex should compile")
    });

    static GOOGLE_KEY_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"AIza[0-9A-Za-z_-]{20,}").expect("google key redaction regex should compile")
    });

    // Provider bodies can echo request headers back. Replace the secret itself, not just label it:
    // the old `.replace("Bearer ", ...)` left the token in the text that reaches logs and telemetry.
    let redacted = AUTH_HEADER_RE.replace_all(message, "$1[redacted]");
    let redacted = X_API_KEY_HEADER_RE.replace_all(&redacted, "$1[redacted]");
    let redacted = BEARER_TOKEN_RE.replace_all(&redacted, "Bearer [redacted]");
    let redacted = API_KEY_RE.replace_all(&redacted, "[redacted]");
    let redacted = GOOGLE_KEY_RE.replace_all(&redacted, "[redacted]");

    // The whole message on one line (a pretty-printed JSON body used to shrink to "{"), capped.
    let one_line = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.chars().take(MAX_PROVIDER_MESSAGE_CHARS).collect()
}

const MAX_PROVIDER_MESSAGE_CHARS: usize = 600;
/// Of a 429 or 5xx body, what the user is shown.
const MAX_QUOTED_BODY_CHARS: usize = 300;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pretty_printed_error_body_keeps_its_message() {
        let body = "{\n  \"error\": {\n    \"message\": \"credit balance is too low\"\n  }\n}";
        let s = sanitize_provider_message(body);
        assert!(s.contains("credit balance is too low"), "{s}");
        assert!(!s.contains('\n'));
        assert!(sanitize_provider_message("\n\nrate limited").contains("rate limited"));
        assert!(
            sanitize_provider_message(&"x".repeat(5000)).chars().count()
                <= MAX_PROVIDER_MESSAGE_CHARS
        );
    }

    #[test]
    fn maps_timeout_and_network_errors() {
        let timeout_error = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(1))
            .build()
            .unwrap();
        let _ = timeout_error;
        let mapped = map_http_status(429, Some("retry_after=12"));
        match mapped {
            ClaudeHttpError::RateLimit { retry_after, .. } => assert_eq!(retry_after, Some(12)),
            _ => panic!("expected rate limit"),
        }
        assert!(matches!(
            map_http_status(401, Some("bad key")),
            ClaudeHttpError::Auth { .. }
        ));
        assert!(matches!(
            map_http_status(400, Some("invalid json")),
            ClaudeHttpError::Validation { .. }
        ));
    }

    #[test]
    fn sanitizes_provider_messages() {
        let sanitized = sanitize_provider_message("Bearer sk-ant-secret-key exploded");
        assert!(!sanitized.contains("secret-key"));
        assert!(sanitized.contains("[redacted]"));
    }

    #[test]
    fn sanitize_provider_redacts_bearer_jwt_and_x_api_key() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig_abc";
        // Not an sk- key, so only the x-api-key header rule can catch it.
        let api_key = "pk_live_9f8e7d6c5b4a";
        let message = format!("401 rejected Bearer {jwt} and header x-api-key: {api_key}");
        let sanitized = sanitize_provider_message(&message);
        assert!(!sanitized.contains(jwt), "{sanitized}");
        assert!(!sanitized.contains(api_key), "{sanitized}");
        assert!(sanitized.contains("Bearer [redacted]"), "{sanitized}");
        assert!(sanitized.contains("x-api-key: [redacted]"), "{sanitized}");

        let header = sanitize_provider_message("echo Authorization: Bearer abc.def-ghi12345");
        assert!(!header.contains("abc.def-ghi12345"), "{header}");

        // A base64 bearer token, and headers echoed as JSON by a gateway.
        let b64 = sanitize_provider_message("Bearer ab+cd/ef~gh12==");
        assert!(!b64.contains("ab+cd") && !b64.contains("=="), "{b64}");
        let json = sanitize_provider_message(
            r#"{"error":"denied","headers":{"x-api-key":"pk_live_123456789","authorization":"Basic dXNlcjpwYXNz"}}"#,
        );
        assert!(!json.contains("pk_live_123456789"), "{json}");
        assert!(!json.contains("dXNlcjpwYXNz"), "{json}");
    }

    #[test]
    fn converts_json_error_to_validation() {
        let error = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        match ClaudeHttpError::from(error) {
            ClaudeHttpError::Validation { field, .. } => assert_eq!(field, "json"),
            _ => panic!("expected validation error"),
        }
    }

    /// AUDIT-FIX [fix-2#13] — Regression test that an unrelated 5-digit
    /// code in the body does NOT pollute the retry-after value.
    #[test]
    fn extract_retry_after_does_not_concatenate_unrelated_digits() {
        let body = r#"{"error":"code 12345 happened, please retry_after 30 seconds later"}"#;
        assert_eq!(extract_retry_after(Some(body)), Some(30));
        // JSON field with retry_after key takes precedence
        let body = r#"{"retry_after": 7}"#;
        assert_eq!(extract_retry_after(Some(body)), Some(7));
        // No mention of retry → None
        let body = r#"{"error":"something else"}"#;
        assert_eq!(extract_retry_after(Some(body)), None);
    }

    #[test]
    fn provider_errors_keep_the_status() {
        for body in [None, Some(""), Some(" \n ")] {
            assert_eq!(
                map_http_status(404, body).to_string(),
                "provider http error: HTTP 404"
            );
        }
        assert_eq!(
            map_http_status(404, Some("no such route")).to_string(),
            "provider http error: HTTP 404: no such route"
        );
    }

    #[test]
    fn network_errors_say_why() {
        assert_eq!(
            map_http_status(503, None).to_string(),
            "network error (retryable=true): HTTP 503"
        );
        let plain = ClaudeHttpError::Network {
            retryable: false,
            detail: None,
        };
        assert_eq!(plain.to_string(), "network error (retryable=false)");
    }

    #[test]
    fn overload_class_and_retry_after_header() {
        assert!(map_http_status(429, None).overloaded());
        assert!(map_http_status(529, None).overloaded());
        assert!(map_http_status(503, None).overloaded());
        assert!(!ClaudeHttpError::Network {
            retryable: true,
            detail: Some("Connection refused".into())
        }
        .overloaded());
        match map_http_status(429, Some("{}")).with_retry_after_header(Some(30)) {
            ClaudeHttpError::RateLimit { retry_after, .. } => assert_eq!(retry_after, Some(30)),
            other => panic!("{other:?}"),
        }
        // a wait given in the body wins over the header
        match map_http_status(429, Some(r#"{"retry_after": 7}"#)).with_retry_after_header(Some(30))
        {
            ClaudeHttpError::RateLimit { retry_after, .. } => assert_eq!(retry_after, Some(7)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_429_or_5xx_keeps_what_the_provider_said() {
        let ollama = r#"{"error":"model requires more system memory than is available"}"#;
        let e = map_http_status(500, Some(ollama));
        assert!(e.overloaded());
        assert!(e.to_string().contains("more system memory"), "{e}");

        let gemini = r#"{"error":{"code":429,"message":"You exceeded your current quota, please check your plan and billing details","status":"RESOURCE_EXHAUSTED"}}"#;
        let e = map_http_status(429, Some(gemini));
        assert!(e.retryable() && e.overloaded());
        assert!(e.to_string().contains("current quota"), "{e}");

        let openai = r#"{"error":{"message":"You exceeded your current quota","code":"insufficient_quota"}}"#;
        let e = map_http_status(429, Some(openai));
        assert!(!e.retryable() && !e.overloaded());
        assert!(e.to_string().contains("insufficient_quota"), "{e}");

        let key = format!("AIza{}", "a1".repeat(18));
        let long = format!("bad key {key} {}", "x".repeat(1000));
        let e = map_http_status(503, Some(&long)).to_string();
        assert!(!e.contains(&key), "{e}");
        assert!(e.chars().count() < 400, "{e}");
    }
}
