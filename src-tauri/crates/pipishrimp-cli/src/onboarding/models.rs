//! Live model discovery: the HTTP logic lives in `pipishrimp-runtime` (shared with the core's
//! `models.list`); this keeps the CLI's `Style` signature.

use super::providers::Style;
pub use pipishrimp_runtime::models::{chat_models_only, parse_models};
use pipishrimp_runtime::ProviderStyle;

/// Err(message) never contains the key.
pub async fn fetch_models(
    style: Style,
    base_url: &str,
    api_key: &str,
) -> Result<Vec<String>, String> {
    let style = match style {
        Style::Anthropic => ProviderStyle::Anthropic,
        Style::OpenAi => ProviderStyle::OpenAi,
    };
    pipishrimp_runtime::models::fetch_models(style, base_url, api_key).await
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
