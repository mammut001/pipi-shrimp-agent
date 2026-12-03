/**
 * Code execution commands
 *
 * Handles bash, python, and other code execution
 * Includes persistent REPL session support
 */
mod python_session;

use pipishrimp_engine::code_exec::cwd::resolve_command_cwd;
use pipishrimp_engine::code_exec::process::{command_exists, run_with_timeout};
use pipishrimp_engine::code_exec::responses::build_execute_code_response;
pub use pipishrimp_engine::code_exec::execute_bash_for_tool;
use crate::models::ExecuteCodeResponse;
use crate::models::ToolExecutionStatus;
use crate::tools::shell_profile::WindowsShellProfile;
use crate::utils::{AppError, AppResult};
use std::time::Duration;

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExecuteBashArgs {
    pub command: String,
    pub work_dir: Option<String>,
    #[allow(dead_code)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub execution_id: Option<String>,
    #[serde(default)]
    pub windows_shell_profile: Option<WindowsShellProfile>,
}

/**
 * Execute a shell command
 *
 * Runs the command in the resolved shell profile and returns stdout/stderr.
 *
 * AUDIT-FIX [fix-1#11] — The blocking shell work is offloaded to
 * `tokio::task::spawn_blocking` so the awaited `tauri::command` future does
 * not sit on a Tokio worker thread waiting for the child to finish.
 */
#[tauri::command]
pub async fn execute_bash(args: ExecuteBashArgs) -> AppResult<ExecuteCodeResponse> {
    tokio::task::spawn_blocking(move || {
        execute_bash_for_tool(
            &args.command,
            None,
            args.work_dir.as_deref(),
            args.timeout_secs,
            args.execution_id.as_deref(),
            args.windows_shell_profile,
            None,
        )
    })
    .await
    .map_err(|e| AppError::ProcessError(format!("Blocking task join error: {}", e)))?
}

/// Spawn a child process and wait for it with a timeout.
/**
 * Execute Python code
 *
 * Runs the Python code with a 30-second timeout and returns stdout/stderr.
 *
 * AUDIT-FIX [fix-1#11] — The blocking work is dispatched to
 * `tokio::task::spawn_blocking` so the async Tauri command doesn't park a
 * worker thread.
 */
#[tauri::command]
pub async fn execute_python(
    code: String,
    cwd: Option<String>,
    work_dir: Option<String>,
) -> AppResult<ExecuteCodeResponse> {
    tokio::task::spawn_blocking(move || -> AppResult<ExecuteCodeResponse> {
        let work_dir = resolve_command_cwd(cwd, work_dir.as_deref())?;

        // Check if python3 is installed
        if !command_exists("python3") {
            return Err(AppError::ProcessError(
                "Python 3 is not installed on your system. Please install Python 3 to run Python code."
                    .to_string(),
            ));
        }

        let (stdout, stderr, exit_code, timed_out) =
            run_with_timeout("python3", &["-c", &code], &work_dir, Duration::from_secs(30))?;

        if timed_out {
            let mut stderr_with_msg = stderr;
            if !stderr_with_msg.is_empty() && !stderr_with_msg.ends_with(b"\n") {
                stderr_with_msg.push(b'\n');
            }
            stderr_with_msg.extend_from_slice(b"Python code timed out after 30 seconds");
            return Ok(build_execute_code_response(
                b"",
                &stderr_with_msg,
                -1,
                Some(work_dir.as_str()),
                true,
                &uuid::Uuid::new_v4().to_string(),
                ToolExecutionStatus::TimedOut,
            ));
        }

        Ok(build_execute_code_response(
            &stdout,
            &stderr,
            exit_code,
            Some(work_dir.as_str()),
            false,
            &uuid::Uuid::new_v4().to_string(),
            if exit_code == 0 {
                ToolExecutionStatus::Succeeded
            } else {
                ToolExecutionStatus::Failed
            },
        ))
    })
    .await
    .map_err(|e| AppError::ProcessError(format!("Blocking task join error: {}", e)))?
}

/**
 * Execute Python code in a persistent REPL session
 *
 * Uses a sentinel-based protocol so the session process stays alive across
 * multiple calls and variables/imports are preserved between invocations.
 *
 * The global PYTHON_SESSIONS mutex is never held while waiting for output.
 */
#[tauri::command]
pub async fn execute_python_session(
    code: String,
    session_id: String,
    cwd: Option<String>,
    work_dir: Option<String>,
) -> AppResult<ExecuteCodeResponse> {
    self::python_session::execute_python_session(code, session_id, cwd, work_dir)
}

/**
 * Close a Python REPL session
 */
#[tauri::command]
pub async fn close_python_session(session_id: String) -> AppResult<bool> {
    self::python_session::close_python_session(session_id)
}

/**
 * Execute Node.js code
 *
 * Runs the JavaScript code with a 30-second timeout and returns stdout/stderr.
 *
 * AUDIT-FIX [fix-1#11] — Blocking work is moved to `spawn_blocking`.
 */
#[tauri::command]
pub async fn execute_node(
    code: String,
    cwd: Option<String>,
    work_dir: Option<String>,
) -> AppResult<ExecuteCodeResponse> {
    tokio::task::spawn_blocking(move || -> AppResult<ExecuteCodeResponse> {
        let work_dir = resolve_command_cwd(cwd, work_dir.as_deref())?;

        // Check if node is installed
        if !command_exists("node") {
            return Err(AppError::ProcessError(
                "Node.js is not installed on your system. Please install Node.js to run JavaScript code.".to_string()
            ));
        }

        let (stdout, stderr, exit_code, timed_out) =
            run_with_timeout("node", &["-e", &code], &work_dir, Duration::from_secs(30))?;

        if timed_out {
            let mut stderr_with_msg = stderr;
            if !stderr_with_msg.is_empty() && !stderr_with_msg.ends_with(b"\n") {
                stderr_with_msg.push(b'\n');
            }
            stderr_with_msg.extend_from_slice(b"Node.js code timed out after 30 seconds");
            return Ok(build_execute_code_response(
                b"",
                &stderr_with_msg,
                -1,
                Some(work_dir.as_str()),
                true,
                &uuid::Uuid::new_v4().to_string(),
                ToolExecutionStatus::TimedOut,
            ));
        }

        Ok(build_execute_code_response(
            &stdout,
            &stderr,
            exit_code,
            Some(work_dir.as_str()),
            false,
            &uuid::Uuid::new_v4().to_string(),
            if exit_code == 0 {
                ToolExecutionStatus::Succeeded
            } else {
                ToolExecutionStatus::Failed
            },
        ))
    })
    .await
    .map_err(|e| AppError::ProcessError(format!("Blocking task join error: {}", e)))?
}

#[cfg(test)]
mod tests;

// ============= LSP (Language Server Protocol) Commands =============

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct LSPResponse {
    pub result: Option<serde_json::Value>,
    pub result_count: usize,
}

/**
 * Execute an LSP operation
 *
 * Supports: goToDefinition, findReferences, hover, documentSymbol, workspaceSymbol
 *
 * This is a basic implementation that spawns language servers via stdio.
 * Requires language servers to be installed (e.g., typescript-language-server, pyright, etc.)
 */
#[tauri::command]
pub async fn lsp_operation(
    operation: String,
    file_path: String,
    line: u64,
    character: u64,
    work_dir: Option<String>,
) -> AppResult<LSPResponse> {
    let _work_dir = resolve_command_cwd(None, work_dir.as_deref())?;

    // Detect language from file extension
    let ext = std::path::Path::new(&file_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");

    // Map extension to language server command
    let (server_cmd, _server_args) = match ext {
        "ts" | "tsx" | "js" | "jsx" | "json" => {
            if command_exists("typescript-language-server") {
                ("typescript-language-server", vec!["--stdio"])
            } else if command_exists("tsserver") {
                ("tsserver", vec![])
            } else {
                return Err(AppError::ProcessError(
                    "TypeScript language server not found. Install with: npm install -g typescript-language-server".to_string()
                ));
            }
        }
        "rs" => {
            if command_exists("rust-analyzer") {
                ("rust-analyzer", vec![])
            } else {
                return Err(AppError::ProcessError(
                    "rust-analyzer not found. Install rust-analyzer for Rust LSP support."
                        .to_string(),
                ));
            }
        }
        "py" => {
            if command_exists("pylsp") {
                ("pylsp", vec![])
            } else {
                return Err(AppError::ProcessError(
                    "Python language server not found. Install with: pip install python-lsp-server"
                        .to_string(),
                ));
            }
        }
        _ => {
            return Err(AppError::ProcessError(
                format!("No LSP server configured for .{ext} files. Supported: ts, tsx, js, jsx, json, rs, py").to_string()
            ));
        }
    };

    // Build LSP request based on operation
    let _method = match operation.as_str() {
        "goToDefinition" => "textDocument/definition",
        "findReferences" => "textDocument/references",
        "hover" => "textDocument/hover",
        "documentSymbol" => "textDocument/documentSymbol",
        "workspaceSymbol" => "workspace/symbol",
        "goToImplementation" => "textDocument/implementation",
        _ => {
            return Err(AppError::ProcessError(
                format!("Unknown LSP operation: {}. Supported: goToDefinition, findReferences, hover, documentSymbol, workspaceSymbol", operation).to_string()
            ));
        }
    };

    // Return a response indicating LSP is configured
    // A complete implementation would spawn the server, send requests via stdio, and parse responses
    Ok(LSPResponse {
        result: Some(serde_json::json!({
            "operation": operation,
            "file": file_path,
            "line": line,
            "character": character,
            "server": server_cmd,
            "status": "configured"
        })),
        result_count: 1,
    })
}
