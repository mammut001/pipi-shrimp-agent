//! Pure rendering: `ChatState` -> frame.

use pipishrimp_protocol::CompletionState;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as UiBlock, Borders, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthChar;

use super::state::{Block, ChatState};

const TOOL_BODY_MAX_LINES: usize = 20;

/// Hard-wrap `s` to `width` display columns, honouring newlines.
pub fn wrap_text(s: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for raw in s.split('\n') {
        let mut cur = String::new();
        let mut w = 0;
        for ch in raw.chars() {
            let cw = ch.width().unwrap_or(0);
            if w + cw > width {
                out.push(std::mem::take(&mut cur));
                w = 0;
            }
            cur.push(ch);
            w += cw;
        }
        out.push(cur);
    }
    out
}

fn push_wrapped(lines: &mut Vec<Line<'static>>, prefix: &str, text: &str, width: usize, style: Style) {
    let pw = prefix.chars().count();
    for (i, l) in wrap_text(text, width.saturating_sub(pw).max(1)).into_iter().enumerate() {
        let p = if i == 0 { prefix.to_string() } else { " ".repeat(pw) };
        lines.push(Line::from(Span::styled(format!("{p}{l}"), style)));
    }
}

fn summarize(args: &str) -> String {
    let one: String = args.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > 60 {
        format!("{}…", one.chars().take(60).collect::<String>())
    } else {
        one
    }
}

pub fn scrollback_lines(blocks: &[Block], width: usize) -> Vec<Line<'static>> {
    let dim = Style::default().add_modifier(Modifier::DIM);
    let mut lines = Vec::new();
    for b in blocks {
        match b {
            Block::User(t) => push_wrapped(&mut lines, "> ", t, width, Style::default().fg(Color::Cyan)),
            Block::Assistant(t) => push_wrapped(&mut lines, "", t, width, Style::default()),
            Block::Reasoning(t) => push_wrapped(
                &mut lines,
                "· ",
                t,
                width,
                dim.add_modifier(Modifier::ITALIC),
            ),
            Block::Notice(t) => push_wrapped(&mut lines, "• ", t, width, dim),
            Block::Error(t) => push_wrapped(&mut lines, "error: ", t, width, Style::default().fg(Color::Red)),
            Block::Tool { name, args, result, collapsed, .. } => {
                let (mark, color) = match result {
                    None => ("…", Color::Yellow),
                    Some((_, false)) => ("✓", Color::Green),
                    Some((_, true)) => ("✗", Color::Red),
                };
                let arrow = if *collapsed { "▸" } else { "▾" };
                let head = format!("{arrow} {mark} {name} {}", summarize(args));
                push_wrapped(&mut lines, "", &head, width, Style::default().fg(color));
                if !*collapsed {
                    push_wrapped(&mut lines, "    args: ", args, width, dim);
                    if let Some((content, _)) = result {
                        let all = wrap_text(content, width.saturating_sub(4).max(1));
                        let extra = all.len().saturating_sub(TOOL_BODY_MAX_LINES);
                        for l in all.into_iter().take(TOOL_BODY_MAX_LINES) {
                            lines.push(Line::from(Span::styled(format!("    {l}"), dim)));
                        }
                        if extra > 0 {
                            lines.push(Line::from(Span::styled(format!("    … {extra} more lines"), dim)));
                        }
                    }
                }
            }
        }
    }
    lines
}

pub fn status_line(s: &ChatState) -> String {
    let state = if s.cancel_requested {
        "cancelling".to_string()
    } else if let Some(c) = s.completion {
        match c {
            CompletionState::Running => "running",
            CompletionState::Stalled => "stalled",
            CompletionState::Verifying => "verifying",
            CompletionState::Accepted => "accepted",
            CompletionState::Rejected => "rejected",
        }
        .to_string()
    } else if s.busy {
        "working".into()
    } else {
        "idle".into()
    };
    let model = s.usage.model.clone().or(s.model.clone()).unwrap_or_else(|| "-".into());
    let mut out = format!(
        " {model} | in {} out {} | {state}",
        s.usage.input_tokens, s.usage.output_tokens
    );
    if let Some(m) = &s.status {
        out.push_str(&format!(" | {m}"));
    }
    out
}

pub fn draw(f: &mut Frame, s: &ChatState) {
    let area = f.area();
    let input_lines = s.input.split('\n').count().clamp(1, 6) as u16;
    let perm_h = if s.pending.is_some() { 3 } else { 0 };
    let [scroll_area, perm_area, input_area, status_area] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(perm_h),
        Constraint::Length(input_lines + 2),
        Constraint::Length(1),
    ])
    .areas::<4>(area);

    let width = scroll_area.width as usize;
    let lines = scrollback_lines(&s.blocks, width);
    let h = scroll_area.height as usize;
    let max_scroll = lines.len().saturating_sub(h);
    let scroll = s.scroll.min(max_scroll);
    let end = lines.len() - scroll;
    let start = end.saturating_sub(h);
    f.render_widget(Paragraph::new(lines[start..end].to_vec()), scroll_area);

    if let Some(p) = &s.pending {
        let text = vec![
            Line::from(format!("Allow {} ({:?} risk)?  {}", p.tool.name, p.risk, summarize(&p.tool.arguments))),
            Line::from(Span::styled(
                "y: allow once   a: allow for session   n: deny",
                Style::default().fg(Color::Yellow),
            )),
        ];
        f.render_widget(
            Paragraph::new(text).block(UiBlock::default().borders(Borders::TOP).title(" permission ")),
            perm_area,
        );
    }

    let title = if s.busy { " input (Ctrl-C cancels) " } else { " input (/sessions /resume /new /provider /quit) " };
    f.render_widget(
        Paragraph::new(format!("{}_", s.input))
            .block(UiBlock::default().borders(Borders::ALL).title(title)),
        input_area,
    );
    f.render_widget(
        Paragraph::new(status_line(s)).style(Style::default().add_modifier(Modifier::REVERSED)),
        status_area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use pipishrimp_protocol::{PermissionDecision as _PD, RiskLevel, ToolCall};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn dump(s: &ChatState, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, s)).unwrap();
        let buf = t.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn wraps() {
        assert_eq!(wrap_text("abcdef", 4), vec!["abcd", "ef"]);
        assert_eq!(wrap_text("a\nb", 4), vec!["a", "b"]);
    }

    #[test]
    fn renders_conversation_and_status() {
        let mut s = ChatState::default();
        s.blocks.push(Block::User("hello".into()));
        s.blocks.push(Block::Assistant("world".into()));
        s.blocks.push(Block::Reasoning("thinking".into()));
        s.blocks.push(Block::Tool {
            id: "1".into(),
            name: "bash".into(),
            args: "{\"cmd\":\"ls\"}".into(),
            result: Some(("file.txt".into(), false)),
            collapsed: true,
        });
        s.usage.input_tokens = 12;
        s.usage.model = Some("gpt-x".into());
        let out = dump(&s, 60, 14);
        assert!(out.contains("> hello") && out.contains("world") && out.contains("thinking"));
        assert!(out.contains("▸ ✓ bash"));
        assert!(!out.contains("file.txt"), "collapsed hides result");
        assert!(out.contains("gpt-x") && out.contains("in 12") && out.contains("idle"));
        if let Block::Tool { collapsed, .. } = &mut s.blocks[3] {
            *collapsed = false;
        }
        assert!(dump(&s, 60, 14).contains("file.txt"));
    }

    #[test]
    fn renders_permission_prompt() {
        let s = ChatState {
            pending: Some(super::super::state::PendingPermission {
                request_id: "p".into(),
                tool: ToolCall { id: "c".into(), name: "rm".into(), arguments: "{}".into() },
                risk: RiskLevel::High,
            }),
            ..Default::default()
        };
        let out = dump(&s, 70, 12);
        assert!(out.contains("Allow rm") && out.contains("y: allow once"));
        let _ = _PD::Deny;
    }

    #[test]
    fn scrolls_to_bottom_by_default() {
        let mut s = ChatState::default();
        for i in 0..50 {
            s.blocks.push(Block::Assistant(format!("line{i}")));
        }
        let out = dump(&s, 40, 10);
        assert!(out.contains("line49") && !out.contains("line0\n"));
        s.scroll = 1000;
        assert!(dump(&s, 40, 10).contains("line0"));
    }
}
