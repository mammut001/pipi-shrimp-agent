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
    // Not `grep_files`: search_files already falls back to grep, and a second search tool
    // only gave the model a choice to get wrong.
    ("write_file", RiskLevel::Medium),
    ("edit_file", RiskLevel::Medium),
    ("create_directory", RiskLevel::Medium),
    ("execute_command", RiskLevel::High),
    // Reading papers (for `/research` and general use): local PDF text, arXiv search.
    ("pdf_read", RiskLevel::Low),
    ("arxiv_search", RiskLevel::Low),
    (WORKSPACE_TOOL, RiskLevel::Low),
    (PLAN_TOOL, RiskLevel::Low),
    (LOAD_SKILL_TOOL, RiskLevel::Low),
];

/// Answered by the executor itself: the SKILL.md body of an enabled plugin skill.
/// Takes only a skill `name`, never a path. Listed only when a plugin provides skills.
pub const LOAD_SKILL_TOOL: &str = "load_skill";

/// Answered by the executor itself: the agent's checklist for a multi-step task. Clients show
/// it from the call's arguments; nothing is stored besides the conversation.
/// `PIPISHRIMP_NO_PLAN_TOOL=1` leaves it out.
pub const PLAN_TOOL: &str = "update_plan";

fn plan_tool_disabled() -> bool {
    std::env::var("PIPISHRIMP_NO_PLAN_TOOL").is_ok_and(|v| v == "1")
}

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
    /// How plugins are located; `None` = process environment (`PIPISHRIMP_NO_PLUGINS` etc.).
    plugin_opts: Option<pipishrimp_plugins::LoadOptions>,
    /// Used when a session has no project folder.
    default_work_dir: Option<String>,
}

impl EngineToolExecutor {
    pub fn new() -> Self {
        let mut registry = ToolRegistry::new();
        register_builtin_tools(&mut registry);
        Self {
            registry: Arc::new(registry),
            plugin_opts: None,
            default_work_dir: std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned()),
        }
    }

    pub fn with_default_work_dir(mut self, dir: Option<String>) -> Self {
        self.default_work_dir = dir;
        self
    }

    /// Inject plugin locations (tests); default is the process environment.
    pub fn with_plugin_options(mut self, opts: pipishrimp_plugins::LoadOptions) -> Self {
        self.plugin_opts = Some(opts);
        self
    }

    /// Loaded fresh on each use: with nothing installed this is one `stat`, and it
    /// re-verifies the package checksum so a tampered skill is never served.
    fn plugins(&self) -> pipishrimp_plugins::PluginRegistry {
        let opts = self.plugin_opts.clone().unwrap_or_else(|| {
            pipishrimp_plugins::LoadOptions::new(env!("CARGO_PKG_VERSION"), Vec::new())
        });
        pipishrimp_plugins::PluginRegistry::load(opts)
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

impl EngineToolExecutor {
    fn load_skill(&self, arguments: &str) -> ToolOutput {
        let args: Value = match serde_json::from_str(arguments) {
            Ok(v) => v,
            Err(e) => {
                return ToolOutput::error(format!(
                    "Invalid JSON arguments for tool 'load_skill': {e}"
                ))
            }
        };
        let Some(obj) = args.as_object() else {
            return ToolOutput::error("load_skill expects an object with a `name` string");
        };
        if let Some(k) = obj.keys().find(|k| k.as_str() != "name") {
            return ToolOutput::error(format!(
                "load_skill takes only `name` (got `{k}`); it cannot read files or paths"
            ));
        }
        let Some(name) = obj.get("name").and_then(Value::as_str) else {
            return ToolOutput::error("load_skill expects `name` to be a string");
        };
        let reg = self.plugins();
        match reg.read_skill(name) {
            // The plugin's MCP tools are offered from the next request on.
            Ok(b) => ToolOutput {
                activates: vec![b.plugin.clone()],
                ..ToolOutput::ok(crate::plugin_skills::wrap_skill_body(
                    &reg.skills()
                        .iter()
                        .find(|s| s.plugin == b.plugin && s.name == b.name)
                        .map(|s| reg.skill_display_name(s))
                        .unwrap_or(b.name.clone()),
                    &b.plugin,
                    &b.body,
                    b.truncated,
                ))
            },
            Err(e) => ToolOutput::error(e),
        }
    }
}

#[async_trait]
impl ToolExecutor for EngineToolExecutor {
    fn list_tools(&self) -> Vec<ToolSpec> {
        let schemas = self.registry.get_anthropic_tools_schema();
        let has_skills = !self.plugins().skills().is_empty();
        EXPOSED_TOOLS
            .iter()
            .filter_map(|(name, risk)| {
                if *name == LOAD_SKILL_TOOL {
                    if !has_skills {
                        return None;
                    }
                    return Some(ToolSpec {
                        name: LOAD_SKILL_TOOL.to_string(),
                        description: "Load the full instructions of a plugin-provided skill listed in <available-skills>. \
                            Pass only the skill name (or plugin:skill). Returns the skill's SKILL.md text."
                            .into(),
                        input_schema: serde_json::json!({
                            "type": "object",
                            "properties": {
                                "name": {"type": "string", "description": "Skill name, or plugin:skill when the name is ambiguous"}
                            },
                            "required": ["name"],
                            "additionalProperties": false
                        }),
                        read_only: true,
                        risk: *risk,
                        grant_group: None,
                        deferred: None,
                    });
                }
                if *name == PLAN_TOOL {
                    if plan_tool_disabled() {
                        return None;
                    }
                    return Some(ToolSpec {
                        name: PLAN_TOOL.to_string(),
                        description: "Keep a checklist for a task with several steps: send the whole list each time, \
                            with each step's status. Mark a step in_progress before working on it and completed when it is done; \
                            one step in_progress at a time. Not for simple one- or two-step tasks."
                            .into(),
                        input_schema: serde_json::json!({
                            "type": "object",
                            "properties": {
                                "steps": {
                                    "type": "array",
                                    "minItems": 1,
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "step": {"type": "string", "description": "What to do, a few words"},
                                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]}
                                        },
                                        "required": ["step", "status"],
                                        "additionalProperties": false
                                    }
                                }
                            },
                            "required": ["steps"],
                            "additionalProperties": false
                        }),
                        read_only: true,
                        risk: *risk,
                        grant_group: None,
                        deferred: None,
                    });
                }
                if *name == WORKSPACE_TOOL {
                    return Some(ToolSpec {
                        name: WORKSPACE_TOOL.to_string(),
                        description: "Get the current session's bound working directory path.".into(),
                        input_schema: serde_json::json!({
                            "type": "object", "properties": {}, "required": [], "additionalProperties": false
                        }),
                        read_only: true,
                        risk: *risk,
                        grant_group: None,
                        deferred: None,
                    });
                }
                let s = schemas.iter().find(|s| s["name"] == *name)?;
                let mut input_schema = s["input_schema"].clone();
                // Set by `execute` for cancellation; a model that sees it invents values.
                if let Some(p) = input_schema["properties"].as_object_mut() {
                    p.remove("executionId");
                }
                Some(ToolSpec {
                    name: name.to_string(),
                    description: s["description"].as_str().unwrap_or_default().to_string(),
                    input_schema,
                    read_only: self.registry.is_read_only(name),
                    risk: *risk,
                    grant_group: None,
                    deferred: None,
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
        if call.name == LOAD_SKILL_TOOL {
            return Ok(self.load_skill(&call.arguments));
        }
        if call.name == PLAN_TOOL {
            return Ok(plan_reply(&call.arguments));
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
        // Lets us kill a running command or search when the turn is cancelled.
        let execution_id = matches!(
            call.name.as_str(),
            "execute_command" | "search_files" | "grep_files"
        )
        .then(|| {
            let id = format!("cli-{}", uuid::Uuid::new_v4());
            if let Some(o) = args.as_object_mut() {
                o.insert("executionId".into(), Value::String(id.clone()));
            }
            id
        });

        if ctx.cancel.is_cancelled() {
            return Ok(ToolOutput::error("cancelled"));
        }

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
                    preview
                        .reason
                        .unwrap_or_else(|| "rejected by policy".into()),
                ))
            }
            // The core's PermissionGate already approved this call.
            "awaiting_confirmation" => req.approval_token = preview.approval_token,
            _ => {}
        }

        if ctx.cancel.is_cancelled() {
            return Ok(ToolOutput::error("cancelled"));
        }

        // The caller may drop this future outright when the turn is cancelled, in which case the
        // `cancelled()` branch below never runs: the guard still kills the command then. Disarmed
        // once the task finishes or `cancel_now` has already run so we never cancel twice.
        let mut kill_on_drop = KillOnDrop(execution_id);
        let registry = self.registry.clone();
        let session_id = ctx.session_id.clone();
        let handle = tokio::runtime::Handle::current();
        let mut task = tokio::task::spawn_blocking(move || {
            handle.block_on(registry.execute_with_context(&req, Some(&session_id)))
        });

        let joined = if matches!(call.name.as_str(), "write_file" | "edit_file") {
            // Blocking writes cannot be aborted; wait so the core learns the real result
            // (the core bounds this wait with WRITE_CANCEL_GRACE).
            task.await
        } else {
            tokio::select! {
                joined = &mut task => joined,
                _ = ctx.cancel.cancelled() => {
                    kill_on_drop.cancel_now();
                    return Ok(ToolOutput::error("cancelled"));
                }
            }
        };
        kill_on_drop.disarm();
        match joined {
            Ok(Ok(r)) => Ok(if r.is_error {
                ToolOutput::error(r.content)
            } else {
                ToolOutput::ok(r.content)
            }),
            Ok(Err(e)) => Ok(ToolOutput::error(e.to_string())),
            Err(e) => Ok(ToolOutput::error(format!("tool task failed: {e}"))),
        }
    }
}

/// Stops a running command or search (with everything it started) when dropped.
struct KillOnDrop(Option<String>);

impl KillOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }

    fn cancel_now(&mut self) {
        if let Some(id) = self.0.take() {
            let _ = cancel_execution(&id);
        }
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        self.cancel_now();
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

    fn no_plugins(dir: &std::path::Path) -> pipishrimp_plugins::LoadOptions {
        let mut o = pipishrimp_plugins::LoadOptions::new("0.0.6", vec![]);
        o.paths = Some(pipishrimp_plugins::Paths {
            config_dir: dir.join("cfg"),
            data_dir: dir.join("data"),
        });
        o
    }

    fn call(name: &str, args: Value) -> ToolCall {
        ToolCall {
            id: format!("c-{name}"),
            name: name.into(),
            arguments: args.to_string(),
            extra_content: None,
        }
    }

    #[test]
    fn metadata_table() {
        let empty = tempfile::tempdir().unwrap();
        let ex = EngineToolExecutor::new().with_plugin_options(no_plugins(empty.path()));
        let specs = ex.list_tools();
        // load_skill is only listed when a plugin provides skills
        assert_eq!(specs.len(), EXPOSED_TOOLS.len() - 1);
        assert!(specs.iter().all(|s| s.name != LOAD_SKILL_TOOL));
        let get = |n: &str| specs.iter().find(|s| s.name == n).unwrap().clone();
        for n in [
            "read_file",
            "list_files",
            "path_exists",
            "search_files",
            "glob_search",
            "pdf_read",
            "arxiv_search",
        ] {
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
            .execute(
                &call(
                    "execute_command",
                    serde_json::json!({"command": "echo hello-cli && pwd"}),
                ),
                &ctx(dir.path()),
            )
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
            .execute(
                &call(
                    "write_file",
                    serde_json::json!({"path": "a.txt", "content": "payload"}),
                ),
                &c,
            )
            .await
            .unwrap();
        assert!(!w.is_error, "{}", w.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "payload"
        );
        let r = ex
            .execute(&call("read_file", serde_json::json!({"path": "a.txt"})), &c)
            .await
            .unwrap();
        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.contains("payload"));
    }

    #[test]
    fn edit_file_is_a_medium_risk_write_tool() {
        let empty = tempfile::tempdir().unwrap();
        let ex = EngineToolExecutor::new().with_plugin_options(no_plugins(empty.path()));
        let specs = ex.list_tools();
        let s = specs
            .iter()
            .find(|s| s.name == "edit_file")
            .expect("edit_file exposed");
        assert!(!s.read_only);
        assert_eq!(s.risk, RiskLevel::Medium);
        assert!(s.description.to_lowercase().contains("exactly once"));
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
        assert!(
            ok.content.contains("-alpha") && ok.content.contains("+ALPHA"),
            "{}",
            ok.content
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "ALPHA\nbeta\n"
        );

        // single-edit shape; ambiguous match fails atomically with a readable error
        std::fs::write(dir.path().join("b.txt"), "x\nx\n").unwrap();
        let bad = ex
            .execute(
                &call(
                    "edit_file",
                    serde_json::json!({"path": "b.txt", "old_text": "x", "new_text": "y"}),
                ),
                &c,
            )
            .await
            .unwrap();
        assert!(bad.is_error);
        assert!(
            bad.content.contains("2 times") && bad.content.contains("lines 1, 2"),
            "{}",
            bad.content
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "x\nx\n"
        );

        // escape attempts are refused
        let out = tempfile::tempdir().unwrap();
        std::fs::write(out.path().join("s.txt"), "secret").unwrap();
        let abs = out.path().join("s.txt").to_string_lossy().into_owned();
        let esc = ex
            .execute(
                &call(
                    "edit_file",
                    serde_json::json!({"path": abs, "old_text": "secret", "new_text": "x"}),
                ),
                &c,
            )
            .await
            .unwrap();
        assert!(esc.is_error, "{}", esc.content);
        assert_eq!(
            std::fs::read_to_string(out.path().join("s.txt")).unwrap(),
            "secret"
        );
    }

    #[tokio::test]
    async fn unknown_tool_and_bad_json_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let ex = EngineToolExecutor::new();
        let c = ctx(dir.path());
        let o = ex
            .execute(&call("rm_rf", serde_json::json!({})), &c)
            .await
            .unwrap();
        assert!(o.is_error);
        let bad = ToolCall {
            id: "x".into(),
            name: "read_file".into(),
            arguments: "{nope".into(),
            extra_content: None,
        };
        assert!(ex.execute(&bad, &c).await.unwrap().is_error);
        // ssh tools exist in the registry but are not exposed.
        let o = ex
            .execute(&call("ssh_exec", serde_json::json!({"command": "ls"})), &c)
            .await
            .unwrap();
        assert!(o.is_error);
    }

    #[tokio::test]
    async fn get_current_workspace_returns_the_bound_dir() {
        let dir = tempfile::tempdir().unwrap();
        let ex =
            EngineToolExecutor::new().with_default_work_dir(Some("/should/not/be/used".into()));
        let out = ex
            .execute(
                &call(WORKSPACE_TOOL, serde_json::json!({})),
                &ctx(dir.path()),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v["work_dir"], dir.path().to_string_lossy().as_ref());
        assert!(v["message"]
            .as_str()
            .unwrap()
            .starts_with("Current working directory: "));

        let mut unbound = ctx(dir.path());
        unbound.work_dir = None;
        let out = ex
            .execute(&call(WORKSPACE_TOOL, serde_json::json!({})), &unbound)
            .await
            .unwrap();
        assert!(out.is_error);
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v["error"], true);
        assert_eq!(v["message"], "No working directory is currently bound.");
    }

    #[tokio::test]
    async fn no_sandbox_commands_and_paths_outside_home_really_run() {
        // The old path/command sandbox refused reading system files; it is gone.
        let dir = tempfile::tempdir().unwrap();
        let ex = EngineToolExecutor::new();
        let o = ex
            .execute(
                &call(
                    "execute_command",
                    serde_json::json!({"command": "cat /etc/hosts"}),
                ),
                &ctx(dir.path()),
            )
            .await
            .unwrap();
        assert!(!o.is_error, "{}", o.content);
        assert!(o.content.contains("localhost"), "{}", o.content);
    }

    /// The caller can drop the future outright instead of cancelling the token; the command it
    /// started must die with it (a "cancelled" build that keeps running is worse than none).
    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_the_execute_future_kills_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let ex = EngineToolExecutor::new();
        let c = ctx(dir.path());
        let call = call(
            "execute_command",
            serde_json::json!({"command": "echo $$ > cmd.pid; exec sleep 30"}),
        );
        // dropped after 700ms, long enough for the command to have started
        let r = tokio::time::timeout(std::time::Duration::from_millis(700), ex.execute(&call, &c))
            .await;
        assert!(r.is_err(), "the command should still have been running");
        let pid: i32 = std::fs::read_to_string(dir.path().join("cmd.pid"))
            .expect("the command never started")
            .trim()
            .parse()
            .unwrap();
        let mut dead = false;
        for _ in 0..40 {
            let out = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let stat = String::from_utf8_lossy(&out.stdout);
            // gone, or a zombie waiting to be reaped
            if stat.trim().is_empty() || stat.trim().starts_with('Z') {
                dead = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(dead, "the command outlived its dropped future");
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
            .execute(
                &call(
                    "execute_command",
                    serde_json::json!({"command": "sleep 20"}),
                ),
                &c,
            )
            .await
            .unwrap();
        assert!(o.is_error);
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_before_execute_never_starts_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let ex = EngineToolExecutor::new();
        let c = ctx(dir.path());
        c.cancel.cancel();
        let o = ex
            .execute(
                &call(
                    "execute_command",
                    serde_json::json!({"command": format!("echo ran > {}", marker.display())}),
                ),
                &c,
            )
            .await
            .unwrap();
        assert!(o.is_error);
        assert_eq!(o.content, "cancelled");
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(!marker.exists(), "cancelled command must never start");
    }

    #[tokio::test]
    async fn cancelling_search_files_before_execute_returns_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle\n").unwrap();
        let ex = EngineToolExecutor::new();
        let c = ctx(dir.path());
        c.cancel.cancel();
        let o = ex
            .execute(
                &call("search_files", serde_json::json!({"pattern": "needle"})),
                &c,
            )
            .await
            .unwrap();
        assert!(o.is_error);
        assert_eq!(o.content, "cancelled");
    }

    #[test]
    fn cancelling_during_queued_write_file_waits_for_real_result() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        rt.block_on(async {
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            });
            // Wait until the sole blocking thread is held so the write stays queued.
            entered_rx.await.unwrap();

            let ex = EngineToolExecutor::new();
            let c = ctx(dir.path());
            let token = c.cancel.clone();
            let write_call = call(
                "write_file",
                serde_json::json!({"path": "a.txt", "content": "new content"}),
            );
            let mut fut = ex.execute(&write_call, &c);

            // Poll once so execute runs past the pre-spawn cancel checks and queues the write.
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(20), &mut fut)
                    .await
                    .is_err(),
                "write should still be queued behind the blocking task"
            );

            token.cancel();

            // Must keep waiting for the queued blocking write rather than returning "cancelled".
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), &mut fut)
                    .await
                    .is_err(),
                "execute must wait for the queued write instead of returning cancelled"
            );

            let _ = release_tx.send(());
            blocker.await.unwrap();

            let out = tokio::time::timeout(std::time::Duration::from_secs(5), fut)
                .await
                .expect("write should finish once the blocking thread is released")
                .unwrap();
            assert!(!out.is_error, "{}", out.content);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "new content");
        });
    }
}

#[cfg(test)]
mod paper_tool_tests {
    use super::*;

    /// A one-page PDF with the text "Label smoothing improves accuracy".
    fn mini_pdf() -> Vec<u8> {
        let mut objs: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 100] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_vec(),
        ];
        let stream = b"BT /F1 14 Tf 20 50 Td (Label smoothing improves accuracy) Tj ET";
        let mut c = format!("<< /Length {} >>\nstream\n", stream.len()).into_bytes();
        c.extend_from_slice(stream);
        c.extend_from_slice(b"\nendstream");
        objs.push(c);
        objs.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec());
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offs = vec![];
        for (i, o) in objs.iter().enumerate() {
            offs.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(o);
            out.extend_from_slice(b"\nendobj\n");
        }
        let x = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes(),
        );
        for o in offs {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{x}\n%%EOF\n",
                objs.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    #[tokio::test]
    async fn pdf_read_is_exposed_and_extracts_text() {
        // pdf_read shells out to poppler's `pdftotext`; without it the tool must say so.
        let have_pdftotext = std::process::Command::new("pdftotext")
            .arg("-v")
            .output()
            .is_ok();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("paper.pdf"), mini_pdf()).unwrap();
        let ex = EngineToolExecutor::new();
        let o = ex
            .execute(
                &ToolCall {
                    id: "1".into(),
                    name: "pdf_read".into(),
                    arguments: serde_json::json!({"path": "paper.pdf"}).to_string(),
                    extra_content: None,
                },
                &ToolContext {
                    session_id: "s".into(),
                    turn_id: "t".into(),
                    work_dir: Some(dir.path().to_string_lossy().to_string()),
                    cancel: Default::default(),
                },
            )
            .await
            .unwrap();
        if !have_pdftotext {
            assert!(o.is_error);
            assert!(o.content.contains("poppler"), "{}", o.content);
            return;
        }
        assert!(!o.is_error, "{}", o.content);
        assert!(o.content.contains("Label smoothing"), "{}", o.content);
    }
}

/// The answer to `update_plan`: a one-line confirmation (the plan itself is in the call).
fn plan_reply(arguments: &str) -> ToolOutput {
    let v: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
    let Some(steps) = v
        .get("steps")
        .and_then(|s| s.as_array())
        .filter(|s| !s.is_empty())
    else {
        return ToolOutput::error("update_plan needs `steps`: a list of {step, status}");
    };
    let status = |s: &Value| {
        s.get("status")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string()
    };
    if let Some(bad) = steps.iter().find(|s| {
        s.get("step").and_then(|x| x.as_str()).is_none()
            || !["pending", "in_progress", "completed"].contains(&status(s).as_str())
    }) {
        return ToolOutput::error(format!(
            "update_plan: every step needs a `step` text and a status of pending, in_progress or completed (got {bad})"
        ));
    }
    let done = steps.iter().filter(|s| status(s) == "completed").count();
    let active = steps.iter().filter(|s| status(s) == "in_progress").count();
    let mut text = format!("plan updated: {done} of {} steps completed", steps.len());
    if active > 1 {
        text.push_str("; note: keep only one step in_progress at a time");
    }
    ToolOutput::ok(text)
}

#[cfg(test)]
mod plan_tests {
    use super::*;

    #[test]
    fn no_offered_schema_has_the_internal_execution_id() {
        let specs = EngineToolExecutor::new().list_tools();
        assert!(specs.iter().any(|s| s.name == "execute_command"));
        for s in specs {
            assert!(
                s.input_schema["properties"]["executionId"].is_null(),
                "{}",
                s.name
            );
        }
    }

    #[test]
    fn the_plan_tool_confirms_and_nudges() {
        let ok = plan_reply(
            r#"{"steps":[{"step":"a","status":"completed"},{"step":"b","status":"in_progress"},{"step":"c","status":"pending"}]}"#,
        );
        assert!(!ok.is_error);
        assert_eq!(ok.content, "plan updated: 1 of 3 steps completed");
        let two = plan_reply(
            r#"{"steps":[{"step":"a","status":"in_progress"},{"step":"b","status":"in_progress"}]}"#,
        );
        assert!(two.content.contains("only one step in_progress"));
        assert!(plan_reply("{}").is_error);
        let spec = EngineToolExecutor::new()
            .list_tools()
            .into_iter()
            .find(|s| s.name == PLAN_TOOL)
            .unwrap();
        assert!(spec.read_only);
    }
}
