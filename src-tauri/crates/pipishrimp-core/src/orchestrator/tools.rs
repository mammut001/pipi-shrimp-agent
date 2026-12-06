//! [`OrchestratorToolExecutor`]: composes the inner executor with the
//! orchestrator tools and enforces, for worker sessions, the role allowlist and
//! the write-lock registry. Composition mirrors `ClientCapabilityToolExecutor`.
//!
//! The orchestrator tools only exist on turns where orchestrator mode is on
//! (`list_tools_for`), never in worker sessions, and `execute` refuses them
//! everywhere else too (a hallucinated call fails; it is not forwarded).

use super::locks::{canonical_path, path_arg, WRITE_TOOLS};
use super::prompts::{
    parse_role, result_block, role_allowlist, role_name, status_name, ORCHESTRATOR_TOOLS,
    TOOL_CANCEL, TOOL_SPAWN, TOOL_STATUS, TOOL_WAIT,
};
use super::{Orchestrator, SpawnArgs};
use crate::traits::{ToolContext, ToolExecutor, ToolOutput, ToolSpec};
use async_trait::async_trait;
use pipishrimp_protocol::{RiskLevel, ToolCall};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

pub const MAX_TASK_CHARS: usize = 20_000;
pub const MAX_CONTEXT_FILES: usize = 20;
pub const DEFAULT_WAIT_SECS: u64 = 300;
pub const MAX_WAIT_SECS: u64 = 3600;

pub fn is_orchestrator_tool(name: &str) -> bool {
    ORCHESTRATOR_TOOLS.contains(&name)
}

pub struct OrchestratorToolExecutor {
    inner: Arc<dyn ToolExecutor>,
    hub: Arc<Orchestrator>,
}

impl OrchestratorToolExecutor {
    pub(crate) fn new(inner: Arc<dyn ToolExecutor>, hub: Arc<Orchestrator>) -> Self {
        Self { inner, hub }
    }
}

/// Tool specs shown to the orchestrator model. They are read-only/low-risk for
/// the permission gate: they touch nothing themselves, the workers' own tool
/// calls are gated by the permission mode inherited from the spawning turn.
pub fn orchestrator_specs() -> Vec<ToolSpec> {
    let mk = |name: &str, description: &str, schema: Value| ToolSpec {
        name: name.into(),
        description: description.into(),
        input_schema: schema,
        read_only: true,
        risk: RiskLevel::Low,
        grant_group: None,
        deferred: None,
    };
    vec![
        mk(
            TOOL_SPAWN,
            "Start a worker agent on a cheaper model, in the background and in parallel. Returns {agentId} IMMEDIATELY; the worker's short summary is delivered to you automatically when it finishes (do not poll). \
Use this to save cost: delegate reading/searching/surveying code to role 'explore' (read-only), edits to role 'code' (give concurrent code workers DISJOINT files; writes to a path another running worker wrote fail), and running tests/builds to role 'review'. 'general' = all tools. \
The worker starts with an EMPTY context and cannot see this conversation: make `task` fully self-contained (goal, exact file paths, constraints, what to report). Spawn independent workers together so they run in parallel. Workers cannot spawn other workers.",
            json!({
                "type": "object",
                "properties": {
                    "role": {"type": "string", "enum": ["explore", "code", "review", "general"],
                             "description": "explore = read-only search; code = may edit files; review = read-only + run commands (tests); general = all tools."},
                    "task": {"type": "string", "description": "Self-contained instructions for the worker, including what its final report must contain."},
                    "context": {"type": "array", "items": {"type": "string"},
                                "description": "Optional file paths the worker should read first."},
                    "profile": {"type": "string", "description": "Optional name of a user-defined worker profile (see your instructions); it sets the role, so omit 'role' then."},
                    "model": {"type": "string", "description": "Optional model override; normally omit (the configured cheap worker model is used)."}
                },
                "required": ["task"]
            }),
        ),
        mk(
            TOOL_WAIT,
            "Block until the given workers (default: all unfinished ones) finish, then return their summaries. Only use this when you cannot make progress without the results: finished workers are delivered to you automatically anyway, and ending your turn lets them run while you stay responsive. Cancellable; returns early on timeout with the still-running ids.",
            json!({
                "type": "object",
                "properties": {
                    "agentIds": {"type": "array", "items": {"type": "string"}, "description": "Workers to wait for; omit for all."},
                    "timeoutSecs": {"type": "integer", "minimum": 1, "maximum": MAX_WAIT_SECS, "description": "Default 300."}
                }
            }),
        ),
        mk(
            TOOL_STATUS,
            "Snapshot of your workers (status, model, elapsed, tokens, cost, latest activity). Not a way to wait: results arrive on their own.",
            json!({"type": "object", "properties": {"agentId": {"type": "string"}}}),
        ),
        mk(
            TOOL_CANCEL,
            "Cancel a running or queued worker (e.g. it is no longer needed or going the wrong way).",
            json!({"type": "object", "properties": {"agentId": {"type": "string"}}, "required": ["agentId"]}),
        ),
    ]
}

fn parse_args(call: &ToolCall) -> Result<Value, String> {
    if call.arguments.trim().is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_str::<Value>(&call.arguments) {
        Ok(v @ Value::Object(_)) => Ok(v),
        Ok(_) => Err(format!(
            "Arguments for tool '{}' must be a JSON object",
            call.name
        )),
        Err(e) => Err(format!(
            "Invalid JSON arguments for tool '{}': {e}",
            call.name
        )),
    }
}

fn str_list(v: Option<&Value>) -> Result<Vec<String>, String> {
    match v {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| {
                x.as_str()
                    .map(|s| s.to_string())
                    .ok_or_else(|| "expected an array of strings".to_string())
            })
            .collect(),
        Some(_) => Err("expected an array of strings".into()),
    }
}

#[async_trait]
impl ToolExecutor for OrchestratorToolExecutor {
    fn list_tools(&self) -> Vec<ToolSpec> {
        self.inner.list_tools()
    }

    fn list_tools_for(&self, session_id: &str) -> Vec<ToolSpec> {
        let mut tools = self.inner.list_tools_for(session_id);
        if self.hub.is_enabled(session_id) {
            tools.extend(orchestrator_specs());
        }
        tools
    }

    fn attach_client(&self, link: Option<Arc<crate::capability::ClientLink>>) {
        self.inner.attach_client(link);
    }

    fn bind_runtime(&self, runtime: crate::runtime::WeakRuntime) {
        self.inner.bind_runtime(runtime);
    }

    fn provider_registry(&self) -> Option<Arc<crate::capability::ProviderRegistry>> {
        self.inner.provider_registry()
    }

    fn take_notices(&self) -> Vec<String> {
        self.inner.take_notices()
    }

    fn starting(&self) -> Vec<String> {
        self.inner.starting()
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
        if is_orchestrator_tool(&call.name) {
            return Ok(self.orchestrator_call(call, ctx).await);
        }
        if let Some(w) = self.hub.worker_for_session(&ctx.session_id) {
            if let Some(allowed) = role_allowlist(w.role) {
                if !allowed.iter().any(|n| n == &call.name) {
                    return Ok(ToolOutput::error(format!(
                        "Tool '{}' is not available to {} workers (allowed: {}).",
                        call.name,
                        role_name(w.role),
                        allowed.join(", ")
                    )));
                }
            }
            if WRITE_TOOLS.contains(&call.name.as_str()) {
                if let (Some(raw), Some(locks)) =
                    (path_arg(&call.arguments), self.hub.locks_for(&w.parent))
                {
                    let path = canonical_path(&raw, ctx.work_dir.as_deref());
                    if let Err(holder) = locks.try_lock(&path, &w.id) {
                        return Ok(ToolOutput::error(format!(
                            "Write refused: '{}' is locked by agent {holder} (another worker is editing it). Retry later or pick another file; do not work around the lock.",
                            path.display()
                        )));
                    }
                }
            }
        }
        self.inner.execute(call, ctx).await
    }
}

impl OrchestratorToolExecutor {
    async fn orchestrator_call(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutput {
        if self.hub.is_worker(&ctx.session_id) {
            return ToolOutput::error(format!(
                "Tool '{}' is not available: workers cannot spawn or manage agents.",
                call.name
            ));
        }
        if !self.hub.is_enabled(&ctx.session_id) {
            return ToolOutput::error(format!(
                "Tool '{}' is not available: orchestrator mode is off for this turn.",
                call.name
            ));
        }
        let args = match parse_args(call) {
            Ok(a) => a,
            Err(e) => return ToolOutput::error(e),
        };
        let sid = ctx.session_id.as_str();
        match call.name.as_str() {
            TOOL_SPAWN => {
                let role =
                    match args.get("role") {
                        None | Some(Value::Null) => None,
                        Some(v) => match v.as_str().and_then(parse_role) {
                            Some(r) => Some(r),
                            None => return ToolOutput::error(
                                "spawn_agent: 'role' must be one of explore, code, review, general",
                            ),
                        },
                    };
                let profile = match args.get("profile") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(p)) if !p.trim().is_empty() => Some(p.trim().to_string()),
                    Some(_) => {
                        return ToolOutput::error(
                            "spawn_agent: 'profile' must be a non-empty string",
                        )
                    }
                };
                if role.is_none() && profile.is_none() {
                    return ToolOutput::error(
                        "spawn_agent: 'role' must be one of explore, code, review, general (or pass 'profile')",
                    );
                }
                let task = args
                    .get("task")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if task.is_empty() {
                    return ToolOutput::error(
                        "spawn_agent: 'task' is required and must be non-empty",
                    );
                }
                if task.chars().count() > MAX_TASK_CHARS {
                    return ToolOutput::error(format!(
                        "spawn_agent: 'task' is too long (max {MAX_TASK_CHARS} characters)"
                    ));
                }
                let context = match str_list(args.get("context")) {
                    Ok(c) if c.len() <= MAX_CONTEXT_FILES => c,
                    Ok(_) => {
                        return ToolOutput::error(format!(
                            "spawn_agent: at most {MAX_CONTEXT_FILES} context paths"
                        ))
                    }
                    Err(e) => return ToolOutput::error(format!("spawn_agent: context: {e}")),
                };
                let model = args
                    .get("model")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                match self
                    .hub
                    .spawn(sid, &ctx.turn_id, ctx.work_dir.clone(), &ctx.cancel, SpawnArgs { role, profile, task, context, model })
                    .await
                {
                    Ok((id, queued)) => ToolOutput::ok(
                        json!({
                            "agentId": id,
                            "status": if queued { "queued" } else { "running" },
                            "note": "Running in the background. Its summary will be delivered to you automatically when it finishes; do not poll."
                        })
                        .to_string(),
                    ),
                    Err(e) => ToolOutput::error(e),
                }
            }
            TOOL_WAIT => {
                let ids = match args.get("agentIds") {
                    None | Some(Value::Null) => None,
                    other => match str_list(other) {
                        Ok(v) if v.is_empty() => None,
                        Ok(v) => Some(v),
                        Err(e) => return ToolOutput::error(format!("wait_agents: agentIds: {e}")),
                    },
                };
                let secs = args
                    .get("timeoutSecs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(DEFAULT_WAIT_SECS)
                    .clamp(1, MAX_WAIT_SECS);
                match self
                    .hub
                    .wait(sid, ids, Duration::from_secs(secs), &ctx.cancel)
                    .await
                {
                    Err(e) => ToolOutput::error(format!("wait_agents: {e}")),
                    Ok(o) => {
                        let mut out = String::new();
                        if o.finished.is_empty() && o.still_running.is_empty() {
                            out.push_str("No agents to wait for.");
                        }
                        if !o.finished.is_empty() {
                            out.push_str(super::prompts::RESULTS_PREAMBLE);
                            out.push_str("\n\n");
                            for (id, role, status, summary) in &o.finished {
                                out.push_str(&result_block(id, *role, *status, summary));
                                out.push_str("\n\n");
                            }
                        }
                        if !o.still_running.is_empty() {
                            let why = if o.cancelled {
                                "wait cancelled"
                            } else if o.timed_out {
                                "timed out"
                            } else {
                                "not finished"
                            };
                            out.push_str(&format!(
                                "Still running ({why}): {}. Their results will be delivered automatically.",
                                o.still_running.join(", ")
                            ));
                        }
                        ToolOutput::ok(out.trim().to_string())
                    }
                }
            }
            TOOL_STATUS => {
                let all = self.hub.list(sid);
                let list: Vec<_> = match args.get("agentId").and_then(|v| v.as_str()) {
                    Some(id) => all.into_iter().filter(|a| a.agent_id == id).collect(),
                    None => all,
                };
                if list.is_empty() {
                    return ToolOutput::error("agent_status: no such agent");
                }
                // Summaries are untrusted: they travel inside JSON string values here.
                let v: Vec<Value> = list
                    .iter()
                    .map(|a| {
                        let mut j = serde_json::to_value(a).unwrap_or_default();
                        j["status"] = json!(status_name(a.status));
                        j
                    })
                    .collect();
                ToolOutput::ok(serde_json::to_string(&v).unwrap_or_default())
            }
            TOOL_CANCEL => {
                let Some(id) = args.get("agentId").and_then(|v| v.as_str()) else {
                    return ToolOutput::error("cancel_agent: 'agentId' is required");
                };
                if self.hub.summary_of(sid, id).is_none() {
                    return ToolOutput::error(format!("cancel_agent: unknown agent '{id}'"));
                }
                let cancelled = self.hub.cancel_agent(id, Some(sid));
                ToolOutput::ok(json!({"cancelled": cancelled}).to_string())
            }
            _ => ToolOutput::error("unknown orchestrator tool"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Compile-time: a default wait longer than the cap would be silently clamped.
    const _: () = assert!(DEFAULT_WAIT_SECS <= MAX_WAIT_SECS);

    fn call(name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: "c1".into(),
            name: name.into(),
            arguments: args.into(),
        }
    }

    #[test]
    fn exactly_the_four_orchestrator_tools_are_recognised() {
        for t in [TOOL_SPAWN, TOOL_WAIT, TOOL_STATUS, TOOL_CANCEL] {
            assert!(is_orchestrator_tool(t), "{t}");
        }
        for t in ["execute_command", "read_file", "spawn", ""] {
            assert!(!is_orchestrator_tool(t), "{t:?}");
        }
    }

    #[test]
    fn specs_cover_every_tool_and_stay_read_only_low_risk() {
        // The permission gate relies on this: the orchestrator tools touch nothing themselves,
        // the workers' own calls are what get gated.
        let specs = orchestrator_specs();
        let mut names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        names.sort();
        let mut want = vec![TOOL_SPAWN, TOOL_WAIT, TOOL_STATUS, TOOL_CANCEL];
        want.sort();
        assert_eq!(names, want);
        for s in &specs {
            assert!(s.read_only && s.risk == RiskLevel::Low, "{}", s.name);
            assert_eq!(s.input_schema["type"], "object", "{}", s.name);
        }
    }

    #[test]
    fn spawn_requires_role_and_task_and_limits_roles() {
        let spawn = orchestrator_specs()
            .into_iter()
            .find(|s| s.name == TOOL_SPAWN)
            .unwrap();
        assert_eq!(spawn.input_schema["required"], json!(["task"]));
        assert!(spawn.input_schema["properties"]["profile"].is_object());
        assert_eq!(
            spawn.input_schema["properties"]["role"]["enum"],
            json!(["explore", "code", "review", "general"])
        );
        let wait = orchestrator_specs()
            .into_iter()
            .find(|s| s.name == TOOL_WAIT)
            .unwrap();
        assert_eq!(
            wait.input_schema["properties"]["timeoutSecs"]["maximum"],
            MAX_WAIT_SECS
        );
    }

    #[test]
    fn parse_args_accepts_objects_and_empty_and_rejects_the_rest() {
        assert_eq!(parse_args(&call("t", "")).unwrap(), json!({}));
        assert_eq!(parse_args(&call("t", "  \n")).unwrap(), json!({}));
        assert_eq!(
            parse_args(&call("t", r#"{"a":1}"#)).unwrap(),
            json!({"a": 1})
        );
        let e = parse_args(&call("spawn_agent", "[1,2]")).unwrap_err();
        assert_eq!(e, "Arguments for tool 'spawn_agent' must be a JSON object");
        let e = parse_args(&call("spawn_agent", "{oops")).unwrap_err();
        assert!(
            e.starts_with("Invalid JSON arguments for tool 'spawn_agent'"),
            "{e}"
        );
    }

    #[test]
    fn str_list_is_strict_about_element_types() {
        assert_eq!(str_list(None).unwrap(), Vec::<String>::new());
        assert_eq!(str_list(Some(&Value::Null)).unwrap(), Vec::<String>::new());
        assert_eq!(
            str_list(Some(&json!(["a.rs", "b.rs"]))).unwrap(),
            ["a.rs", "b.rs"]
        );
        for bad in [
            json!("a.rs"),
            json!([1]),
            json!(["a", null]),
            json!({"a": 1}),
        ] {
            assert_eq!(
                str_list(Some(&bad)).unwrap_err(),
                "expected an array of strings",
                "{bad}"
            );
        }
    }
}
