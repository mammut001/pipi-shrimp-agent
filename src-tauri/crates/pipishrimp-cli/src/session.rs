//! Shared connect sequence for TUI and headless clients.

use pipishrimp_protocol::{ClientKind, SessionCreateParams};
use serde_json::json;

use crate::client::{Client, ClientError};
use crate::onboarding::resolve::Resolved;

/// Hand the provider settings (including the key, over the private core
/// connection only) to the core. The key is never logged or echoed.
pub async fn apply_provider(client: &Client, r: &Resolved) -> Result<(), ClientError> {
    let v = json!({
        "id": r.provider.id,
        "style": r.provider.style.as_str(),
        "baseUrl": r.base_url,
        "model": r.model,
        "apiKey": r.api_key,
    });
    match client.config_set("provider", v).await {
        // Older/mock cores without config.set: tolerate.
        Err(ClientError::Rpc(e)) if e.code == pipishrimp_protocol::error_code::METHOD_NOT_FOUND => {
            Ok(())
        }
        other => other,
    }
}

/// initialize + (optional) provider config + session.create. Returns session id.
pub async fn start(
    client: &Client,
    kind: ClientKind,
    capabilities: Vec<String>,
    resolved: Option<&Resolved>,
) -> Result<String, ClientError> {
    client.initialize(kind, capabilities).await?;
    if let Some(r) = resolved {
        apply_provider(client, r).await?;
    }
    let s = client
        .session_create(SessionCreateParams {
            model: resolved.map(|r| r.model.clone()),
            // Tools and acceptance commands run in the directory the CLI was started in.
            project_folder: std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned()),
            ..Default::default()
        })
        .await?;
    Ok(s.session_id)
}
