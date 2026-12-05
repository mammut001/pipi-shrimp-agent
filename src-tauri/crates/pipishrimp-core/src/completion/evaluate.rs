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
        "{}\n... [已截断]",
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
        reasons.push("empty_output: 回复正文为空。".to_string());
        kinds.push(CompletionFailureReason::EmptyOutput);
        details.push("回复正文为空，请输出本轮实际完成的工作。".to_string());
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
                let why = r.detail.as_deref().unwrap_or("被拦截");
                reasons.push(format!(
                    "acceptance_blocked: 命令「{}」未能执行：{why}",
                    r.command
                ));
                kinds.push(CompletionFailureReason::AcceptanceBlocked);
                details.push(format!("验收命令「{}」未能执行：{why}。", r.command));
            }
            AcceptanceRunStatus::Failed => {
                // Without an exit code the runner knows why (timed out, killed by a signal,
                // cancelled) and says so in `detail`: "unknown" hid that from the user.
                let (headline, short) = match (r.exit_code, r.detail.as_deref()) {
                    (Some(code), _) => (format!("退出码为 {code}。"), format!("退出码 {code}")),
                    (None, Some(why)) => (
                        format!("未正常结束：{why}"),
                        why.trim_end_matches('。').to_string(),
                    ),
                    (None, None) => (
                        "未正常结束：退出码未知。".to_string(),
                        "退出码未知".to_string(),
                    ),
                };
                reasons.push(format!(
                    "acceptance_failed: 命令「{}」{headline}",
                    r.command
                ));
                kinds.push(CompletionFailureReason::AcceptanceFailed);
                details.push(format!(
                    "验收命令「{}」失败（{short}）：\n{}",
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

pub fn build_completion_repair_message(
    evaluation: &CompletionEvaluation,
    attempt: u32,
    max_attempts: u32,
) -> String {
    let mut lines = vec![
        "上一轮输出没有通过完成检查，请在同一会话里继续补齐后再结束，不要自行判断已经完成。"
            .to_string(),
        String::new(),
        "失败原因：".to_string(),
    ];
    lines.extend(evaluation.reasons.iter().map(|r| format!("- {r}")));
    if !evaluation.detail.is_empty() {
        lines.push(String::new());
        lines.push("详情：".into());
        lines.push(truncate(&evaluation.detail, 4000));
    }
    lines.push(String::new());
    lines.push(format!(
        "这是第 {attempt}/{max_attempts} 次打回。请直接调用工具补齐缺失的工作，然后重新输出完整正文和合法的 [[DELIVERY]] 块。"
    ));
    lines.push(String::new());
    lines.push("交付块格式（不要放在代码块里）：".into());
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
        "[上一轮助手输出]".to_string(),
        if at.is_empty() {
            "(空输出)".into()
        } else {
            at.to_string()
        },
        String::new(),
    ];
    if !tool_summary.trim().is_empty() {
        parts.push("[上一轮工具调用摘要]".into());
        parts.push(tool_summary.trim().to_string());
        parts.push(String::new());
    }
    parts.push("[完成检查打回说明]".into());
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
            e.reasons[0].starts_with("acceptance_failed") && e.reasons[0].contains("退出码为 2")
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
        timed_out.detail = Some("命令超时（120000 ms）。".into());
        let e = evaluate_completion(&c, "ok", &[timed_out]);
        assert!(
            e.reasons[0].contains("命令超时（120000 ms）"),
            "{}",
            e.reasons[0]
        );
        assert!(!e.reasons[0].contains("未知"), "{}", e.reasons[0]);
        assert!(e.detail.contains("命令超时"), "{}", e.detail);
        // nothing known at all still reads sensibly
        let mut bare = res(AcceptanceRunStatus::Failed, None);
        bare.detail = None;
        let e = evaluate_completion(&c, "ok", &[bare]);
        assert!(e.reasons[0].contains("退出码未知"), "{}", e.reasons[0]);
    }

    #[test]
    fn repair_messages() {
        let e = evaluate_completion(&default_completion_contract(), "", &[]);
        let m = build_completion_repair_message(&e, 1, 1);
        assert!(m.contains("第 1/1 次打回") && m.contains("[[DELIVERY]]"));
        let u = build_repair_user_message("", "", &m);
        assert!(u.contains("(空输出)") && !u.contains("工具调用摘要"));
    }
}
