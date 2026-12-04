//! Thin Tauri layer over `core_bridge`.

use crate::core_bridge::{CoreBridge, CoreEmitter};
use serde_json::Value;
use tauri::{Emitter, State};

/// Emits to every window.
pub struct TauriEmitter(pub tauri::AppHandle);

impl CoreEmitter for TauriEmitter {
    fn emit(&self, event: &str, payload: Value) {
        let _ = self.0.emit(event, payload);
    }
}

#[tauri::command]
pub async fn core_start(bridge: State<'_, CoreBridge>) -> Result<(), String> {
    bridge.start().await
}

#[tauri::command]
pub async fn core_request(
    bridge: State<'_, CoreBridge>,
    method: String,
    params: Value,
) -> Result<Value, String> {
    bridge.request(&method, params).await
}

/// Answer a core -> client request delivered via the `core-request` event.
/// Exactly one of `result` / `error` (`{code, message, data?}`) is used; with
/// neither, the result is `null`.
#[tauri::command]
pub async fn core_respond(
    bridge: State<'_, CoreBridge>,
    id: Value,
    result: Option<Value>,
    error: Option<Value>,
) -> Result<(), String> {
    let outcome = match error {
        Some(e) => Err(e),
        None => Ok(result.unwrap_or(Value::Null)),
    };
    bridge.respond(id, outcome).await
}

/// The provider saved by the `pipishrimp` CLI (`pipishrimp config export`), so the desktop app
/// uses the same provider, model and key. `{ok: true, provider}` or `{ok: false, error}`;
/// never an Err for "not configured" (that is a normal state).
#[tauri::command]
pub async fn cli_provider_config() -> Result<Value, String> {
    let bin = crate::core_bridge::process::resolve_keeper_binary()?;
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(["config", "export"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(20), cmd.output())
        .await
        .map_err(|_| "timed out reading the pipishrimp config (a keychain prompt may be open)".to_string())?
        .map_err(|e| format!("could not run pipishrimp: {e}"))?;
    // An older installed CLI without `config export`: ask the bundled one instead.
    let out = if !out.status.success()
        && String::from_utf8_lossy(&out.stderr).contains("unrecognized subcommand")
        && !cfg!(debug_assertions)
    {
        match crate::core_bridge::process::resolve_binary() {
            Ok(bundled) => {
                let mut cmd = tokio::process::Command::new(bundled);
                cmd.args(["config", "export"])
                    .stdin(std::process::Stdio::null())
                    .kill_on_drop(true);
                tokio::time::timeout(std::time::Duration::from_secs(20), cmd.output())
                    .await
                    .map_err(|_| "timed out reading the pipishrimp config".to_string())?
                    .map_err(|e| format!("could not run pipishrimp: {e}"))?
            }
            Err(_) => out,
        }
    } else {
        out
    };
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Ok(serde_json::json!({"ok": false, "error": err}));
    }
    match serde_json::from_slice::<Value>(&out.stdout) {
        Ok(provider) => Ok(serde_json::json!({"ok": true, "provider": provider})),
        Err(e) => Ok(serde_json::json!({"ok": false, "error": format!("unreadable config: {e}")})),
    }
}

#[tauri::command]
pub async fn core_stop(bridge: State<'_, CoreBridge>) -> Result<(), String> {
    bridge.stop().await
}
