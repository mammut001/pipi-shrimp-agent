//! The Tauri commands: a thin layer over `core_bridge` plus a few allowlisted `pipishrimp`
//! subcommands (the CLI owns the provider, the key, the default model and the price table).

use crate::core_bridge::{process, CoreBridge, CoreEmitter};
use serde_json::{json, Value};
use std::time::Duration;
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

#[tauri::command]
pub async fn core_stop(bridge: State<'_, CoreBridge>) -> Result<(), String> {
    bridge.stop().await
}

/// The `pipishrimp` subcommands the webview may run. Keep in step with
/// `tools/dev/core-bridge.mjs`.
pub fn cli_allowed(args: &[String]) -> bool {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    matches!(
        a.as_slice(),
        ["config", "export"]
            | ["config", "set", "model", _]
            | ["context"]
            | ["context", "--prompt"]
            | ["plugin", "list"]
            | ["plugin", "commands"]
            | ["pricing", "export"]
    ) || matches!(a.as_slice(), ["plugin", "expand", input] if input.starts_with('/'))
}

async fn run_cli(
    bin: std::path::PathBuf,
    args: &[String],
    cwd: Option<&str>,
) -> Result<std::process::Output, String> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    tokio::time::timeout(Duration::from_secs(20), cmd.output())
        .await
        .map_err(|_| "timed out running pipishrimp (a keychain prompt may be open)".to_string())?
        .map_err(|e| format!("could not run pipishrimp: {e}"))
}

/// Runs `pipishrimp <args>` (allowlisted) and returns `{ok, stdout, stderr}`.
///
/// Uses the installed CLI first: macOS ties keychain access to the code signature, so the CLI
/// that stored the key reads it without a prompt. An older installed CLI that lacks a subcommand
/// falls back to the bundled one (release builds only).
#[tauri::command]
pub async fn cli_run(args: Vec<String>, cwd: Option<String>) -> Result<Value, String> {
    if !cli_allowed(&args) {
        return Err(format!(
            "pipishrimp {} is not allowed from the app",
            args.join(" ")
        ));
    }
    let mut out = run_cli(process::resolve_keeper_binary()?, &args, cwd.as_deref()).await?;
    let unknown = |o: &std::process::Output| {
        let err = String::from_utf8_lossy(&o.stderr);
        err.contains("unrecognized subcommand") || err.contains("unexpected argument")
    };
    if !out.status.success() && unknown(&out) && !cfg!(debug_assertions) {
        if let Ok(bundled) = process::resolve_binary() {
            out = run_cli(bundled, &args, cwd.as_deref()).await?;
        }
    }
    Ok(json!({
        "ok": out.status.success(),
        "stdout": String::from_utf8_lossy(&out.stdout),
        "stderr": String::from_utf8_lossy(&out.stderr),
    }))
}

#[cfg(test)]
mod tests {
    use super::cli_allowed;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn only_the_listed_subcommands_may_run() {
        assert!(cli_allowed(&v(&["config", "export"])));
        assert!(cli_allowed(&v(&["config", "set", "model", "claude-x"])));
        assert!(cli_allowed(&v(&["context", "--prompt"])));
        assert!(cli_allowed(&v(&["pricing", "export"])));
        assert!(!cli_allowed(&v(&["config", "set", "provider", "x"])));
        assert!(!cli_allowed(&v(&["run", "rm -rf /"])));
        assert!(!cli_allowed(&v(&["logout"])));
        assert!(cli_allowed(&v(&["plugin", "commands"])));
        assert!(cli_allowed(&v(&[
            "plugin",
            "expand",
            "/browse example.com"
        ])));
        assert!(!cli_allowed(&v(&["plugin", "expand", "--help"])));
        assert!(!cli_allowed(&v(&["plugin", "remove", "browser"])));
        assert!(!cli_allowed(&v(&["config", "export", "--extra"])));
        assert!(!cli_allowed(&v(&[])));
    }
}
