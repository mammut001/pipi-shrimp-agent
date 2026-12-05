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

const CLI_TIMEOUT: Duration = Duration::from_secs(20);
/// Fetching the registry index and a package can take a while on a slow network.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(120);

async fn run_cli(
    bin: std::path::PathBuf,
    args: &[String],
    cwd: Option<&str>,
    limit: Duration,
) -> Result<std::process::Output, String> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    crate::core_bridge::process::no_console_window(&mut cmd);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    tokio::time::timeout(limit, cmd.output())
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
    let mut out = run_cli(
        process::resolve_keeper_binary()?,
        &args,
        cwd.as_deref(),
        CLI_TIMEOUT,
    )
    .await?;
    let unknown = |o: &std::process::Output| {
        let err = String::from_utf8_lossy(&o.stderr);
        err.contains("unrecognized subcommand") || err.contains("unexpected argument")
    };
    if !out.status.success() && unknown(&out) && !cfg!(debug_assertions) {
        if let Ok(bundled) = process::resolve_binary() {
            out = run_cli(bundled, &args, cwd.as_deref(), CLI_TIMEOUT).await?;
        }
    }
    Ok(json!({
        "ok": out.status.success(),
        "stdout": String::from_utf8_lossy(&out.stdout),
        "stderr": String::from_utf8_lossy(&out.stderr),
    }))
}

/// A registry plugin name (`valid_plugin_name` in pipishrimp-plugins).
fn plugin_name_ok(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// The version in the first line of the CLI's install summary (`Install plugin "browser" 1.0.0`).
fn summary_version(summary: &str, name: &str) -> Option<String> {
    let first = summary.lines().next()?.trim();
    let v = first
        .strip_prefix(&format!("Install plugin \"{name}\" "))?
        .trim();
    let ok = !v.is_empty()
        && v.len() <= 64
        && v.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'+'));
    ok.then(|| v.to_string())
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim().to_string()
}

/// Installs a registry plugin the way the TUI offer does: `pipishrimp plugin install <name>`
/// prints what the plugin provides and refuses without a terminal; the shell shows that summary
/// in a native dialog and, on Install, runs `plugin install <name>@<version> --yes`, so exactly
/// the version shown is installed. The question and the answer stay in the shell: the webview can
/// ask for an install but cannot approve one. Returns `{installed, message}`.
#[tauri::command]
pub async fn plugin_install(app: tauri::AppHandle, name: String) -> Result<Value, String> {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
    if !plugin_name_ok(&name) {
        return Err(format!("not a plugin name: {name:?}"));
    }
    let bin = process::resolve_keeper_binary()?;
    let ask = vec!["plugin".to_string(), "install".to_string(), name.clone()];
    let preview = run_cli(bin.clone(), &ask, None, INSTALL_TIMEOUT).await?;
    // Exit code 2: the summary is printed and a confirmation is needed.
    let summary = text(&preview.stdout);
    let version = match (preview.status.code(), summary_version(&summary, &name)) {
        (Some(2), Some(v)) => v,
        _ => {
            let err = text(&preview.stderr);
            return Err(if err.is_empty() {
                format!("pipishrimp plugin install {name} did not show what it would install")
            } else {
                err.trim_start_matches("error: ").to_string()
            });
        }
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .message(summary)
        .title(format!("Install the \"{name}\" plugin?"))
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Install".into(),
            "Cancel".into(),
        ))
        .show(move |ok| {
            let _ = tx.send(ok);
        });
    if !rx.await.unwrap_or(false) {
        return Ok(json!({ "installed": false, "message": "cancelled; nothing was installed" }));
    }
    let install = vec![
        "plugin".to_string(),
        "install".to_string(),
        format!("{name}@{version}"),
        "--yes".to_string(),
    ];
    let out = run_cli(bin, &install, None, INSTALL_TIMEOUT).await?;
    let stdout = text(&out.stdout);
    let message = if out.status.success() {
        // `--yes` prints the summary again; the result is the "installed ..." line.
        stdout
            .lines()
            .find(|l| l.starts_with("installed "))
            .unwrap_or("installed")
            .to_string()
    } else {
        let err = text(&out.stderr);
        if err.is_empty() {
            stdout
        } else {
            err
        }
    };
    Ok(json!({ "installed": out.status.success(), "message": message }))
}

#[cfg(test)]
mod tests {
    use super::{cli_allowed, plugin_name_ok, summary_version};

    #[test]
    fn installs_take_a_registry_name_and_the_version_the_summary_showed() {
        assert!(plugin_name_ok("browser"));
        assert!(plugin_name_ok("docs-skills"));
        assert!(!plugin_name_ok("browser@1.0.0"));
        assert!(!plugin_name_ok("../x"));
        assert!(!plugin_name_ok("--yes"));
        assert!(!plugin_name_ok(""));
        let summary = "Install plugin \"browser\" 1.0.0\n  Browser automation";
        assert_eq!(
            summary_version(summary, "browser").as_deref(),
            Some("1.0.0")
        );
        assert_eq!(summary_version(summary, "chrome"), None);
        assert_eq!(
            summary_version("Install plugin \"browser\" 1.0.0 --force", "browser"),
            None
        );
        assert_eq!(summary_version("", "browser"), None);
    }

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
