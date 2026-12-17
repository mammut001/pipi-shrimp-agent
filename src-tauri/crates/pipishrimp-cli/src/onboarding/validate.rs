//! Optional live key validation: a lightweight `GET {base}/models`.

use std::time::Duration;

use super::providers::Style;

pub use super::models::fetch_models;

/// Err(message) never contains the key.
pub async fn validate_key(style: Style, base_url: &str, api_key: &str) -> Result<(), String> {
    let url = pipishrimp_runtime::models::models_url(
        match style {
            Style::Anthropic => pipishrimp_runtime::ProviderStyle::Anthropic,
            Style::OpenAi => pipishrimp_runtime::ProviderStyle::OpenAi,
        },
        base_url,
    );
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

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const KEY: &str = "sk-secret-123";

    async fn server_answering(status: u16) -> MockServer {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&s)
            .await;
        s
    }

    #[tokio::test]
    async fn accepts_a_key_the_endpoint_accepts() {
        let s = server_answering(200).await;
        let base = format!("{}/v1", s.uri());
        assert!(validate_key(Style::OpenAi, &base, KEY).await.is_ok());
        // a trailing slash in the saved base URL is tolerated
        assert!(validate_key(Style::OpenAi, &format!("{base}/"), KEY)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn sends_the_auth_each_provider_style_expects() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("x-api-key", KEY))
            .and(header("anthropic-version", "2023-06-01"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&s)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", format!("Bearer {KEY}").as_str()))
            .respond_with(ResponseTemplate::new(200))
            .mount(&s)
            .await;
        let base = format!("{}/v1", s.uri());
        assert!(validate_key(Style::Anthropic, &base, KEY).await.is_ok());
        assert!(validate_key(Style::OpenAi, &base, KEY).await.is_ok());
    }

    #[tokio::test]
    async fn an_anthropic_base_url_works_with_and_without_v1() {
        let s = server_answering(200).await;
        for base in [
            s.uri(),
            format!("{}/v1", s.uri()),
            format!("{}/v1/", s.uri()),
        ] {
            assert!(
                validate_key(Style::Anthropic, &base, KEY).await.is_ok(),
                "{base}"
            );
            // OpenAI-style paths are used as given
            assert_eq!(
                validate_key(Style::OpenAi, &base, KEY).await.is_ok(),
                base.contains("/v1")
            );
        }
    }

    #[tokio::test]
    async fn rejected_keys_and_other_failures_are_told_apart() {
        for (status, want) in [
            (401, "key rejected (HTTP 401)"),
            (403, "key rejected (HTTP 403)"),
            (500, "endpoint answered HTTP 500"),
            (404, "endpoint answered HTTP 404"),
        ] {
            let s = server_answering(status).await;
            let err = validate_key(Style::OpenAi, &format!("{}/v1", s.uri()), KEY)
                .await
                .unwrap_err();
            assert_eq!(err, want);
        }
    }

    #[tokio::test]
    async fn errors_never_contain_the_key_or_the_url() {
        // nothing listens on this port: a network error, which names neither
        let err = validate_key(Style::Anthropic, "http://127.0.0.1:1/v1", KEY)
            .await
            .unwrap_err();
        assert!(err.starts_with("network error"), "{err}");
        assert!(!err.contains(KEY), "{err}");
        assert!(!err.contains("127.0.0.1:1"), "{err}");
    }
}
