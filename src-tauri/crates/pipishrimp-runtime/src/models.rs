//! Live model discovery: `GET {base}/models` (same endpoint as key validation). Shared by the
//! CLI (onboarding, `/models`) and the core's `models.list`.

use crate::provider::{ProviderConfig, ProviderStyle as Style};
use pipishrimp_core::{CatalogError, ModelCatalog};
use std::time::Duration;

/// Model id as the user (or a provider list) gave it: trimmed, no whitespace or control
/// characters, at most 128 chars. `None` otherwise (ids from providers are untrusted text).
pub fn clean_model_id(id: &str) -> Option<String> {
    let id = id.trim();
    let ok = !id.is_empty()
        && id.chars().count() <= 128
        && !id.chars().any(|c| c.is_whitespace() || c.is_control());
    ok.then(|| id.to_string())
}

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
            .filter(|s| clean_model_id(s).is_some())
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
/// Largest model-list page accepted.
const MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PAGES: usize = 5;

/// `GET` URL of the model list. Anthropic-style base URLs get the same `/v1` treatment as the
/// messages request (with or without it, the path is `<base>/v1/...`).
pub fn models_url(style: Style, base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    match style {
        Style::Anthropic => format!("{}/v1/models", base.strip_suffix("/v1").unwrap_or(base)),
        Style::OpenAi => format!("{base}/models"),
    }
}

/// Err(message) never contains the key.
pub async fn fetch_models(
    style: Style,
    base_url: &str,
    api_key: &str,
) -> Result<Vec<String>, String> {
    let base = models_url(style, base_url);
    // No redirects: the key header would follow a redirect to another host.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("http client error: {e}"))?;
    let mut all: Vec<serde_json::Value> = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let req = match style {
            Style::Anthropic => {
                let mut query: Vec<(&str, String)> = vec![("limit", "1000".into())];
                if let Some(a) = &after {
                    query.push(("after_id", a.clone())); // percent-encoded by reqwest
                }
                client
                    .get(&base)
                    .query(&query)
                    .header("x-api-key", api_key)
                    .header("anthropic-version", "2023-06-01")
            }
            // Not paginated, and Google's endpoint answers 400 to unknown parameters.
            Style::OpenAi => client.get(&base).bearer_auth(api_key),
        };
        let r = req
            .send()
            .await
            .map_err(|e| format!("network error: {}", e.without_url()))?;
        if !r.status().is_success() {
            return Err(format!("endpoint answered HTTP {}", r.status().as_u16()));
        }
        // A model list is a few hundred KB at most: refuse anything bigger instead of buffering it.
        if r.content_length().is_some_and(|n| n > MAX_BODY_BYTES) {
            return Err("endpoint answered with an oversized body".into());
        }
        let mut r = r;
        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = r
            .chunk()
            .await
            .map_err(|e| format!("network error: {}", e.without_url()))?
        {
            if (body.len() + chunk.len()) as u64 > MAX_BODY_BYTES {
                return Err("endpoint answered with an oversized body".into());
            }
            body.extend_from_slice(&chunk);
        }
        let v: serde_json::Value = serde_json::from_slice(&body)
            .map_err(|_| "bad response: not valid JSON".to_string())?;
        if let Some(d) = v.get("data").and_then(|d| d.as_array()) {
            all.extend(d.iter().cloned());
        }
        let more = matches!(style, Style::Anthropic)
            && v.get("has_more").and_then(|h| h.as_bool()) == Some(true);
        after = v
            .get("last_id")
            .and_then(|i| i.as_str())
            .filter(|i| more && !i.is_empty() && i.len() <= 256)
            .map(str::to_string);
        if after.is_none() {
            break;
        }
    }
    let mut ids = parse_models(&serde_json::json!({ "data": all }));
    if matches!(style, Style::OpenAi) {
        // Google lists ids as `models/<id>`; requests and the config use the bare id.
        ids = ids
            .into_iter()
            .map(|id| match id.strip_prefix("models/") {
                Some(bare) if !bare.is_empty() => bare.to_string(),
                _ => id,
            })
            .collect();
        ids = chat_models_only(ids);
    }
    if ids.is_empty() {
        Err("endpoint returned no models".into())
    } else {
        Ok(ids)
    }
}

/// [`ModelCatalog`] over the provider the client handed to the core (`config.set "provider"`).
pub struct ProviderModelCatalog(pub crate::SharedProvider);

#[async_trait::async_trait]
impl ModelCatalog for ProviderModelCatalog {
    async fn list(&self, provider_id: Option<&str>) -> Result<(String, Vec<String>), CatalogError> {
        let cfg: Option<ProviderConfig> = self.0.read().unwrap().clone();
        let cfg = cfg
            .filter(|c| !c.api_key.is_empty())
            .ok_or_else(|| CatalogError::NotConfigured("no provider or key configured".into()))?;
        if provider_id.is_some_and(|p| p != cfg.id) {
            return Err(CatalogError::NotConfigured(format!(
                "provider '{}' is not the configured provider",
                provider_id.unwrap_or_default()
            )));
        }
        let ids = fetch_models(cfg.style, &cfg.base_url, &cfg.api_key)
            .await
            .map_err(CatalogError::Failed)?;
        Ok((cfg.id, ids))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn catalog_lists_for_the_configured_provider_and_hides_the_key() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("x-api-key", "sk-dummy"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"data":[{"id":"m1"},{"id":"m2"}]})),
            )
            .mount(&s)
            .await;
        let shared = crate::provider::new_shared();
        let cat = ProviderModelCatalog(shared.clone());
        assert!(matches!(
            cat.list(None).await,
            Err(CatalogError::NotConfigured(_))
        ));
        *shared.write().unwrap() = Some(ProviderConfig {
            id: "anthropic".into(),
            style: Style::Anthropic,
            base_url: format!("{}/v1", s.uri()),
            model: "m1".into(),
            api_key: "sk-dummy".into(),
        });
        let (id, ids) = cat.list(None).await.unwrap();
        assert_eq!(
            (id.as_str(), ids),
            ("anthropic", vec!["m1".into(), "m2".into()])
        );
        assert!(cat.list(Some("anthropic")).await.is_ok());
        assert!(matches!(
            cat.list(Some("other")).await,
            Err(CatalogError::NotConfigured(_))
        ));
        // a failing endpoint: the error names the status, never the key
        let bad = ProviderConfig {
            base_url: format!("{}/nope", s.uri()),
            ..shared.read().unwrap().clone().unwrap()
        };
        *shared.write().unwrap() = Some(bad);
        match cat.list(None).await {
            Err(CatalogError::Failed(m)) => assert!(m.contains("404") && !m.contains("sk-dummy")),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn an_openai_style_list_is_asked_without_a_query_and_ids_are_bare() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"data":[{"id":"models/gemini-x"},{"id":"plain"}]}),
            ))
            .mount(&s)
            .await;
        let r = fetch_models(Style::OpenAi, &format!("{}/v1", s.uri()), "sk-dummy").await;
        assert_eq!(r.unwrap(), ["gemini-x", "plain"]);
        let sent = s.received_requests().await.unwrap();
        assert_eq!(sent[0].url.query(), None);
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_so_the_key_never_reaches_another_host() {
        let other = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":"x"}]})),
            )
            .mount(&other)
            .await;
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/v1/models", other.uri())),
            )
            .mount(&s)
            .await;
        let r = fetch_models(Style::Anthropic, &format!("{}/v1", s.uri()), "sk-dummy").await;
        assert!(r.is_err(), "{r:?}");
        assert!(
            other.received_requests().await.unwrap().is_empty(),
            "the redirect was followed"
        );
    }

    #[tokio::test]
    async fn an_oversized_answer_is_refused() {
        let s = MockServer::start().await;
        let big = format!(
            "{{\"data\":[{{\"id\":\"{}\"}}]}}",
            "a".repeat(5 * 1024 * 1024)
        );
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_string(big))
            .mount(&s)
            .await;
        let r = fetch_models(Style::OpenAi, &format!("{}/v1", s.uri()), "sk-dummy").await;
        assert!(r.unwrap_err().contains("oversized"));
    }
}
