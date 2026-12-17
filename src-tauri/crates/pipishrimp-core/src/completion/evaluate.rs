use super::acceptance::{
    format_acceptance_output_for_repair, AcceptanceCommandResult, AcceptanceRunStatus,
};
use super::contract::CompletionContract;
use super::delivery::{parse_delivery_report, DELIVERY_EXAMPLE};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionFailureReason {
    EmptyOutput,
    DeliveryInvalid,
    AcceptanceFailed,
    AcceptanceBlocked,
    StalledTools,
    NoFileProgress,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompletionEvaluation {
    pub pass: bool,
    pub reasons: Vec<String>,
    pub failure_kinds: Vec<CompletionFailureReason>,
    pub detail: String,
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    format!(
        "{}\n... [truncated]",
        text.chars().take(max_chars).collect::<String>()
    )
}

pub fn evaluate_completion(
    contract: &CompletionContract,
    final_text: &str,
    acceptance: &[AcceptanceCommandResult],
) -> CompletionEvaluation {
    let mut reasons = Vec::new();
    let mut kinds = Vec::new();
    let mut details = Vec::new();

    if contract.require_non_empty && final_text.trim().is_empty() {
        reasons.push("empty_output: the reply has no text.".to_string());
        kinds.push(CompletionFailureReason::EmptyOutput);
        details.push("The reply has no text: say what was actually done in this turn.".to_string());
    }

    if contract.require_delivery_report {
        if let Err((_, detail)) = parse_delivery_report(final_text) {
            reasons.push(format!("delivery_invalid: {detail}"));
            kinds.push(CompletionFailureReason::DeliveryInvalid);
            details.push(detail);
        }
    }

    for r in acceptance {
        match r.status {
            AcceptanceRunStatus::Pass => {}
            AcceptanceRunStatus::Blocked => {
                let why = r.detail.as_deref().unwrap_or("blocked");
                reasons.push(format!(
                    "acceptance_blocked: `{}` could not run: {why}",
                    r.command
                ));
                kinds.push(CompletionFailureReason::AcceptanceBlocked);
                details.push(format!(
                    "The acceptance command `{}` could not run: {why}.",
                    r.command
                ));
            }
            AcceptanceRunStatus::Failed => {
                // Without an exit code the runner knows why (timed out, killed by a signal,
                // cancelled) and says so in `detail`: "unknown" hid that from the user.
                let (headline, short) = match (r.exit_code, r.detail.as_deref()) {
                    (Some(code), _) => (format!("exited with {code}."), format!("exit {code}")),
                    (None, Some(why)) => (
                        format!("did not finish: {why}"),
                        why.trim_end_matches(['。', '.']).to_string(),
                    ),
                    (None, None) => (
                        "did not finish: exit code unknown.".to_string(),
                        "exit code unknown".to_string(),
                    ),
                };
                reasons.push(format!("acceptance_failed: `{}` {headline}", r.command));
                kinds.push(CompletionFailureReason::AcceptanceFailed);
                details.push(format!(
                    "The acceptance command `{}` failed ({short}):\n{}",
                    r.command,
                    format_acceptance_output_for_repair(r, 4000)
                ));
            }
        }
    }

    CompletionEvaluation {
        pass: reasons.is_empty(),
        reasons,
        failure_kinds: kinds,
        detail: details.join("\n"),
    }
}

/// For the person who ran the gate: each command that did not pass, why, and the last lines of
/// what it printed. Empty when every command passed.
pub fn acceptance_failure_tail(acceptance: &[AcceptanceCommandResult]) -> String {
    const LINES: usize = 20;
    let mut out = Vec::new();
    for r in acceptance {
        if r.status == AcceptanceRunStatus::Pass {
            continue;
        }
        let why = match (r.exit_code, r.detail.as_deref()) {
            (Some(code), _) => format!("exit {code}"),
            (None, Some(why)) => why.trim_end_matches('.').to_string(),
            (None, None) => "exit code unknown".to_string(),
        };
        out.push(format!("--- `{}` ({why})", r.command));
        let text = [r.stdout.trim_end(), r.stderr.trim_end()]
            .into_iter()
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let lines: Vec<&str> = text.lines().collect();
        if lines.is_empty() {
            out.push("(no output)".to_string());
        }
        for line in &lines[lines.len().saturating_sub(LINES)..] {
            out.push(line.chars().take(500).collect());
        }
    }
    out.join("\n")
}

pub fn build_completion_repair_message(
    evaluation: &CompletionEvaluation,
    attempt: u32,
    max_attempts: u32,
) -> String {
    let mut lines = vec![
        "The last reply did not pass the completion check. Keep working in this session until it does; do not decide on your own that the task is done."
            .to_string(),
        String::new(),
        "Why it failed:".to_string(),
    ];
    lines.extend(evaluation.reasons.iter().map(|r| format!("- {r}")));
    if !evaluation.detail.is_empty() {
        lines.push(String::new());
        lines.push("Details:".into());
        lines.push(truncate(&evaluation.detail, 4000));
    }
    lines.push(String::new());
    lines.push(format!(
        "This is rejection {attempt} of {max_attempts}. Before editing again, say in one or two sentences why the check fails. Then use the tools to do the missing work, and end with the full answer and a valid [[DELIVERY]] block."
    ));
    lines.push(String::new());
    lines.push("Delivery block format (not inside a code fence):".into());
    lines.push(DELIVERY_EXAMPLE.into());
    lines.join("\n")
}

pub fn build_repair_user_message(
    assistant_text: &str,
    tool_summary: &str,
    repair_message: &str,
) -> String {
    let at = assistant_text.trim();
    let mut parts = vec![
        "[previous assistant reply]".to_string(),
        if at.is_empty() {
            "(empty)".into()
        } else {
            at.to_string()
        },
        String::new(),
    ];
    if !tool_summary.trim().is_empty() {
        parts.push("[tool calls of the previous turn]".into());
        parts.push(tool_summary.trim().to_string());
        parts.push(String::new());
    }
    parts.push("[completion check: why it was rejected]".into());
    parts.push(repair_message.to_string());
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::completion::contract::default_completion_contract;

    fn res(status: AcceptanceRunStatus, code: Option<i32>) -> AcceptanceCommandResult {
        AcceptanceCommandResult {
            command: "pnpm test".into(),
            status,
            exit_code: code,
            stdout: "out".into(),
            stderr: "err".into(),
            detail: Some("d".into()),
            duration_ms: 1,
        }
    }

    #[test]
    fn failure_tail_names_the_command_and_keeps_the_last_lines() {
        let mut failed = res(AcceptanceRunStatus::Failed, Some(1));
        failed.stdout = (1..=40).map(|i| format!("line {i}\n")).collect();
        failed.stderr = "AssertionError: add(2, 2)".into();
        let t = acceptance_failure_tail(&[res(AcceptanceRunStatus::Pass, Some(0)), failed]);
        assert!(t.starts_with("--- `pnpm test` (exit 1)"), "{t}");
        assert!(t.ends_with("AssertionError: add(2, 2)"), "{t}");
        assert!(t.contains("line 40") && !t.contains("line 10\n"), "{t}");
        assert!(acceptance_failure_tail(&[res(AcceptanceRunStatus::Pass, Some(0))]).is_empty());
    }

    #[test]
    fn empty_and_missing_delivery() {
        let e = evaluate_completion(&default_completion_contract(), "  ", &[]);
        assert!(!e.pass);
        assert_eq!(
            e.failure_kinds,
            vec![
                CompletionFailureReason::EmptyOutput,
                CompletionFailureReason::DeliveryInvalid
            ]
        );
    }

    #[test]
    fn acceptance_results_map_to_reasons() {
        let mut c = default_completion_contract();
        c.require_delivery_report = false;
        let e = evaluate_completion(
            &c,
            "ok",
            &[
                res(AcceptanceRunStatus::Pass, Some(0)),
                res(AcceptanceRunStatus::Failed, Some(2)),
                res(AcceptanceRunStatus::Blocked, None),
            ],
        );
        assert!(!e.pass);
        assert!(
            e.reasons[0].starts_with("acceptance_failed") && e.reasons[0].contains("exited with 2")
        );
        assert!(e.reasons[1].starts_with("acceptance_blocked"));
        assert!(e.detail.contains("stderr:"));
        let ok = evaluate_completion(&c, "ok", &[res(AcceptanceRunStatus::Pass, Some(0))]);
        assert!(ok.pass);
    }

    #[test]
    fn a_command_without_an_exit_code_says_why_it_failed() {
        let mut c = default_completion_contract();
        c.require_delivery_report = false;
        let mut timed_out = res(AcceptanceRunStatus::Failed, None);
        timed_out.detail = Some("the command timed out (120000 ms).".into());
        let e = evaluate_completion(&c, "ok", &[timed_out]);
        assert!(
            e.reasons[0].contains("timed out (120000 ms)"),
            "{}",
            e.reasons[0]
        );
        assert!(!e.reasons[0].contains("unknown"), "{}", e.reasons[0]);
        assert!(e.detail.contains("timed out"), "{}", e.detail);
        // nothing known at all still reads sensibly
        let mut bare = res(AcceptanceRunStatus::Failed, None);
        bare.detail = None;
        let e = evaluate_completion(&c, "ok", &[bare]);
        assert!(
            e.reasons[0].contains("exit code unknown"),
            "{}",
            e.reasons[0]
        );
    }

    #[test]
    fn repair_messages() {
        let e = evaluate_completion(&default_completion_contract(), "", &[]);
        let m = build_completion_repair_message(&e, 1, 1);
        assert!(m.contains("rejection 1 of 1") && m.contains("[[DELIVERY]]"));
        let u = build_repair_user_message("", "", &m);
        assert!(u.contains("(empty)") && !u.contains("tool calls of the previous turn"));
    }
}
