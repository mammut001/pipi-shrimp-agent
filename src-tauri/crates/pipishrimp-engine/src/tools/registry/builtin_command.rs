use std::sync::Arc;

use super::super::handler_output_from_execute_code;
use super::{ToolHandlerOutput, ToolMetadata, ToolRegistry};
use crate::code_exec::execute_bash_for_tool;
use crate::tools::shell_profile::WindowsShellProfile;
use crate::tools::ssh_bridge::{execute_ssh_exec, execute_ssh_read_file, execute_ssh_upload};

fn parse_timeout_secs(value: &serde_json::Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|n| n.is_finite() && *n > 0.0)
            .map(|n| n.ceil() as u64)
    })
}

pub(super) fn register_command_tools(registry: &mut ToolRegistry) {
    // --- execute_command ---
    registry.register(
        "execute_command",
        Arc::new(|args| {
            let command = args
                .get("command")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("Missing required parameter: command"))?;
            let cwd = args.get("cwd").and_then(|v| v.as_str());
            let work_dir = args.get("work_dir").and_then(|v| v.as_str());
            let timeout_secs = args
                .get("timeoutSecs")
                .and_then(parse_timeout_secs)
                .or_else(|| args.get("timeout").and_then(parse_timeout_secs));
            let execution_id = args
                .get("executionId")
                .and_then(|v| v.as_str())
                .or_else(|| args.get("execution_id").and_then(|v| v.as_str()));
            let windows_shell_profile = args
                .get("windowsShellProfile")
                .cloned()
                .map(serde_json::from_value::<WindowsShellProfile>)
                .transpose()
                .map_err(|e| anyhow::anyhow!("Invalid windowsShellProfile: {}", e))?;
            let result = execute_bash_for_tool(
                command,
                cwd,
                work_dir,
                timeout_secs,
                execution_id,
                windows_shell_profile,
                None,
            )
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            // Status comes from typed ExecuteCodeResponse — not JSON sniffing.
            handler_output_from_execute_code(result)
        }),
        ToolMetadata {
            name: "execute_command".to_string(),
            description: if cfg!(windows) {
                "Run a shell command in the work directory (PowerShell for Windows paths, WSL only for WSL/Linux workspaces; do not mix their installs or build artifacts). Returns stdout, stderr and the exit code."
            } else {
                "Run a shell command in the work directory. Returns stdout, stderr and the exit code. Long output is shortened automatically (start and end are kept), so run tests and builds without `| tail` or `| head`: a pipe hides the exit code of a failing command."
            }
            .to_string(),
            is_read_only: false,
            is_concurrency_safe: false,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Shell command"},
                    "cwd": {"type": "string", "description": "Optional directory inside the work directory"},
                    "timeoutSecs": {
                        "type": "number",
                        "description": "Kill the command after this many seconds (default 300); raise it for slow builds and test suites"
                    },
                    // Set by the runtime so a running command can be cancelled; the model never needs it.
                    "executionId": {"type": "string"}
                },
                "required": ["command"],
                "additionalProperties": false,
            }),
        },
    );

    registry.register(
        "ssh_exec",
        Arc::new(|args| execute_ssh_exec(&args)),
        ToolMetadata {
            name: "ssh_exec".to_string(),
            description: "Execute a command on a local or remote SSH target inside the bound remote work directory. Returns structured JSON with stdout, stderr, exit code, execution ID, and lifecycle status.".to_string(),
            is_read_only: false,
            is_concurrency_safe: false,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "mode": { "type": "string", "enum": ["local", "ssh"] },
                    "host": { "type": "string" },
                    "user": { "type": "string" },
                    "port": { "type": "number" },
                    "authMode": { "type": "string", "enum": ["agent", "password", "key"] },
                    "keyPath": { "type": "string" },
                    "password": { "type": "string" },
                    "remoteWorkDir": { "type": "string" },
                    "timeout": { "type": "number" },
                    "executionId": { "type": "string" }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        },
    );

    registry.register(
        "ssh_upload_file",
        Arc::new(|args| execute_ssh_upload(&args).map(ToolHandlerOutput::success)),
        ToolMetadata {
            name: "ssh_upload_file".to_string(),
            description: "Upload a local file or inline content to a local or remote SSH target within the bound remote work directory.".to_string(),
            is_read_only: false,
            is_concurrency_safe: false,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "localPath": { "type": "string" },
                    "content": { "type": "string" },
                    "remotePath": { "type": "string" },
                    "mode": { "type": "string", "enum": ["local", "ssh"] },
                    "host": { "type": "string" },
                    "user": { "type": "string" },
                    "port": { "type": "number" },
                    "authMode": { "type": "string", "enum": ["agent", "password", "key"] },
                    "keyPath": { "type": "string" },
                    "password": { "type": "string" },
                    "remoteWorkDir": { "type": "string" }
                },
                "required": ["remotePath"],
                "additionalProperties": false
            }),
        },
    );

    registry.register(
        "ssh_read_file",
        Arc::new(|args| execute_ssh_read_file(&args).map(ToolHandlerOutput::success)),
        ToolMetadata {
            name: "ssh_read_file".to_string(),
            description: "Read a file from a local or remote SSH target within the bound remote work directory.".to_string(),
            is_read_only: true,
            is_concurrency_safe: true,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "remotePath": { "type": "string" },
                    "mode": { "type": "string", "enum": ["local", "ssh"] },
                    "host": { "type": "string" },
                    "user": { "type": "string" },
                    "port": { "type": "number" },
                    "authMode": { "type": "string", "enum": ["agent", "password", "key"] },
                    "keyPath": { "type": "string" },
                    "password": { "type": "string" },
                    "remoteWorkDir": { "type": "string" },
                    "maxLines": { "type": "number" }
                },
                "required": ["remotePath"],
                "additionalProperties": false
            }),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolTerminalStatus;

    #[test]
    fn parse_timeout_secs_handles_integers_and_positive_floats() {
        assert_eq!(parse_timeout_secs(&serde_json::json!(600)), Some(600));
        assert_eq!(parse_timeout_secs(&serde_json::json!(600.0)), Some(600));
        assert_eq!(parse_timeout_secs(&serde_json::json!(1.5)), Some(2));
        assert_eq!(parse_timeout_secs(&serde_json::json!(0.2)), Some(1));
        assert_eq!(parse_timeout_secs(&serde_json::json!(0.0)), None);
        assert_eq!(parse_timeout_secs(&serde_json::json!(-5.0)), None);
        assert_eq!(parse_timeout_secs(&serde_json::json!("10")), None);
    }

    #[cfg(unix)]
    #[test]
    fn execute_command_honors_float_timeout_secs() {
        let mut registry = ToolRegistry::new();
        register_command_tools(&mut registry);
        let dir = std::env::temp_dir().join(format!("pipi-cmd-to-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let entry = registry.tools.get("execute_command").unwrap();
        let args = serde_json::json!({
            "command": "sleep 10",
            "timeoutSecs": 1.0,
        });
        assert!(entry
            .compiled_schema
            .as_ref()
            .unwrap()
            .validate(&args)
            .is_ok());
        let mut with_work_dir = args;
        with_work_dir.as_object_mut().unwrap().insert(
            "work_dir".to_string(),
            serde_json::Value::String(dir.to_string_lossy().to_string()),
        );
        let started = std::time::Instant::now();
        let out = (entry.handler)(with_work_dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out.status, ToolTerminalStatus::TimedOut, "{}", out.content);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "took {:?}",
            started.elapsed()
        );
    }
}
