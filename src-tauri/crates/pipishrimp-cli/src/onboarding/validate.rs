//! Optional live key validation: a lightweight `GET {base}/models`.

use std::time::Duration;

use super::providers::Style;

/// Err(message) never contains the key.
pub async fn validate_key(style: Style, base_url: &str, api_key: &str) -> Result<(), String> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("http client error: {e}"))?;
    let req = match style {
        Style::Anthropic => client
            .get(&url)
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01"),
        Style::OpenAi => client.get(&url).bearer_auth(api_key),
    };
    match req.send().await {
        Ok(r) if r.status().is_success() => Ok(()),
        Ok(r) if matches!(r.status().as_u16(), 401 | 403) => {
            Err(format!("key rejected (HTTP {})", r.status().as_u16()))
        }
        Ok(r) => Err(format!("endpoint answered HTTP {}", r.status().as_u16())),
        Err(e) => Err(format!("network error: {}", e.without_url())),
    }
}

/// Most live entries shown in the picker; the user can still type any model name.
pub const MAX_LIVE_MODELS: usize = 12;

/// Fetch the provider's live model list (`GET {base}/models`). Err(message) never contains the key.
pub async fn fetch_models(style: Style, base_url: &str, api_key: &str) -> Result<Vec<String>, String> {
    let mut url = format!("{}/models", base_url.trim_end_matches('/'));
    if matches!(style, Style::Anthropic) {
        url.push_str("?limit=100");
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("http client error: {e}"))?;
    let req = match style {
        Style::Anthropic => client
            .get(&url)
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01"),
        Style::OpenAi => client.get(&url).bearer_auth(api_key),
    };
    let resp = req.send().await.map_err(|e| format!("network error: {}", e.without_url()))?;
    if !resp.status().is_success() {
        return Err(format!("endpoint answered HTTP {}", resp.status().as_u16()));
    }
    let body: serde_json::Value = resp.json().await.map_err(|_| "unexpected response".to_string())?;
    let models = parse_models(style, &body);
    if models.is_empty() {
        Err("no models returned".into())
    } else {
        Ok(models)
    }
}

/// Pure parser for a `/models` response: `{"data":[{"id":..,"created":..}]}`.
/// OpenAI-style lists are cleaned of non-chat models and ordered newest first when timestamps exist;
/// Anthropic already returns newest first.
pub fn parse_models(style: Style, body: &serde_json::Value) -> Vec<String> {
    let Some(items) = body.get("data").and_then(|d| d.as_array()) else {
        return Vec::new();
    };
    let mut entries: Vec<(String, Option<i64>)> = items
        .iter()
        .filter_map(|m| {
            let id = m.get("id")?.as_str()?.to_string();
            let created = m.get("created").and_then(|c| c.as_i64());
            Some((id, created))
        })
        .collect();
    if matches!(style, Style::OpenAi) {
        const SKIP: &[&str] = &[
            "embedding", "whisper", "tts", "dall-e", "moderation", "audio", "realtime", "image",
            "transcribe", "babbage", "davinci", "search", "rerank",
        ];
        entries.retain(|(id, _)| {
            let l = id.to_lowercase();
            !SKIP.iter().any(|s| l.contains(s))
        });
        if entries.iter().all(|(_, c)| c.is_some()) {
            entries.sort_by_key(|b| std::cmp::Reverse(b.1));
        }
    }
    let mut seen = std::collections::HashSet::new();
    entries
        .into_iter()
        .map(|(id, _)| id)
        .filter(|id| seen.insert(id.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn anthropic_keeps_api_order() {
        let b = json!({"data":[{"id":"claude-b"},{"id":"claude-a"}]});
        assert_eq!(parse_models(Style::Anthropic, &b), vec!["claude-b", "claude-a"]);
    }

    #[test]
    fn openai_drops_non_chat_and_sorts_newest_first() {
        let b = json!({"data":[
            {"id":"text-embedding-3-small","created":5},
            {"id":"gpt-old","created":1},
            {"id":"gpt-new","created":9},
            {"id":"whisper-1","created":3},
            {"id":"gpt-new","created":9}
        ]});
        assert_eq!(parse_models(Style::OpenAi, &b), vec!["gpt-new", "gpt-old"]);
    }

    #[test]
    fn missing_data_is_empty() {
        assert!(parse_models(Style::OpenAi, &json!({"x":1})).is_empty());
    }
}
