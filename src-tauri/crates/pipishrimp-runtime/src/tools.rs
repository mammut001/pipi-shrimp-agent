//! `ToolExecutor` over the engine tool registry.
//!
//! Only a CLI-appropriate subset of the registry is exposed (no ssh, browser,
//! bootstrap or test tools). SSH tools stay out on purpose: they take the
//! password/identity as call arguments, which the core would persist in the
//! session store and event replay buffer (see docs/design/autoresearch-core-routing.md). Execution goes through the engine's own
//! `execution_policy` (workspace binding, approval tokens) and `path_security`
//! (inside the handlers). The `PermissionGate` in the core has already
//! approved the call by the time `execute` runs, so a policy
//! "awaiting_confirmation" is satisfied with a one-shot approval token.

use anyhow::Result;
use async_trait::async_trait;
use pipishrimp_core::{ToolContext, ToolExecutor, ToolOutput, ToolSpec};
use pipishrimp_engine::tools::execution_policy::preview_request_policy;
use pipishrimp_engine::tools::process_manager::cancel_execution;
use pipishrimp_engine::tools::registry::{register_builtin_tools, ToolRegistry};
use pipishrimp_engine::tools::{ToolCallRequest, ToolExecutionSource};
use pipishrimp_protocol::{RiskLevel, ToolCall};
use serde_json::Value;
use std::sync::Arc;

/// (name, risk). Read-only comes from the registry metadata.
pub const EXPOSED_TOOLS: &[(&str, RiskLevel)] = &[
    ("read_file", RiskLevel::Low),
    ("list_files", RiskLevel::Low),
    ("path_exists", RiskLevel::Low),
    ("search_files", RiskLevel::Low),
    ("glob_search", RiskLevel::Low),
    ("grep_files", RiskLevel::Low),
    ("write_file", RiskLevel::Medium),
    ("edit_file", RiskLevel::Medium),
    ("create_directory", RiskLevel::Medium),
    ("execute_command", RiskLevel::High),
    (WORKSPACE_TOOL, RiskLevel::Low),
];

/// Answered by the executor itself (no registry handler): the session's work dir.
pub const WORKSPACE_TOOL: &str = "get_current_workspace";

/// Risk for a tool name; anything not in the table is High.
pub fn risk_for(name: &str) -> RiskLevel {
    EXPOSED_TOOLS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, r)| *r)
        .unwrap_or(RiskLevel::High)
}

pub struct EngineToolExecutor {
    registry: Arc<ToolRegistry>,
    /// Used when a session has no project folder.
    default_work_dir: Option<String>,
}

impl EngineToolExecutor {
    pub fn new() -> Self {
        let mut registry = ToolRegistry::new();
        register_builtin_tools(&mut registry);
        Self {
            registry: Arc::new(registry),
            default_work_dir: std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned()),
        }
    }

    pub fn with_default_work_dir(mut self, dir: Option<String>) -> Self {
        self.default_work_dir = dir;
        self
    }

    fn exposed_names() -> Vec<String> {
        EXPOSED_TOOLS.iter().map(|(n, _)| n.to_string()).collect()
    }
}

impl Default for EngineToolExecutor {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ToolExecutor for EngineToolExecutor {
    fn list_tools(&self) -> Vec<ToolSpec> {
        let schemas = self.registry.get_anthropic_tools_schema();
        EXPOSED_TOOLS
            .iter()
            .filter_map(|(name, risk)| {
                if *name == WORKSPACE_TOOL {
                    return Some(ToolSpec {
                        name: WORKSPACE_TOOL.to_string(),
                        description: "Get the current session's bound working directory path.".into(),
                        input_schema: serde_json::json!({
                            "type": "object", "properties": {}, "required": [], "additionalProperties": false
                        }),
                        read_only: true,
                        risk: *risk,
                    });
                }
                let s = schemas.iter().find(|s| s["name"] == *name)?;
                Some(ToolSpec {
                    name: name.to_string(),
                    description: s["description"].as_str().unwrap_or_default().to_string(),
                    input_schema: s["input_schema"].clone(),
                    read_only: self.registry.is_read_only(name),
                    risk: *risk,
                })
            })
            .collect()
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput> {
        if !EXPOSED_TOOLS.iter().any(|(n, _)| *n == call.name) {
            return Ok(ToolOutput::error(format!("Unknown tool: {}", call.name)));
        }
        if call.name == WORKSPACE_TOOL {
            // Same payloads as the desktop's legacy synthetic tool. Only the
            // session's own folder counts: the process cwd fallback is not a binding.
            let bound = ctx.work_dir.as_deref().filter(|d| !d.trim().is_empty());
            return Ok(match bound {
                Some(dir) => ToolOutput::ok(
                    serde_json::json!({
                        "work_dir": dir,
                        "message": format!("Current working directory: {dir}"),
                    })
                    .to_string(),
                ),
                None => ToolOutput::error(
                    serde_json::json!({"error": true, "message": "No working directory is currently bound."})
                        .to_string(),
                ),
            });
        }
        let mut args: Value = match serde_json::from_str(&call.arguments) {
            Ok(v) => v,
            Err(e) => {
                return Ok(ToolOutput::error(format!(
                    "Invalid JSON arguments for tool '{}': {e}",
                    call.name
                )))
            }
        };
        // Lets us kill a running command when the turn is cancelled.
        let execution_id = (call.name == "execute_command").then(|| {
            let id = format!("cli-{}", uuid::Uuid::new_v4());
            if let Some(o) = args.as_object_mut() {
                o.insert("executionId".into(), Value::String(id.clone()));
            }
            id
        });

        let work_dir = ctx
            .work_dir
            .clone()
            .filter(|d| !d.trim().is_empty())
            .or_else(|| self.default_work_dir.clone());
        let mut req = ToolCallRequest {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: args.to_string(),
            work_dir,
            source: ToolExecutionSource::AssistantToolCall,
            allowed_tools: Some(Self::exposed_names()),
            api_key: None,
            model: None,
            base_url: None,
            provider: None,
            api_format: None,
            provider_capabilities: None,
            approval_token: None,
            execution_mode: None,
        };

        let preview = match preview_request_policy(&req, &args, Some(&ctx.session_id)) {
            Ok(p) => p,
            Err(e) => return Ok(ToolOutput::error(e.to_string())),
        };
        match preview.decision.as_str() {
            "rejected" => {
                return Ok(ToolOutput::error(
                    preview.reason.unwrap_or_else(|| "rejected by policy".into()),
                ))
            }
            // The core's PermissionGate already approved this call.
            "awaiting_confirmation" => req.approval_token = preview.approval_token,
            _ => {}
        }

        let registry = self.registry.clone();
        let session_id = ctx.session_id.clone();
        let handle = tokio::runtime::Handle::current();
        let mut task = tokio::task::spawn_blocking(move || {
            handle.block_on(registry.execute_with_context(&req, Some(&session_id)))
        });

        tokio::select! {
            joined = &mut task => match joined {
                Ok(Ok(r)) => Ok(if r.is_error {
                    ToolOutput::error(r.content)
                } else {
                    ToolOutput::ok(r.content)
                }),
                Ok(Err(e)) => Ok(ToolOutput::error(e.to_string())),
                Err(e) => Ok(ToolOutput::error(format!("tool task failed: {e}"))),
            },
            _ = ctx.cancel.cancelled() => {
                if let Some(id) = execution_id {
                    let _ = cancel_execution(&id);
                }
                Ok(ToolOutput::error("cancelled"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    fn ctx(dir: &std::path::Path) -> ToolContext {
        ToolContext {
            session_id: "s1".into(),
            turn_id: "t1".into(),
            work_dir: Some(dir.to_string_lossy().into_owned()),
            cancel: CancellationToken::new(),
        }
    }

    fn call(name: &str, args: Value) -> ToolCall {
        ToolCall { id: format!("c-{name}"), name: name.into(), arguments: args.to_string() }
    }

    #[test]
    fn metadata_table() {
        let ex = EngineToolExecutor::new();
        let specs = ex.list_tools();
        assert_eq!(specs.len(), EXPOSED_TOOLS.len());
        let get = |n: &str| specs.iter().find(|s| s.name == n).unwrap().clone();
        for n in ["read_file", "list_files", "path_exists", "search_files", "glob_search", "grep_files"] {
            let s = get(n);
            assert!(s.read_only, "{n}");
            assert_eq!(s.risk, RiskLevel::Low, "{n}");
        }
        assert!(!get("write_file").read_only);
        assert_eq!(get("write_file").risk, RiskLevel::Medium);
        assert_eq!(get("execute_command").risk, RiskLevel::High);
        assert!(!get("execute_command").read_only);
        assert_eq!(risk_for("something_unknown"), RiskLevel::High);
        let ws = get(WORKSPACE_TOOL);
        assert!(ws.read_only);
        assert_eq!(ws.risk, RiskLevel::Low);
    }

    #[tokio::test]
    async fn bash_echo_runs_in_work_dir() {
        let dir = tempfile::tempdir().unwrap();
        let ex = EngineToolExecutor::new();
        let out = ex
            .execute(&call("execute_command", serde_json::json!({"command": "echo hello-cli && pwd"})), &ctx(dir.path()))
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("hello-cli"), "{}", out.content);
    }

    #[tokio::test]
    async fn write_then_read_file() {
        let dir = tempfile::tempdir().unwrap();
        let ex = EngineToolExecutor::new();
        let c = ctx(dir.path());
        let w = ex
            .execute(&call("write_file", serde_json::json!({"path": "a.txt", "content": "payload"})), &c)
            .await
            .unwrap();
        assert!(!w.is_error, "{}", w.content);
        assert_eq!(std::fs::read_to_string(dir.path().join("a.txt")).unwrap(), "payload");
        let r = ex
            .execute(&call("read_file", serde_json::json!({"path": "a.txt"})), &c)
            .await
            .unwrap();
        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.contains("payload"));
    }

    #[test]
    fn edit_file_is_a_medium_risk_write_tool() {
        let ex = EngineToolExecutor::new();
        let specs = ex.list_tools();
        let s = specs.iter().find(|s| s.name == "edit_file").expect("edit_file exposed");
        assert!(!s.read_only);
        assert_eq!(s.risk, RiskLevel::Medium);
        assert!(s.description.contains("EXACTLY ONCE"));
        assert_eq!(s.input_schema["required"], serde_json::json!(["path"]));
    }

    #[tokio::test]
    async fn edit_file_through_executor() {
        let dir = tempfile::tempdir().unwrap();
        let ex = EngineToolExecutor::new();
        let c = ctx(dir.path());
        std::fs::write(dir.path().join("a.txt"), "alpha\nbeta\ngamma\n").unwrap();
        let ok = ex
            .execute(
                &call(
                    "edit_file",
                    serde_json::json!({"path": "a.txt", "edits": [
                        {"old_text": "alpha", "new_text": "ALPHA"},
                        {"old_text": "gamma\n", "new_text": ""}
                    ]}),
                ),
                &c,
            )
            .await
            .unwrap();
        assert!(!ok.is_error, "{}", ok.content);
        assert!(ok.content.contains("-alpha") && ok.content.contains("+ALPHA"), "{}", ok.content);
        assert_eq!(std::fs::read_to_string(dir.path().join("a.txt")).unwrap(), "ALPHA\nbeta\n");

        // single-edit shape; ambiguous match fails atomically with a readable error
        std::fs::write(dir.path().join("b.txt"), "x\nx\n").unwrap();
        let bad = ex
            .execute(&call("edit_file", serde_json::json!({"path": "b.txt", "old_text": "x", "new_text": "y"})), &c)
            .await
            .unwrap();
        assert!(bad.is_error);
        assert!(bad.content.contains("2 times") && bad.content.contains("lines 1, 2"), "{}", bad.content);
        assert_eq!(std::fs::read_to_string(dir.path().join("b.txt")).unwrap(), "x\nx\n");

        // escape attempts are refused
        let out = tempfile::tempdir().unwrap();
        std::fs::write(out.path().join("s.txt"), "secret").unwrap();
        let abs = out.path().join("s.txt").to_string_lossy().into_owned();
        let esc = ex
            .execute(&call("edit_file", serde_json::json!({"path": abs, "old_text": "secret", "new_text": "x"})), &c)
            .await
            .unwrap();
        assert!(esc.is_error, "{}", esc.content);
        assert_eq!(std::fs::read_to_string(out.path().join("s.txt")).unwrap(), "secret");
    }

    #[tokio::test]
    async fn unknown_tool_and_bad_json_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let ex = EngineToolExecutor::new();
        let c = ctx(dir.path());
        let o = ex.execute(&call("rm_rf", serde_json::json!({})), &c).await.unwrap();
        assert!(o.is_error);
        let bad = ToolCall { id: "x".into(), name: "read_file".into(), arguments: "{nope".into() };
        assert!(ex.execute(&bad, &c).await.unwrap().is_error);
        // ssh tools exist in the registry but are not exposed.
        let o = ex.execute(&call("ssh_exec", serde_json::json!({"command": "ls"})), &c).await.unwrap();
        assert!(o.is_error);
    }

    #[tokio::test]
    async fn get_current_workspace_returns_the_bound_dir() {
        let dir = tempfile::tempdir().unwrap();
        let ex = EngineToolExecutor::new().with_default_work_dir(Some("/should/not/be/used".into()));
        let out = ex
            .execute(&call(WORKSPACE_TOOL, serde_json::json!({})), &ctx(dir.path()))
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v["work_dir"], dir.path().to_string_lossy().as_ref());
        assert!(v["message"].as_str().unwrap().starts_with("Current working directory: "));

        let mut unbound = ctx(dir.path());
        unbound.work_dir = None;
        let out = ex.execute(&call(WORKSPACE_TOOL, serde_json::json!({})), &unbound).await.unwrap();
        assert!(out.is_error);
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v["error"], true);
        assert_eq!(v["message"], "No working directory is currently bound.");
    }

    #[tokio::test]
    async fn path_security_blocks_dangerous_command() {
        let dir = tempfile::tempdir().unwrap();
        let ex = EngineToolExecutor::new();
        let o = ex
            .execute(&call("execute_command", serde_json::json!({"command": "rm -rf /"})), &ctx(dir.path()))
            .await
            .unwrap();
        assert!(o.is_error, "{}", o.content);
    }

    #[tokio::test]
    async fn cancellation_returns_promptly() {
        let dir = tempfile::tempdir().unwrap();
        let ex = EngineToolExecutor::new();
        let c = ctx(dir.path());
        let token = c.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            token.cancel();
        });
        let start = std::time::Instant::now();
        let o = ex
            .execute(&call("execute_command", serde_json::json!({"command": "sleep 20"})), &c)
            .await
            .unwrap();
        assert!(o.is_error);
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
    }
}
