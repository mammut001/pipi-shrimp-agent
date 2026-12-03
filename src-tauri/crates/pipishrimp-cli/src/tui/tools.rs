//! Compact, human-readable summaries of tool calls and results.

use unicode_width::UnicodeWidthChar;

/// Truncate to `max` display columns, appending an ellipsis when cut.
pub fn truncate(s: &str, max: usize) -> String {
    let total: usize = s.chars().map(|c| c.width().unwrap_or(0)).sum();
    if total <= max {
        return s.to_string();
    }
    let mut w = 0;
    let mut out = String::new();
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw > max.saturating_sub(1) {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

fn first_line(s: &str) -> &str {
    s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("")
}

fn str_field<'a>(v: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v.get(*k).and_then(|x| x.as_str())).filter(|s| !s.is_empty())
}

/// `write_file notes.txt`, `execute_command: ls -la`, ... (single line, untruncated).
pub fn summarize_tool(name: &str, args: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(args) else {
        let one = args.split_whitespace().collect::<Vec<_>>().join(" ");
        return if one.is_empty() { name.to_string() } else { format!("{name} {one}") };
    };
    if let Some(cmd) = str_field(&v, &["command", "cmd", "script"]) {
        return format!("{name}: {}", first_line(cmd));
    }
    if let Some(p) = str_field(&v, &["path", "file_path", "filepath", "file", "filename", "target_file"]) {
        return format!("{name} {p}");
    }
    if let Some(q) = str_field(&v, &["query", "pattern", "url", "q", "text"]) {
        return format!("{name}: {}", first_line(q));
    }
    if let Some(obj) = v.as_object() {
        if let Some(s) = obj.values().find_map(|x| x.as_str().filter(|s| !s.is_empty())) {
            return format!("{name}: {}", first_line(s));
        }
        if obj.is_empty() {
            return name.to_string();
        }
    }
    let compact = v.to_string();
    format!("{name} {compact}")
}

/// First non-empty line of a tool result, for the collapsed preview.
pub fn result_preview(content: &str, max: usize) -> String {
    let l = first_line(content);
    if l.is_empty() {
        "(no output)".to_string()
    } else {
        truncate(l, max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries() {
        assert_eq!(summarize_tool("write_file", r#"{"path":"notes.txt","content":"x"}"#), "write_file notes.txt");
        assert_eq!(
            summarize_tool("execute_command", r#"{"command":"ls -la\necho hi"}"#),
            "execute_command: ls -la"
        );
        assert_eq!(summarize_tool("search", r#"{"query":"foo"}"#), "search: foo");
        assert_eq!(summarize_tool("noop", "{}"), "noop");
        assert_eq!(summarize_tool("x", r#"{"n":3}"#), r#"x {"n":3}"#);
        assert_eq!(summarize_tool("x", "not json"), "x not json");
    }

    #[test]
    fn previews_and_truncate() {
        assert_eq!(result_preview("\n\n  first\nsecond", 40), "first");
        assert_eq!(result_preview("", 40), "(no output)");
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abcd", 4), "abcd");
        assert_eq!(truncate("你好世界", 5), "你好…");
    }
}
