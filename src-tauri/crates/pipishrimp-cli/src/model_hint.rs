//! Recognise "your model is gone" provider errors and suggest the fix.

const RATE_LIMITED: &str = "hint: rate limited by the provider. Wait a minute and retry, or use a cheaper/less busy model.";

/// If `error_text` looks like a model-not-found / retired / deprecated /
/// invalid-model error, return a one-line hint for `model`.
pub fn model_error_hint(error_text: &str, model: &str) -> Option<String> {
    let t = error_text.to_lowercase();
    if !t.contains("model") {
        return None;
    }
    const PATTERNS: [&str; 6] = [
        "not found",
        // Anthropic: {"type":"not_found_error","message":"model: <id>"}
        "not_found",
        "retired",
        "deprecated",
        "does not exist",
        "invalid model",
    ];
    if !PATTERNS.iter().any(|p| t.contains(p)) {
        return None;
    }
    let m = if model.trim().is_empty() {
        "(unknown)"
    } else {
        model
    };
    Some(format!(
        "hint: the model \"{m}\" is unavailable. Run `pipishrimp models` to see the ones that are, then pass `--model <id>` or `pipishrimp config set model <id>`."
    ))
}

/// A one-line hint for a failed model request: the model hint above, else what an HTTP status or
/// a network failure in `error_text` usually means and what to do about it.
pub fn error_hint(error_text: &str, model: &str) -> Option<String> {
    if let Some(h) = model_error_hint(error_text, model) {
        return Some(h);
    }
    // The core's own limits are not provider errors (and their numbers are not HTTP statuses).
    if error_text.contains("exceeded max tool rounds")
        || error_text.contains("context window exceeded")
    {
        return None;
    }
    let t = error_text.to_lowercase();
    let status = |code: &str| {
        t.match_indices(code).any(|(i, _)| {
            let before = t[..i].chars().last();
            let after = t[i + code.len()..].chars().next();
            !before.is_some_and(|c| c.is_ascii_alphanumeric())
                && !after.is_some_and(|c| c.is_ascii_alphanumeric())
        })
    };
    let any = |ws: &[&str]| ws.iter().any(|w| t.contains(w));
    if status("404") {
        return Some("hint: the provider answered 404 (not found). Check the base URL (`pipishrimp config show`); `pipishrimp doctor` tests the connection.".into());
    }
    if status("401")
        || any(&[
            "invalid x-api-key",
            "invalid api key",
            "incorrect api key",
            "authentication_error",
            "unauthorized",
        ])
    {
        return Some("hint: the provider rejected the API key. Run `pipishrimp login` to enter it again (or check the key's environment variable).".into());
    }
    // A per-minute limit can speak of quota and billing too (Gemini's does), and it recovers.
    if !any(&["insufficient_quota"])
        && any(&[
            "rate limited (retry_after",
            "resource_exhausted",
            "retrydelay",
            "retry in ",
        ])
    {
        return Some(RATE_LIMITED.into());
    }
    if any(&[
        "insufficient_quota",
        "insufficient balance",
        "insufficient credit",
        "insufficient funds",
        "credit balance",
        "billing details",
        "billing account",
        "exceeded your current quota",
        "payment required",
    ]) || status("402")
    {
        return Some("hint: the provider account is out of credit or quota. Add credit in the provider's console, or switch provider/model.".into());
    }
    if status("403") || any(&["permission_error", "forbidden"]) {
        return Some("hint: the key is valid but not allowed to use this model or endpoint. Check the key's permissions, or pick another model (`pipishrimp models`).".into());
    }
    if status("429") || any(&["rate limit", "rate_limit", "too many requests"]) {
        return Some(RATE_LIMITED.into());
    }
    if status("529")
        || any(&["overloaded"])
        || ["500", "502", "503", "504"].iter().any(|c| status(c))
    {
        return Some("hint: the provider is having trouble right now. Retry in a moment.".into());
    }
    if any(&[
        "connection refused",
        "dns error",
        "failed to lookup",
        "error sending request",
        "connect timeout",
        "timed out",
        "network is unreachable",
        "certificate",
    ]) {
        return Some("hint: could not reach the provider. Check the network or proxy (HTTPS_PROXY is honoured) and the base URL (`pipishrimp config show`); `pipishrimp doctor` tests the connection.".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_errors_get_a_hint() {
        let h = |e: &str| error_hint(e, "m").unwrap_or_default();
        assert!(
            h("model request failed: HTTP 401 {\"type\":\"authentication_error\"}")
                .contains("pipishrimp login")
        );
        assert!(h("status 429 Too Many Requests").contains("rate limited"));
        assert!(h("Your credit balance is too low").contains("out of credit"));
        assert!(h("HTTP 403: permission_error").contains("not allowed"));
        assert!(h("529 overloaded_error").contains("having trouble"));
        assert!(
            h("error sending request for url (https://x): connection refused")
                .contains("HTTPS_PROXY")
        );
        // the model hint still comes first
        assert!(h("model: x was not found").contains("is unavailable"));
        // numbers inside other numbers or words are not statuses
        assert_eq!(error_hint("wrote 14012 bytes to file4011", "m"), None);
        assert_eq!(error_hint("tool failed: exit 1", "m"), None);
        assert_eq!(error_hint("exceeded max tool rounds (500)", "m"), None);
        assert!(h("HTTP 403: insufficient permissions for this model").contains("not allowed"));
        assert!(
            h("You exceeded your current quota, please check your plan").contains("out of credit")
        );
    }

    #[test]
    fn a_limit_that_recovers_is_not_called_out_of_credit() {
        let h = |e: &str| error_hint(e, "m").unwrap_or_default();
        let gemini = "You exceeded your current quota, please check your plan and billing details";
        assert!(h(&format!(
            "rate limited (retry_after=None): HTTP 429: {gemini}"
        ))
        .contains("rate limited"));
        assert!(h(&format!("{gemini}. RESOURCE_EXHAUSTED")).contains("rate limited"));
        assert!(h(&format!(
            "provider http error: insufficient_quota: HTTP 429: {gemini}"
        ))
        .contains("out of credit"));
    }

    #[test]
    fn matches_known_patterns() {
        for e in [
            "model: claude-sonnet-4-5 was not found. It was retired on 2026-11-30",
            "The model `gpt-3` does not exist",
            "Invalid model name",
            "This MODEL has been deprecated",
            "model_not_found: not found",
        ] {
            let h = model_error_hint(e, "claude-x").unwrap_or_else(|| panic!("{e}"));
            assert!(h.starts_with("hint: the model \"claude-x\" is unavailable."));
            assert!(
                h.contains("`pipishrimp models`")
                    && h.contains("`pipishrimp config set model <id>`")
            );
        }
    }

    #[test]
    fn ignores_unrelated_errors() {
        assert!(model_error_hint("rate limit exceeded", "m").is_none());
        assert!(
            model_error_hint("file not found: a.txt", "m").is_none(),
            "needs the word model"
        );
        assert!(model_error_hint("model overloaded, try later", "m").is_none());
        assert!(model_error_hint("", "m").is_none());
    }

    #[test]
    fn anthropic_not_found_error_and_a_bare_404() {
        let body = r#"provider http error: HTTP 404: {"type":"error","error":{"type":"not_found_error","message":"model: claude-haiku-9"},"request_id":"req_1"}"#;
        assert!(error_hint(body, "claude-haiku-9")
            .unwrap()
            .contains("is unavailable"));
        assert!(error_hint("provider http error: HTTP 404", "m")
            .unwrap()
            .contains("base URL"));
    }

    #[test]
    fn empty_model_name() {
        assert!(model_error_hint("model not found", "")
            .unwrap()
            .contains("(unknown)"));
    }
}
