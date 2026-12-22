#[derive(Debug, Clone, Default)]
pub struct StallSignalInput {
    pub tool_names: Vec<String>,
    pub files_changed: Vec<String>,
    /// An empty `files_changed` means no progress: the model was asked for a delivery report
    /// and no file was written this turn.
    pub expects_files: bool,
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
                "stalled_tools: the same tool `{}` was called {SAME_TOOL_STALL_THRESHOLD} times in a row without new results.",
                tail[0]
            ));
        }
    }
    if input.expects_files && n > 0 && input.files_changed.is_empty() && input.tool_rounds_used >= 2
    {
        reasons.push("no_file_progress: many tool rounds, but files_changed in the delivery block is still empty.".into());
    }
    if input.tool_rounds_max > 0 && input.tool_rounds_used + 1 >= input.tool_rounds_max && n > 0 {
        reasons.push(
            "stalled_tools: the tool rounds are almost used up and the task is not wrapped up."
                .into(),
        );
    }
    StallSignal {
        stalled: !reasons.is_empty(),
        reasons,
    }
}

pub fn build_stall_nudge(reasons: &[String]) -> String {
    let mut lines = vec!["The task looks stuck (this session continues; do not stop):".to_string()];
    lines.extend(reasons.iter().map(|r| format!("- {r}")));
    lines.push("Change the approach: narrow the scope, land the smallest change that can be checked, then add the evidence. Do not repeat a tool call that failed the same way.".into());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(tools: &[&str], files: &[&str], used: u32, max: u32) -> StallSignalInput {
        StallSignalInput {
            tool_names: tools.iter().map(|s| s.to_string()).collect(),
            files_changed: files.iter().map(|s| s.to_string()).collect(),
            expects_files: true,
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
    fn an_empty_file_list_nobody_asked_for_is_not_a_stall() {
        let mut i = input(&["a", "b"], &[], 3, 50);
        i.expects_files = false;
        assert!(!detect_stall(&i).stalled);
    }

    #[test]
    fn no_file_progress_and_budget() {
        let s = detect_stall(&input(&["a"], &[], 2, 50));
        assert!(s.reasons.iter().any(|r| r.starts_with("no_file_progress")));
        let s = detect_stall(&input(&["a"], &["f"], 9, 10));
        assert!(s.reasons.iter().any(|r| r.contains("almost used up")));
        assert!(!detect_stall(&input(&[], &[], 5, 10)).stalled);
        assert!(build_stall_nudge(&s.reasons).contains("looks stuck"));
    }
}
