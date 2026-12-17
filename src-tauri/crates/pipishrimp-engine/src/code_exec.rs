//! Shell execution helpers shared by the bash tool and the desktop commands
//! (no Tauri dependency).
pub mod cwd;
pub mod process;
pub mod responses;

use self::cwd::resolve_command_cwd;
use self::process::command_exists;
use self::responses::{append_warning, build_execute_code_response, build_failed_command_response};
use crate::models::ExecuteCodeResponse;
use crate::models::ToolExecutionStatus;
use crate::tools::process_manager::{spawn_shell_process, wait_for_managed_process};
use crate::tools::shell_profile::{resolve_command_shell, WindowsShellProfile};
use crate::utils::AppResult;

pub fn execute_bash_for_tool(
    command: &str,
    cwd: Option<&str>,
    work_dir: Option<&str>,
    timeout_secs: Option<u64>,
    requested_execution_id: Option<&str>,
    windows_shell_profile: Option<WindowsShellProfile>,
    extra_env: Option<&[(String, String)]>,
) -> AppResult<ExecuteCodeResponse> {
    let resolved_cwd = resolve_command_cwd(cwd.map(str::to_string), work_dir)?;

    let shell_plan =
        resolve_command_shell(windows_shell_profile, Some(resolved_cwd.as_str()), command)?;
    if let Some(message) = shell_plan.blocking_message.as_deref() {
        return Ok(build_failed_command_response(
            message,
            shell_plan
                .display_cwd
                .as_deref()
                .or(Some(resolved_cwd.as_str())),
            requested_execution_id,
        ));
    }

    if !command_exists(&shell_plan.program) {
        return Ok(build_failed_command_response(
            &format!(
                "The selected shell '{}' is not available on this system.",
                shell_plan.program
            ),
            shell_plan
                .display_cwd
                .as_deref()
                .or(Some(resolved_cwd.as_str())),
            requested_execution_id,
        ));
    }

    let handle = spawn_shell_process(
        &shell_plan.program,
        &shell_plan.args,
        shell_plan.host_cwd.as_deref(),
        requested_execution_id,
        extra_env,
    )?;
    let execution_id = handle.execution_id.clone();
    let managed = wait_for_managed_process(handle, timeout_secs.unwrap_or(300))?;
    let output = managed.output;
    let timed_out = managed.status == ToolExecutionStatus::TimedOut;

    let mut stderr = output.stderr;
    if let Some(warning) = shell_plan.warning.as_deref() {
        append_warning(&mut stderr, warning);
    }
    if timed_out {
        append_warning(
            &mut stderr,
            &format!(
                "Command timed out after {} seconds and was stopped; any output shown is what it printed until then. If it needs longer, pass a larger timeoutSecs; otherwise run something narrower",
                timeout_secs.unwrap_or(300)
            ),
        );
    }
    if let Some(reason) = managed.memory_stopped.as_deref() {
        append_warning(&mut stderr, reason);
    }
    // A background process an earlier command left running was stopped for memory since: the
    // model hears about it with this result (each notice once).
    for notice in crate::tools::process_manager::take_memory_notices() {
        append_warning(&mut stderr, &notice);
    }

    Ok(build_execute_code_response(
        &output.stdout,
        &stderr,
        if timed_out || managed.status == ToolExecutionStatus::Cancelled {
            -1
        } else {
            output.status.code().unwrap_or(-1)
        },
        shell_plan
            .display_cwd
            .as_deref()
            .or(Some(resolved_cwd.as_str())),
        timed_out,
        execution_id.as_str(),
        managed.status,
    ))
}
