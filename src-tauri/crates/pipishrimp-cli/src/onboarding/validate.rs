//! Optional live key validation: a lightweight `GET {base}/models`.

use std::time::Duration;

use super::providers::Style;

pub use super::models::fetch_models;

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
