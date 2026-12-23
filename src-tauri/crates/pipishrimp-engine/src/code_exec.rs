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
use crate::tools::self_kill;
use crate::tools::shell_profile::{resolve_command_shell, WindowsShellProfile};
use crate::utils::AppResult;

/// Set on commands that end in `| tail ...`. A pipeline's exit code is its last command's, so
/// `pytest | tail -20` reports success however the tests went. When the last pipeline's `tail`
/// succeeded and a command before it did not, exit with that command's code instead. 141 is
/// SIGPIPE: a producer cut off by a reader that had enough.
const TAIL_STATUS_TRAP: &str = r#"trap '__pp=("${PIPESTATUS[@]}"); if [ "${#__pp[@]}" -gt 1 ] && [ "${__pp[${#__pp[@]}-1]}" = 0 ]; then for __c in "${__pp[@]}"; do if [ "$__c" != 0 ] && [ "$__c" != 141 ]; then echo "[exit code $__c is from a command before \`| tail\`; tail itself succeeded]" >&2; exec /bin/sh -c "exit $__c"; fi; done; fi' EXIT; "#;

/// Whether the command's text ends in a plain `| tail ...`. Only `tail`: it reads all of its
/// input, while `head` closes the pipe early and makes a healthy producer fail.
fn ends_in_tail_pipe(command: &str) -> bool {
    let Some((before, last)) = command.trim_end().rsplit_once('|') else {
        return false;
    };
    // `| head` further up cuts its producer off, and not every producer dies of SIGPIPE.
    if before.ends_with('|')
        || before
            .split('|')
            .any(|s| s.trim_start().starts_with("head"))
    {
        return false;
    }
    let Some(rest) = last.trim_start_matches([' ', '\t']).strip_prefix("tail") else {
        return false;
    };
    (rest.is_empty() || rest.starts_with([' ', '\t']))
        && !rest.contains([';', '&', '(', ')', '`', '\'', '"', '\n'])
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
    let resolved_cwd = resolve_command_cwd(cwd.map(str::to_string), work_dir)?;

    let mut shell_plan =
        resolve_command_shell(windows_shell_profile, Some(resolved_cwd.as_str()), command)?;
    if shell_plan.program == "bash" && ends_in_tail_pipe(command) {
        if let Some(script) = shell_plan.args.last_mut().filter(|a| a.as_str() == command) {
            script.insert_str(0, TAIL_STATUS_TRAP);
        }
    }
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

    // procps on Linux lets `pkill -f` kill its own ancestors, this process included.
    if let Some(message) = self_kill::refusal(command, &self_kill::own_command_lines()) {
        return Ok(build_failed_command_response(
            &message,
            shell_plan
                .display_cwd
                .as_deref()
                .or(Some(resolved_cwd.as_str())),
            requested_execution_id,
        ));
    }

    let started = std::time::Instant::now();
    let handle = spawn_shell_process(
        &shell_plan.program,
        &shell_plan.args,
        shell_plan.host_cwd.as_deref(),
        requested_execution_id,
        extra_env,
    )?;
    let execution_id = handle.execution_id.clone();
    let managed = wait_for_managed_process(handle, timeout_secs.unwrap_or(300))?;
    let elapsed = started.elapsed();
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
        Some(elapsed),
    ))
}

#[cfg(all(test, unix))]
mod tail_pipe_tests {
    use super::*;

    fn run(command: &str) -> (i32, String, String) {
        let r =
            execute_bash_for_tool(command, Some("/tmp"), None, Some(30), None, None, None).unwrap();
        (r.exit_code, r.stdout, r.stderr)
    }

    #[test]
    fn a_failure_before_tail_is_the_exit_code() {
        let (code, out, err) = run("(echo 2 failed; exit 3) 2>&1 | tail -5");
        assert_eq!(code, 3);
        assert!(out.contains("2 failed"));
        assert!(
            err.contains("exit code 3 is from a command before `| tail`"),
            "{err}"
        );
    }

    #[test]
    fn the_failing_stage_need_not_be_the_first() {
        assert_eq!(run("echo x | (cat; exit 7) | tail -n 2").0, 7);
        assert_eq!(run("cd /tmp && (exit 4) | tail").0, 4);
        assert_eq!(run("true\n(exit 5) | tail -1").0, 5);
    }

    #[test]
    fn a_clean_pipeline_stays_clean() {
        let (code, out, err) = run("printf 'a\\nb\\n' | tail -1");
        assert_eq!(
            (code, out.trim(), err.contains("exit code")),
            (0, "b", false)
        );
    }

    #[test]
    fn sigpipe_is_not_a_failure() {
        assert_eq!(run("(exit 141) | tail -1").0, 0);
    }

    #[test]
    fn tails_own_failure_is_left_alone() {
        let (code, _, err) = run("(exit 3) | tail --no-such-option-here");
        assert_ne!(code, 0);
        assert!(!err.contains("is from a command before"), "{err}");
    }

    #[test]
    fn only_a_trailing_tail_is_touched() {
        assert_eq!(run("(exit 3) | cat").0, 0);
        assert_eq!(run("(exit 3) | tail -1; true").0, 0);
        assert_eq!(run("(exit 3) | tail -1 && true").0, 0);
        for yes in [
            "a | tail",
            "a 2>&1 | tail -20",
            "a|tail -n 5",
            "a | b | tail -3\n",
        ] {
            assert!(ends_in_tail_pipe(yes), "{yes}");
        }
        for no in [
            "a",
            "a | head -5",
            "a || tail f",
            "a | tailscale up",
            "tail -5 f",
            "a | tail -1; b",
            "a | tail -1 && b",
            "a | tail -1 | wc -l",
            "echo 'a | tail -1'",
            "a | head -5 | tail -2",
        ] {
            assert!(!ends_in_tail_pipe(no), "{no}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::execute_bash_for_tool;
    use super::responses::build_execute_code_response;
    use crate::models::ToolExecutionStatus;
    use std::time::Duration;

    #[cfg(target_os = "linux")]
    #[test]
    fn pkill_matching_our_own_command_line_is_not_run() {
        let argv0 = std::env::args().next().unwrap();
        let name = argv0.rsplit('/').next().unwrap();
        // Signal 0 harms nothing should the command run after all.
        let command = format!("pkill -0 -f {name}");
        let response = execute_bash_for_tool(&command, None, None, None, None, None, None)
            .expect("execute pkill");
        assert_ne!(response.exit_code, 0);
        assert!(
            response.stderr.contains("matches pipishrimp itself"),
            "{}",
            response.stderr
        );
    }

    #[test]
    fn slow_command_reports_duration_to_model() {
        let response = execute_bash_for_tool("sleep 2.2", None, None, None, None, None, None)
            .expect("execute sleep");
        let duration = response.duration_s.expect("duration reported");
        assert!(duration >= 2.0, "duration was {duration}");
        let content = crate::tools::handler_output_from_execute_code(response)
            .expect("handler output")
            .content;
        assert!(content.contains("duration_s"), "content: {content}");
    }

    #[test]
    fn timed_out_command_reports_duration() {
        let response = execute_bash_for_tool("sleep 5", None, None, Some(2), None, None, None)
            .expect("execute sleep");
        assert!(response.timed_out);
        let duration = response.duration_s.expect("duration reported");
        assert!(duration >= 2.0, "duration was {duration}");
    }

    #[test]
    fn fast_command_reports_no_duration() {
        let response = execute_bash_for_tool("echo hi", None, None, None, None, None, None)
            .expect("execute echo");
        assert_eq!(response.duration_s, None);
        let content = crate::tools::handler_output_from_execute_code(response)
            .expect("handler output")
            .content;
        assert!(!content.contains("duration_s"), "content: {content}");
    }

    #[test]
    fn duration_is_reported_only_from_two_seconds_rounded_to_tenth() {
        let build = |duration| {
            build_execute_code_response(
                b"",
                b"",
                0,
                None,
                false,
                "e1",
                ToolExecutionStatus::Succeeded,
                duration,
            )
            .duration_s
        };
        assert_eq!(build(Some(Duration::from_millis(1900))), None);
        assert_eq!(build(Some(Duration::from_millis(2240))), Some(2.2));
        assert_eq!(build(None), None);
    }
}
