#[derive(Debug, Clone, Default)]
pub struct StallSignalInput {
    pub tool_names: Vec<String>,
    pub files_changed: Vec<String>,
    pub tool_rounds_used: u32,
    pub tool_rounds_max: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StallSignal {
    pub stalled: bool,
    pub reasons: Vec<String>,
}

const SAME_TOOL_STALL_THRESHOLD: usize = 3;

pub fn detect_stall(input: &StallSignalInput) -> StallSignal {
    let mut reasons = Vec::new();
    let n = input.tool_names.len();
    if n >= SAME_TOOL_STALL_THRESHOLD {
        let tail = &input.tool_names[n - SAME_TOOL_STALL_THRESHOLD..];
        if tail.iter().all(|t| *t == tail[0]) {
            reasons.push(format!(
                "stalled_tools: 连续 {SAME_TOOL_STALL_THRESHOLD} 次调用同一工具「{}」且未产出新内容。",
                tail[0]
            ));
        }
    }
    if n > 0 && input.files_changed.is_empty() && input.tool_rounds_used >= 2 {
        reasons.push("no_file_progress: 已调用工具多轮但交付块 files_changed 仍为空。".into());
    }
    if input.tool_rounds_max > 0 && input.tool_rounds_used + 1 >= input.tool_rounds_max && n > 0 {
        reasons.push("stalled_tools: 工具轮数将用尽，仍未收口。".into());
    }
    StallSignal {
        stalled: !reasons.is_empty(),
        reasons,
    }
}

pub fn build_stall_nudge(reasons: &[String]) -> String {
    let mut lines = vec!["检测到任务可能卡住（仍在同一会话内，不要结束）：".to_string()];
    lines.extend(reasons.iter().map(|r| format!("- {r}")));
    lines.push("请换一种做法：收窄范围、先让最小可验证改动落盘、再补验收证据；不要重复同样失败的工具调用。".into());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(tools: &[&str], files: &[&str], used: u32, max: u32) -> StallSignalInput {
        StallSignalInput {
            tool_names: tools.iter().map(|s| s.to_string()).collect(),
            files_changed: files.iter().map(|s| s.to_string()).collect(),
            tool_rounds_used: used,
            tool_rounds_max: max,
        }
    }

    #[test]
    fn same_tool_three_times() {
        let s = detect_stall(&input(&["a", "b", "b", "b"], &["f"], 1, 50));
        assert!(s.stalled);
        assert!(s.reasons[0].starts_with("stalled_tools"));
        assert!(!detect_stall(&input(&["a", "b", "b"], &["f"], 1, 50)).stalled);
    }

    #[test]
    fn no_file_progress_and_budget() {
        let s = detect_stall(&input(&["a"], &[], 2, 50));
        assert!(s.reasons.iter().any(|r| r.starts_with("no_file_progress")));
        let s = detect_stall(&input(&["a"], &["f"], 9, 10));
        assert!(s.reasons.iter().any(|r| r.contains("轮数将用尽")));
        assert!(!detect_stall(&input(&[], &[], 5, 10)).stalled);
        assert!(build_stall_nudge(&s.reasons).contains("检测到任务可能卡住"));
    }
}
