//! Live model discovery: `GET {base}/models` (same endpoint as key validation).

use std::time::Duration;

use super::providers::Style;

/// Parse an OpenAI/Anthropic style `{ "data": [ { "id": "..." } ] }` body into a
/// de-duplicated id list, newest first: by `created` / `created_at` when every
/// entry has one, otherwise in the server's order (Anthropic lists newest first).
pub fn parse_models(body: &serde_json::Value) -> Vec<String> {
    let empty = Vec::new();
    let arr = body
        .get("data")
        .and_then(|d| d.as_array())
        .unwrap_or(&empty);
    let mut items: Vec<(String, Option<String>)> = Vec::new();
    for m in arr {
        let Some(id) = m
            .get("id")
            .and_then(|i| i.as_str())
            .map(str::trim)
            .filter(|s| crate::orchestrator::clean_model_id(s).is_some())
        else {
            continue;
        };
        if items.iter().any(|(i, _)| i == id) {
            continue;
        }
        // Zero-padded so numeric and RFC3339 timestamps both compare as strings.
        let stamp = match (
            m.get("created").and_then(|c| c.as_i64()),
            m.get("created_at").and_then(|c| c.as_str()),
        ) {
            (Some(n), _) => Some(format!("{n:020}")),
            (None, Some(s)) => Some(s.to_string()),
            _ => None,
        };
        items.push((id.to_string(), stamp));
    }
    if !items.is_empty() && items.iter().all(|(_, s)| s.is_some()) {
        items.sort_by(|a, b| b.1.cmp(&a.1));
    }
    items.into_iter().map(|(i, _)| i).collect()
}

/// OpenAI-style `/models` lists everything the account can touch (embeddings, speech, image
/// models...). Drop ids that are clearly not chat models; if that would leave nothing (an
/// unusual compatible provider), keep the original list.
pub fn chat_models_only(ids: Vec<String>) -> Vec<String> {
    const SKIP: &[&str] = &[
        "embedding",
        "whisper",
        "tts",
        "dall-e",
        "moderation",
        "audio",
        "realtime",
        "image",
        "transcribe",
        "babbage",
        "davinci",
        "rerank",
        "search",
    ];
    let kept: Vec<String> = ids
        .iter()
        .filter(|id| {
            let l = id.to_lowercase();
            !SKIP.iter().any(|s| l.contains(s))
        })
        .cloned()
        .collect();
    if kept.is_empty() {
        ids
    } else {
        kept
    }
}

/// Anthropic lists 20 models per page by default; ask for the maximum and follow `has_more` /
/// `last_id` (bounded) so the whole list is returned. Other providers answer in one page.
const MAX_PAGES: usize = 5;

/// Err(message) never contains the key.
pub async fn fetch_models(
    style: Style,
    base_url: &str,
    api_key: &str,
) -> Result<Vec<String>, String> {
    let base = format!("{}/models", base_url.trim_end_matches('/'));
    let limit = if matches!(style, Style::Anthropic) {
        1000
    } else {
        200
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("http client error: {e}"))?;
    let mut all: Vec<serde_json::Value> = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut url = format!("{base}?limit={limit}");
        if let Some(a) = &after {
            url.push_str(&format!("&after_id={a}"));
        }
        let req = match style {
            Style::Anthropic => client
                .get(&url)
                .header("x-api-key", api_key)
                .header("anthropic-version", "2023-06-01"),
            Style::OpenAi => client.get(&url).bearer_auth(api_key),
        };
        let r = req
            .send()
            .await
            .map_err(|e| format!("network error: {}", e.without_url()))?;
        if !r.status().is_success() {
            return Err(format!("endpoint answered HTTP {}", r.status().as_u16()));
        }
        let v: serde_json::Value = r
            .json()
            .await
            .map_err(|e| format!("bad response: {}", e.without_url()))?;
        if let Some(d) = v.get("data").and_then(|d| d.as_array()) {
            all.extend(d.iter().cloned());
        }
        let more = matches!(style, Style::Anthropic)
            && v.get("has_more").and_then(|h| h.as_bool()) == Some(true);
        after = v
            .get("last_id")
            .and_then(|i| i.as_str())
            .filter(|i| more && !i.is_empty() && !i.contains(['&', '#', ' ']))
            .map(str::to_string);
        if after.is_none() {
            break;
        }
    }
    let mut ids = parse_models(&serde_json::json!({ "data": all }));
    if matches!(style, Style::OpenAi) {
        ids = chat_models_only(ids);
    }
    if ids.is_empty() {
        Err("endpoint returned no models".into())
    } else {
        Ok(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn non_chat_models_are_dropped_but_never_everything() {
        let ids = vec![
            "gpt-5".to_string(),
            "text-embedding-3-small".into(),
            "whisper-1".into(),
            "o3".into(),
        ];
        assert_eq!(chat_models_only(ids), ["gpt-5", "o3"]);
        let only_odd = vec!["my-embedding-model".to_string()];
        assert_eq!(
            chat_models_only(only_odd.clone()),
            only_odd,
            "keeps the list if filtering empties it"
        );
    }

    #[test]
    fn parses_sorted_unique() {
        let v = serde_json::json!({"data":[{"id":"b"},{"id":"a"},{"id":"b"},{"x":1},{"id":" "}]});
        assert_eq!(
            parse_models(&v),
            ["b", "a"],
            "server order kept without timestamps"
        );
        let v = serde_json::json!({"data":[{"id":"old","created":1},{"id":"new","created":9}]});
        assert_eq!(parse_models(&v), ["new", "old"]);
        let v = serde_json::json!({"data":[{"id":"o","created_at":"2024-01-01T00:00:00Z"},{"id":"n","created_at":"2025-01-01T00:00:00Z"}]});
        assert_eq!(parse_models(&v), ["n", "o"]);
        assert!(parse_models(&serde_json::json!({})).is_empty());
    }

    #[tokio::test]
    async fn fetches_with_provider_auth() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("x-api-key", "k"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"data":[{"id":"m1"},{"id":"m2"}]})),
            )
            .mount(&s)
            .await;
        let r = fetch_models(Style::Anthropic, &format!("{}/v1", s.uri()), "k").await;
        assert_eq!(r.unwrap(), ["m1", "m2"]);
        let r = fetch_models(Style::OpenAi, &format!("{}/v1", s.uri()), "k").await;
        assert!(r.is_err());
    }

    #[tokio::test]
    async fn anthropic_pages_are_followed_and_odd_ids_dropped() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(wiremock::matchers::query_param("after_id", "p1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"data":[{"id":"page2"}],"has_more":false})),
            )
            .mount(&s)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(wiremock::matchers::query_param("limit", "1000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data":[{"id":"page1"},{"id":"bad id"},{"id":"x\u{1b}[31m"}],
                "has_more":true,"last_id":"p1"
            })))
            .mount(&s)
            .await;
        let r = fetch_models(Style::Anthropic, &format!("{}/v1", s.uri()), "k").await;
        assert_eq!(r.unwrap(), ["page1", "page2"]);
    }
}
