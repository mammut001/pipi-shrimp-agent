//! Shell execution helpers shared by the bash tool and the desktop commands
//! (no Tauri dependency).
pub mod cwd;
pub mod process;
pub mod responses;

use self::cwd::resolve_command_cwd;
use self::process::command_exists;
use self::responses::{append_warning, build_execute_code_response, build_failed_command_response};
use crate::models::ToolExecutionStatus;
use crate::models::ExecuteCodeResponse;
use crate::tools::process_manager::{spawn_shell_process, wait_for_managed_process};
use crate::tools::shell_profile::{resolve_command_shell, WindowsShellProfile};
use crate::utils::{AppError, AppResult};

/// Block known-destructive bash command patterns.
/// This is a defence-in-depth measure — the AI system prompt also restricts these,
/// but we enforce it at the code level too.
pub fn check_command_safety(command: &str) -> AppResult<()> {
    crate::path_security::validate_command(command)
        .map_err(|e| AppError::ProcessError(e.message.clone()))?;

    // Normalize whitespace for pattern matching (collapse runs of spaces/tabs)
    let normalized: String = command.split_whitespace().collect::<Vec<_>>().join(" ");

    // AUDIT-FIX [fix-1#13] — Pre-compile the second-pass safety patterns via
    // `once_cell::Lazy` so they aren't rebuilt on every call. `expect` here is
    // safe because patterns are literal string constants.
    use once_cell::sync::Lazy;

    struct SafetyRule {
        re: regex::Regex,
        description: &'static str,
    }

    static SAFETY_RULES: Lazy<Vec<SafetyRule>> = Lazy::new(|| {
        let raw: &[(&str, &str)] = &[
            (
                r"(?i)\brm\s+(-rf?)\s+/\s*$",
                "Attempting to delete root filesystem",
            ),
            (
                r"(?i)\brm\s+(-rf?)\s+~\s*$",
                "Attempting to delete home directory",
            ),
            (r"(?i)\bmkfs\b", "Filesystem creation command"),
            (r"(?i)\bdd\s+if=\S+\s+of=/dev", "Writing to block device"),
            (r":\(\)\s*:\s*\|\s*:\s*&", "Fork bomb"),
            (
                r"(?i)\bchmod\s+(-R\s+)?777\s+/\s*$",
                "Making root filesystem world-writable",
            ),
            (
                r"(?i)\bchmod\s+(-R\s+)?777\s+~\s*$",
                "Making home directory world-writable",
            ),
            (
                r"(?i)\bchown\s+(-R\s+)?\S+:\S+\s+/\s*$",
                "Changing root ownership",
            ),
            (r"(?i)\bshutdown\b", "System shutdown command"),
            (r"(?i)\breboot\b", "System reboot command"),
            (r"(?i)\bhalt\b", "System halt command"),
            (r"(?i)\bpoweroff\b", "System poweroff command"),
        ];
        raw.iter()
            .map(|(pat, desc)| SafetyRule {
                re: regex::Regex::new(pat).expect("safety regex must compile"),
                description: desc,
            })
            .collect()
    });

    for rule in SAFETY_RULES.iter() {
        if rule.re.is_match(&normalized) {
            return Err(AppError::ProcessError(format!(
                "Command blocked for safety: {}",
                rule.description
            )));
        }
    }
    Ok(())
}

pub fn execute_bash_for_tool(
    command: &str,
    cwd: Option<&str>,
    work_dir: Option<&str>,
    timeout_secs: Option<u64>,
    requested_execution_id: Option<&str>,
    windows_shell_profile: Option<WindowsShellProfile>,
    extra_env: Option<&[(String, String)]>,
) -> AppResult<ExecuteCodeResponse> {
    // AUDIT-FIX [fix-1#12] — `check_command_safety` already calls
    // `path_security::validate_command` and then layers a second pass. We
    // now call them explicitly instead of via a single wrapper to make the
    // ordering and intent obvious, and so the dangerous-pattern list is
    // checked exactly once. Run safety checks before cwd resolution so a
    // dangerous command is rejected even when the working directory is invalid.
    check_command_safety(command)?;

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
                "Command timed out after {} seconds",
                timeout_secs.unwrap_or(300)
            ),
        );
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
