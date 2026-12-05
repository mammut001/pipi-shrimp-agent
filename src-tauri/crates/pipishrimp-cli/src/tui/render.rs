//! Pure rendering: `ChatState` -> frame.

use pipishrimp_protocol::{AgentStatus, CompletionState};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as UiBlock, Borders, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthChar;

use super::agents::{cost_label, fmt_usd};
use super::input::layout_input;
use super::markdown;
use super::panel;
use super::state::{Block, ChatState};
use super::tools::{relative_to_cwd, result_preview, summarize_tool, truncate};

const TOOL_BODY_MAX_LINES: usize = 200;
const INPUT_MAX_ROWS: usize = 6;
/// Rows the transcript keeps no matter what (the agents panel yields first).
const MIN_TRANSCRIPT: u16 = 4;
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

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

fn push_wrapped(
    lines: &mut Vec<Line<'static>>,
    prefix: &str,
    text: &str,
    width: usize,
    style: Style,
) {
    push_wrapped_p(lines, prefix, style, text, width, style);
}

fn push_wrapped_p(
    lines: &mut Vec<Line<'static>>,
    prefix: &str,
    prefix_style: Style,
    text: &str,
    width: usize,
    style: Style,
) {
    let pw = prefix.chars().count();
    for (i, l) in wrap_text(text, width.saturating_sub(pw).max(1))
        .into_iter()
        .enumerate()
    {
        let p = if i == 0 {
            prefix.to_string()
        } else {
            " ".repeat(pw)
        };
        lines.push(Line::from(vec![
            Span::styled(p, prefix_style),
            Span::styled(l, style),
        ]));
    }
}

pub fn spinner(tick: u64) -> &'static str {
    SPINNER[(tick as usize) % SPINNER.len()]
}

/// Transcript as styled lines. `tick`/`busy` only drive the running spinner.
pub fn scrollback_lines(
    blocks: &[Block],
    width: usize,
    tick: u64,
    busy: bool,
) -> Vec<Line<'static>> {
    let dim = Style::default().add_modifier(Modifier::DIM);
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (i, b) in blocks.iter().enumerate() {
        let prev = i.checked_sub(1).map(|j| &blocks[j]);
        match b {
            Block::User(t) => {
                if i > 0 {
                    lines.push(Line::default());
                }
                push_wrapped_p(
                    &mut lines,
                    "❯ ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                    t,
                    width,
                    Style::default().add_modifier(Modifier::BOLD),
                );
                lines.push(Line::default());
            }
            Block::Assistant(t) => {
                if matches!(prev, Some(Block::User(_))) {
                    lines.push(Line::from(Span::styled(
                        "◆ assistant",
                        Style::default()
                            .fg(Color::Magenta)
                            .add_modifier(Modifier::DIM),
                    )));
                }
                for mut l in markdown::render(t, width.saturating_sub(2)) {
                    l.spans.insert(0, Span::raw("  "));
                    lines.push(l);
                }
            }
            Block::Reasoning(t) => push_wrapped(
                &mut lines,
                "· ",
                t,
                width,
                dim.add_modifier(Modifier::ITALIC),
            ),
            Block::Notice(t) => push_wrapped(&mut lines, "• ", t, width, dim),
            Block::Error(t) => push_wrapped(
                &mut lines,
                "error: ",
                t,
                width,
                Style::default().fg(Color::Red),
            ),
            Block::Agent { status, text } => {
                let (mark, color) = match status {
                    None | Some(AgentStatus::Running) => ("↳", Color::Cyan),
                    Some(AgentStatus::Done) => ("✓", Color::Green),
                    Some(AgentStatus::Failed) => ("✗", Color::Red),
                    Some(AgentStatus::Cancelled) => ("⊘", Color::DarkGray),
                    Some(AgentStatus::TimedOut) => ("⏱", Color::Yellow),
                };
                let one = truncate(
                    text.lines().next().unwrap_or(""),
                    width.saturating_sub(5).max(8),
                );
                lines.push(Line::from(vec![
                    Span::styled(format!("  {mark} "), Style::default().fg(color)),
                    Span::styled(one, dim),
                ]));
            }
            Block::Tool {
                name,
                args,
                result,
                collapsed,
                ..
            } => {
                let (mark, color): (&str, Color) = match result {
                    None if busy => (spinner(tick), Color::Yellow),
                    None => ("…", Color::Yellow),
                    Some((_, false)) => ("✓", Color::Green),
                    Some((_, true)) => ("✗", Color::Red),
                };
                let cwd = std::env::current_dir().ok();
                let summary = truncate(
                    &relative_to_cwd(
                        &summarize_tool(name, args),
                        cwd.as_deref().and_then(|p| p.to_str()),
                    ),
                    width.saturating_sub(4).max(8),
                );
                lines.push(Line::from(vec![
                    Span::styled(format!("  {mark} "), Style::default().fg(color)),
                    Span::styled(summary, Style::default().add_modifier(Modifier::BOLD)),
                ]));
                let is_err = matches!(result, Some((_, true)));
                if let Some((content, _)) = result {
                    if *collapsed {
                        let st = if is_err {
                            Style::default().fg(Color::Red)
                        } else {
                            dim
                        };
                        lines.push(Line::from(Span::styled(
                            format!(
                                "    ↳ {}",
                                result_preview(content, width.saturating_sub(6).max(8))
                            ),
                            st,
                        )));
                    }
                }
                if !*collapsed {
                    push_wrapped(&mut lines, "    args: ", args, width, dim);
                    if let Some((content, _)) = result {
                        let st = if is_err {
                            Style::default().fg(Color::Red)
                        } else {
                            dim
                        };
                        let all = wrap_text(content, width.saturating_sub(4).max(1));
                        let extra = all.len().saturating_sub(TOOL_BODY_MAX_LINES);
                        for l in all.into_iter().take(TOOL_BODY_MAX_LINES) {
                            lines.push(Line::from(Span::styled(format!("    {l}"), st)));
                        }
                        if extra > 0 {
                            lines.push(Line::from(Span::styled(
                                format!("    … {extra} more lines"),
                                dim,
                            )));
                        }
                    }
                }
            }
        }
    }
    lines
}

fn completion_label(s: &ChatState) -> String {
    if s.cancel_requested {
        return "cancelling".into();
    }
    match s.completion {
        Some(CompletionState::Running) => "running",
        Some(CompletionState::Stalled) => "stalled",
        Some(CompletionState::Verifying) => "verifying",
        Some(CompletionState::Accepted) => "accepted",
        Some(CompletionState::Rejected) => "rejected",
        None if s.busy => "working",
        None => "idle",
    }
    .to_string()
}

pub fn status_line(s: &ChatState) -> String {
    let model = s
        .usage
        .model
        .clone()
        .or(s.model.clone())
        .unwrap_or_else(|| "-".into());
    let mut out = format!(
        " {model} | in {} out {} | {}",
        s.usage.input_tokens,
        s.usage.output_tokens,
        completion_label(s)
    );
    // Orchestrator mode reports its own (more detailed) cost below.
    if !s.agents.enabled() {
        if let Some(c) = s.estimated_cost() {
            out.push_str(&format!(" | ≈{}", fmt_usd(c)));
        }
    }
    if let Some(g) = &s.goal {
        out.push_str(&format!(" | goal {}/{}", g.turns, crate::goal::MAX_TURNS));
    }
    let running = s.agents.running_count();
    if running > 0 {
        out.push_str(&format!(" | ⟡ {running} running"));
    } else if s.agents.enabled() {
        out.push_str(" | ⟡ orchestrator");
    }
    if let Some(c) = s.agents.cost.as_ref().and_then(cost_label) {
        out.push_str(&format!(" | {c}"));
    }

    if let Some(id) = &s.session_id {
        out.push_str(&format!(" | #{}", id.chars().take(8).collect::<String>()));
    }
    if let Some(m) = &s.status {
        out.push_str(&format!(" | {}", m.lines().next().unwrap_or("")));
    }
    out
}

fn indicator_line(s: &ChatState, hidden_below: usize) -> Option<Line<'static>> {
    if hidden_below > 0 {
        let mut spans = vec![Span::styled(
            format!(" ↓ {hidden_below} newer lines (PageDown to follow)"),
            Style::default().fg(Color::Cyan),
        )];
        if s.busy {
            spans.push(Span::styled(
                format!("   {} working {}s", spinner(s.tick), s.elapsed_secs()),
                Style::default().fg(Color::Yellow),
            ));
        }
        return Some(Line::from(spans));
    }
    s.busy.then(|| {
        Line::from(Span::styled(
            format!(
                " {} {}… {}s  (Ctrl-C to cancel)",
                spinner(s.tick),
                completion_label(s),
                s.elapsed_secs()
            ),
            Style::default().fg(Color::Yellow),
        ))
    })
}

/// Draw the whole screen. Text from the model, from tools and from the user is untrusted: it can
/// carry terminal control sequences (`ESC ] 52` writes the clipboard, `ESC [ 2 J` clears the
/// screen, ...). Every cell is checked once the frame is composed, so no widget can forget it.
pub fn draw(f: &mut Frame, s: &ChatState) {
    draw_screen(f, s);
    scrub_controls(f);
}

/// Replace any cell that holds a control character with a visible placeholder, so the byte never
/// reaches the terminal.
fn scrub_controls(f: &mut Frame) {
    for cell in f.buffer_mut().content.iter_mut() {
        if cell.symbol().chars().any(char::is_control) {
            cell.set_symbol("\u{fffd}");
        }
    }
}

fn draw_screen(f: &mut Frame, s: &ChatState) {
    if s.agents.view.is_some() && s.agents.viewed().is_some() {
        return panel::draw_worker_view(f, s);
    }
    let area = f.area();
    let inner_w = (area.width as usize).saturating_sub(2).max(2);
    let (rows, (crow, ccol)) = layout_input(s.input.text(), s.input.cursor(), inner_w);
    let visible = rows.len().clamp(1, INPUT_MAX_ROWS);
    let offer_bar = if s.pending.is_none() {
        s.offer_bar()
    } else {
        None
    };
    let perm_h = if s.pending.is_some() || offer_bar.is_some() {
        3
    } else {
        0
    };

    // Transcript first: the indicator row depends on whether we are scrolled up.
    let fixed_h = perm_h + visible as u16 + 2 + 1;
    // The agents panel gets what is left after the transcript's minimum.
    let spare = area.height.saturating_sub(fixed_h + MIN_TRANSCRIPT) as usize;
    let panel_lines = panel::panel_rows_for(s, area.width as usize, spare);
    let panel_h = panel_lines.len() as u16;
    let top_h = area.height.saturating_sub(fixed_h + panel_h + 1).max(1) as usize;
    let lines = scrollback_lines(&s.blocks, area.width as usize, s.tick, s.busy);
    let total = lines.len();
    let mut scroll = s.scroll.get();
    let prev_total = s.last_total.get();
    if scroll > 0 && prev_total > 0 && total > prev_total {
        scroll += total - prev_total; // keep the user's place while output grows
    }
    scroll = scroll.min(total.saturating_sub(top_h));
    s.scroll.set(scroll);
    s.last_total.set(total);

    let ind = indicator_line(s, scroll);
    let ind_h = ind.is_some() as u16;
    let [scroll_area, ind_area, panel_area, perm_area, input_area, status_area] =
        Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(ind_h),
            Constraint::Length(panel_h),
            Constraint::Length(perm_h),
            Constraint::Length(visible as u16 + 2),
            Constraint::Length(1),
        ])
        .areas::<6>(area);

    let h = scroll_area.height as usize;
    s.view_h.set(h);
    let end = total - scroll.min(total);
    let start = end.saturating_sub(h);
    let shown = lines[start..end].to_vec();
    // Anchor to the bottom so the newest content sits right above the input.
    let n = shown.len() as u16;
    let body = Rect::new(
        scroll_area.x,
        scroll_area.y + scroll_area.height.saturating_sub(n),
        scroll_area.width,
        n.min(scroll_area.height),
    );
    f.render_widget(Paragraph::new(shown), body);

    if let Some(l) = ind {
        f.render_widget(Paragraph::new(l), ind_area);
    }

    if panel_h > 0 {
        f.render_widget(Paragraph::new(panel_lines), panel_area);
    }

    if let Some(p) = &s.pending {
        let destructive = p.destructive_reason();
        let first = match &destructive {
            Some(why) => format!(
                "Allow {}?  ⚠ {why}",
                truncate(
                    &summarize_tool(&p.tool.name, &p.tool.arguments),
                    (area.width as usize).saturating_sub(24).max(8) / 2
                )
            ),
            None => format!(
                "Allow {} ({:?} risk)?",
                truncate(
                    &summarize_tool(&p.tool.name, &p.tool.arguments),
                    (area.width as usize).saturating_sub(24).max(8)
                ),
                p.risk
            ),
        };
        let keys = if destructive.is_some() {
            "y: allow once   n: deny   (deleting calls are confirmed every time)"
        } else {
            "y: allow once   a: allow for session   n: deny"
        };
        let text = vec![
            Line::from(truncate(&first, area.width as usize)),
            Line::from(Span::styled(keys, Style::default().fg(Color::Yellow))),
        ];
        f.render_widget(
            Paragraph::new(text).block(
                UiBlock::default()
                    .borders(Borders::TOP)
                    .title(" permission "),
            ),
            perm_area,
        );
    }

    if let Some((q, keys)) = &offer_bar {
        let text = vec![
            Line::from(truncate(q, (area.width as usize).saturating_sub(2).max(8))),
            Line::from(Span::styled(*keys, Style::default().fg(Color::Yellow))),
        ];
        f.render_widget(
            Paragraph::new(text).block(UiBlock::default().borders(Borders::TOP).title(" plugin ")),
            perm_area,
        );
    }

    let menu = s.menu_view();
    let title = if s.busy {
        " message (Ctrl-C cancels) "
    } else {
        " message (/help for commands) "
    };
    let top = crow
        .saturating_sub(visible - 1)
        .min(rows.len().saturating_sub(visible));
    let shown_rows: Vec<Line> = if s.input.is_empty() {
        vec![Line::from(Span::styled(
            "Type a message. Enter sends, Shift-Enter adds a newline.",
            Style::default().add_modifier(Modifier::DIM),
        ))]
    } else {
        rows[top..(top + visible).min(rows.len())]
            .iter()
            .map(|r| Line::raw(r.clone()))
            .collect()
    };
    let mut shown_rows = shown_rows;
    if let (Some(g), false) = (
        menu.as_ref().and_then(|m| m.ghost.as_deref()),
        s.input.is_empty(),
    ) {
        if crow + 1 == rows.len() && crow >= top && crow - top < shown_rows.len() {
            let used = unicode_width::UnicodeWidthStr::width(rows[crow].as_str());
            if let Some(sp) = super::menu::ghost_span(g, used, inner_w) {
                shown_rows[crow - top].spans.push(sp);
            }
        }
    }
    f.render_widget(
        Paragraph::new(shown_rows).block(UiBlock::default().borders(Borders::ALL).title(title)),
        input_area,
    );
    if s.pending.is_none() && offer_bar.is_none() {
        f.set_cursor_position((
            input_area.x + 1 + ccol as u16,
            input_area.y + 1 + (crow - top) as u16,
        ));
    }
    if let Some(m) = &menu {
        super::menu::draw_popup(f, area, input_area, m);
    }
    f.render_widget(
        Paragraph::new(status_line(s)).style(Style::default().add_modifier(Modifier::REVERSED)),
        status_area,
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn status_line_shows_an_estimated_cost_when_the_price_is_known() {
        let mut s = ChatState {
            model: Some("m".into()),
            usage: pipishrimp_protocol::TokenUsage {
                input_tokens: 2_000_000,
                output_tokens: 1_000_000,
                model: None,
                ..Default::default()
            },
            ..Default::default()
        };
        // unknown price: no estimate
        assert!(!status_line(&s).contains('≈'));
        s.price = Some((3.0, 15.0));
        let line = status_line(&s);
        assert!(line.contains("≈$21.00"), "{line}");
        // nothing used yet: nothing to show
        s.usage.input_tokens = 0;
        s.usage.output_tokens = 0;
        assert!(!status_line(&s).contains('≈'));
    }

    use super::*;
    use pipishrimp_protocol::{PermissionDecision as _PD, RiskLevel, ToolCall};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn term(s: &ChatState, w: u16, h: u16) -> Terminal<TestBackend> {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, s)).unwrap();
        t
    }

    fn dump(s: &ChatState, w: u16, h: u16) -> String {
        let t = term(s, w, h);
        let buf = t.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn tool(name: &str, args: &str, result: Option<(&str, bool)>) -> Block {
        Block::Tool {
            id: "1".into(),
            name: name.into(),
            args: args.into(),
            result: result.map(|(c, e)| (c.to_string(), e)),
            collapsed: true,
        }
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
        s.blocks.push(tool(
            "write_file",
            r#"{"path":"notes.txt"}"#,
            Some(("wrote 3 bytes\nmore", false)),
        ));
        s.usage.input_tokens = 12;
        s.usage.model = Some("gpt-x".into());
        s.session_id = Some("abcdef0123456789".into());
        let out = dump(&s, 70, 18);
        assert!(out.contains("❯ hello") && out.contains("world") && out.contains("thinking"));
        assert!(out.contains("◆ assistant"));
        assert!(out.contains("✓ write_file notes.txt"));
        assert!(
            out.contains("↳ wrote 3 bytes") && !out.contains("more\n"),
            "{out}"
        );
        assert!(
            out.contains("gpt-x")
                && out.contains("in 12")
                && out.contains("idle")
                && out.contains("#abcdef01")
        );
        if let Block::Tool { collapsed, .. } = &mut s.blocks[3] {
            *collapsed = false;
        }
        assert!(dump(&s, 70, 18).contains("more"));
    }

    #[test]
    fn errors_always_show_first_line() {
        let mut s = ChatState::default();
        s.blocks.push(tool(
            "execute_command",
            r#"{"command":"false"}"#,
            Some(("boom: failed\ntrace", true)),
        ));
        let out = dump(&s, 60, 10);
        assert!(
            out.contains("✗ execute_command: false") && out.contains("↳ boom: failed"),
            "{out}"
        );
    }

    #[test]
    fn running_tool_and_working_indicator() {
        let mut s = ChatState {
            busy: true,
            ..Default::default()
        };
        s.blocks.push(tool("bash", "{}", None));
        let out = dump(&s, 60, 10);
        assert!(
            out.contains(SPINNER[0]) && out.contains("working") && out.contains("0s"),
            "{out}"
        );
    }

    #[test]
    fn renders_permission_prompt() {
        let s = ChatState {
            pending: Some(super::super::state::PendingPermission {
                request_id: "p".into(),
                tool: ToolCall {
                    id: "c".into(),
                    name: "rm".into(),
                    arguments: "{}".into(),
                },
                risk: RiskLevel::High,
            }),
            ..Default::default()
        };
        let out = dump(&s, 70, 12);
        assert!(out.contains("Allow rm") && out.contains("y: allow once"));
        let _ = _PD::Deny;
    }

    #[test]
    fn content_sits_above_input_not_top_anchored() {
        let mut s = ChatState::default();
        s.blocks.push(Block::Notice("hi".into()));
        let out = dump(&s, 40, 12);
        let rows: Vec<&str> = out.lines().collect();
        let hi = rows.iter().position(|r| r.contains("• hi")).unwrap();
        let input = rows.iter().position(|r| r.contains("message")).unwrap();
        assert_eq!(input - hi, 1, "{out}");
    }

    #[test]
    fn follows_bottom_and_scrolls_back() {
        let mut s = ChatState::default();
        for i in 0..50 {
            s.blocks.push(Block::Notice(format!("line{i}")));
        }
        let out = dump(&s, 40, 10);
        assert!(out.contains("line49") && !out.contains("line0\n"));
        s.scroll.set(1000);
        let out = dump(&s, 40, 10);
        assert!(out.contains("line0") && !out.contains("line49"));
        assert!(out.contains("newer lines"), "{out}");
    }

    #[test]
    fn scrolled_view_stays_put_while_output_grows() {
        let mut s = ChatState::default();
        for i in 0..50 {
            s.blocks.push(Block::Notice(format!("line{i}")));
        }
        dump(&s, 40, 10);
        s.scroll.set(5);
        let before = dump(&s, 40, 10);
        for i in 50..60 {
            s.blocks.push(Block::Notice(format!("line{i}")));
        }
        let after = dump(&s, 40, 10);
        assert_eq!(
            before.lines().take(3).collect::<Vec<_>>(),
            after.lines().take(3).collect::<Vec<_>>()
        );
        // scrolled back to 0 follows again
        s.scroll.set(0);
        assert!(dump(&s, 40, 10).contains("line59"));
    }

    #[test]
    fn page_keys_scroll_and_clamp() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut s = ChatState::default();
        for i in 0..30 {
            s.blocks.push(Block::Notice(format!("line{i}")));
        }
        dump(&s, 40, 10);
        for _ in 0..20 {
            s.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        }
        assert_eq!(s.scroll.get(), s.last_total.get() - s.view_h.get());
        s.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        assert!(s.scroll.get() < s.last_total.get() - s.view_h.get());
    }

    #[test]
    fn cursor_follows_input_including_cjk_and_multiline() {
        let mut s = ChatState::default();
        s.input.insert_str("你好\nab");
        let mut t = term(&s, 30, 12);
        let pos = t.get_cursor_position().unwrap();
        // input box: last row region; second row, after "ab" -> col 1+2
        assert_eq!(pos.x, 3);
        s.input.up();
        s.input.end();
        t = term(&s, 30, 12);
        assert_eq!(t.get_cursor_position().unwrap().x, 1 + 4);
        assert_eq!(dump(&s, 30, 12).matches('你').count(), 1);
    }

    #[test]
    fn assistant_markdown_is_rendered() {
        let mut s = ChatState::default();
        s.blocks.push(Block::User("q".into()));
        s.blocks.push(Block::Assistant(
            "# Head\n**bold** text\n```rs\nlet x = 1;\n```".into(),
        ));
        let out = dump(&s, 40, 16);
        assert!(
            !out.contains("**") && !out.contains("```") && !out.contains("# Head"),
            "{out}"
        );
        assert!(out.contains("Head") && out.contains("╭─ rs") && out.contains("let x = 1;"));
    }

    fn with_workers() -> ChatState {
        use pipishrimp_protocol::{AgentActivityKind, AgentRole, AgentStatus, TokenUsage};
        let mut s = ChatState {
            session_id: Some("s1".into()),
            model: Some("claude-opus-5-5".into()),
            ..Default::default()
        };
        s.agents
            .started("a1", "w1", AgentRole::Explore, "claude-haiku-5-5", "scan");
        s.agents
            .started("a2", "w2", AgentRole::Code, "claude-sonnet-5-5", "写代码");
        s.agents
            .activity("a1", AgentActivityKind::Tool, "grep_search login(");
        let u = TokenUsage {
            input_tokens: 2100,
            output_tokens: 300,
            model: None,
            ..Default::default()
        };
        s.agents.finished(
            "a2",
            AgentStatus::Done,
            "all done",
            Some(u),
            Some(0.0042),
            9000,
        );
        s.agents.cost_update(0.42, 0.06, Some(0.31));
        s
    }

    #[test]
    fn panel_sits_above_the_input_and_status_shows_cost_split() {
        let s = with_workers();
        for (w, h) in [(80u16, 24u16), (120, 30), (50, 20)] {
            let out = dump(&s, w, h);
            let rows: Vec<&str> = out.lines().collect();
            let hdr = rows
                .iter()
                .position(|r| r.contains("⟡ orchestrator"))
                .unwrap_or_else(|| panic!("{out}"));
            let input = rows.iter().position(|r| r.starts_with('┌')).unwrap();
            assert!(hdr < input && input - hdr >= 3, "{out}");
            assert!(
                rows[hdr + 1].contains("├─") && rows[hdr + 1].contains("explore"),
                "{out}"
            );
            assert!(
                rows[hdr + 2].contains("└─")
                    && rows[hdr + 2].contains("✓")
                    && rows[hdr + 2].contains("all done"),
                "{out}"
            );
            assert!(rows
                .iter()
                .all(|r| unicode_width::UnicodeWidthStr::width(*r) <= w as usize));
        }
        let out = dump(&s, 120, 30);
        assert!(
            out.contains("⟡ 1 running")
                && out.contains("orch $0.42 · workers $0.06 · saved ≈ $0.31"),
            "{out}"
        );
    }

    #[test]
    fn status_line_hides_zero_cost_and_unknown_saved() {
        let mut s = ChatState::default();
        assert!(!status_line(&s).contains("orch"));
        s.agents.cost_update(0.0, 0.0, Some(0.0));
        assert!(!status_line(&s).contains("orch"));
        s.agents.cost_update(0.5, 0.25, None);
        let l = status_line(&s);
        assert!(
            l.contains("orch $0.50 · workers $0.25") && !l.contains("saved"),
            "{l}"
        );
    }

    #[test]
    fn short_terminal_collapses_the_panel_to_one_line() {
        let s = with_workers();
        let out = dump(&s, 80, 9);
        assert!(out.contains("⟡ 2 agents · 1 running"), "{out}");
        assert!(!out.contains("├─ ") && !out.contains("└─ "), "{out}");
        // and a tiny one drops it entirely instead of overflowing
        let out = dump(&s, 80, 6);
        assert!(!out.contains("⟡ orchestrator"), "{out}");
    }

    #[test]
    fn no_panel_without_workers() {
        let out = dump(&ChatState::default(), 80, 20);
        assert!(!out.contains("⟡"), "{out}");
    }

    #[test]
    fn many_workers_show_plus_n_more() {
        use pipishrimp_protocol::AgentRole;
        let mut s = ChatState::default();
        for i in 1..=10 {
            s.agents.started(
                &format!("a{i}"),
                &format!("w{i}"),
                AgentRole::General,
                "m",
                "t",
            );
        }
        let out = dump(&s, 100, 30);
        assert!(out.contains("+4 more"), "{out}");
    }

    #[test]
    fn spawn_and_finish_notices_in_the_transcript() {
        let mut s = with_workers();
        s.blocks.clear();
        s.agents.reset();
        use pipishrimp_protocol::{AgentRole, AgentStatus, Event, EventEnvelope};
        let env = |e| EventEnvelope {
            session_id: "s1".into(),
            turn_id: None,
            seq: 1,
            event: e,
        };
        s.apply_event(env(Event::AgentStarted {
            agent_id: "a1".into(),
            parent_session_id: "s1".into(),
            agent_session_id: "w1".into(),
            role: AgentRole::Explore,
            model: "m".into(),
            task: "find the auth code\nand more".into(),
        }));
        s.apply_event(env(Event::AgentFinished {
            agent_id: "a1".into(),
            status: AgentStatus::Done,
            summary: "found it".into(),
            usage: None,
            cost_usd: Some(0.001),
            elapsed_ms: 4200,
        }));
        let out = dump(&s, 80, 20);
        assert!(
            out.contains("↳ spawned explore agent a1: find the auth code"),
            "{out}"
        );
        assert!(
            out.contains("✓ a1 finished (4.2s, $0.001): found it"),
            "{out}"
        );
        assert!(!out.contains("and more"));
    }

    #[test]
    fn worker_transcript_overlay() {
        use pipishrimp_protocol::{Event, EventEnvelope, ToolCall};
        let mut s = with_workers();
        let wenv = |e| EventEnvelope {
            session_id: "w1".into(),
            turn_id: None,
            seq: 1,
            event: e,
        };
        s.apply_event(wenv(Event::TextDelta {
            content: "looking at **auth**".into(),
        }));
        s.apply_event(wenv(Event::ToolCall {
            tool: ToolCall {
                id: "c1".into(),
                name: "grep_search".into(),
                arguments: r#"{"pattern":"login"}"#.into(),
            },
        }));
        s.apply_event(wenv(Event::ToolResult {
            id: "c1".into(),
            content: "src/a.rs:1".into(),
            is_error: false,
        }));
        // worker events never leak into the main transcript
        assert!(s.blocks.is_empty());
        s.agents.view = Some("a1".into());
        let out = dump(&s, 70, 14);
        let first = out.lines().next().unwrap();
        assert!(
            first.contains("◆ explore · claude-haiku-5-5 · ") && first.contains("running"),
            "{out}"
        );
        assert!(
            out.contains("looking at") && !out.contains("**") && out.contains("✓ grep_search"),
            "{out}"
        );
        assert!(
            out.contains("Esc back") && !out.contains("message ("),
            "{out}"
        );
        // finished worker shows its summary
        s.agents.view = Some("a2".into());
        let out = dump(&s, 70, 14);
        assert!(
            out.contains("done 9s")
                && out.contains("── summary ──")
                && out
                    .replace(" ", "")
                    .contains("all done".replace(" ", "").as_str()),
            "{out}"
        );
    }

    #[test]
    fn offer_bar_replaces_the_input_cursor_and_shows_the_keys() {
        use super::super::offer::{Offer, OfferPhase};
        let mut s = ChatState {
            offer: Some(Offer {
                plugin: "docs-skills".into(),
                command: "review".into(),
                input: "/review x".into(),
                phase: OfferPhase::Ask,
            }),
            ..Default::default()
        };
        let d = dump(&s, 90, 14);
        assert!(
            d.contains("plugin")
                && d.contains("Install the \"docs-skills\" plugin to get /review?"),
            "{d}"
        );
        assert!(
            d.contains("y: fetch details") && d.contains("n / Esc / Enter"),
            "{d}"
        );
        // while fetching there is no bar
        s.offer.as_mut().unwrap().phase = OfferPhase::Fetching;
        let d = dump(&s, 90, 14);
        assert!(!d.contains("y: fetch details"), "{d}");
    }

    /// Random screens at odd terminal sizes (down to 1x1): drawing never panics. Layout code is
    /// where unsigned underflows hide.
    #[test]
    fn random_screens_at_odd_sizes_never_panic() {
        const TEXTS: &[&str] = &[
            "",
            "hi",
            "a much longer line that has to wrap more than once on a narrow terminal",
            "中文字符串很长很长很长很长很长很长",
            "😀😀😀 emoji \u{200d} zero-width \u{0301}",
            "line one\nline two\n\nline four",
            "```rs\nfn main() {}\n```\n- a\n- b\n1. x\n> q\n# H\n**b** `c`",
            "\u{1b}[31mansi\u{1b}[0m \0 \t tab",
        ];
        let mut seed: u64 = 0x1234_5678_9abc_def1;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let sizes: &[(u16, u16)] = &[
            (1, 1),
            (2, 2),
            (3, 1),
            (1, 5),
            (5, 3),
            (10, 4),
            (20, 6),
            (40, 10),
            (80, 24),
            (200, 50),
        ];
        for round in 0..120 {
            let mut s = ChatState::default();
            for _ in 0..(next() % 8) {
                let t = TEXTS[(next() % TEXTS.len() as u64) as usize].to_string();
                s.blocks.push(match next() % 7 {
                    0 => Block::User(t),
                    1 => Block::Assistant(t),
                    2 => Block::Reasoning(t),
                    3 => Block::Notice(t),
                    4 => Block::Error(t),
                    5 => Block::Tool {
                        id: "1".into(),
                        name: "execute_command".into(),
                        args: format!("{{\"command\":{:?}}}", t),
                        result: (next() % 2 == 0).then(|| (t.clone(), next() % 2 == 0)),
                        collapsed: next() % 2 == 0,
                    },
                    _ => Block::Agent {
                        status: None,
                        text: t,
                    },
                });
            }
            s.input.set(TEXTS[(next() % TEXTS.len() as u64) as usize]);
            if next() % 3 == 0 {
                s.input.set("/m");
            }
            s.sync_menu();
            s.busy = next() % 2 == 0;
            s.usage.input_tokens = next() % 5000;
            s.usage.model = (next() % 2 == 0).then(|| "claude-x".to_string());
            s.session_id = (next() % 2 == 0).then(|| "abcdef0123456789".to_string());
            if next() % 4 == 0 {
                s.pending = Some(super::super::state::PendingPermission {
                    request_id: "p".into(),
                    tool: ToolCall {
                        id: "c".into(),
                        name: ["rm", "execute_command", "write_file"][(next() % 3) as usize].into(),
                        arguments: "{\"command\":\"rm -rf x\"}".into(),
                    },
                    risk: RiskLevel::High,
                });
            }
            s.scroll.set((next() % 40) as usize);
            for &(w, h) in sizes {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    term(&s, w, h);
                }))
                .map_err(|_| {
                    panic!(
                        "draw panicked: round {round} size {w}x{h} input {:?} blocks {:?}",
                        s.input.text(),
                        s.blocks
                    )
                });
            }
        }
    }

    /// Model, tool and user text can carry terminal control sequences (`ESC ] 52` writes the
    /// clipboard, `ESC [ 2 J` clears the screen). Nothing of the kind may reach the terminal: every
    /// cell of the drawn screen is free of control characters.
    #[test]
    fn terminal_escape_sequences_in_text_never_reach_the_screen() {
        let evil = "before \u{1b}]52;c;aGVsbG8=\u{7} mid \u{1b}[2J\u{1b}[31m red \u{9b}31m \u{8}\u{8} after\r\u{0}";
        let mut s = ChatState::default();
        s.blocks.push(Block::User(evil.into()));
        s.blocks.push(Block::Assistant(evil.into()));
        s.blocks.push(Block::Reasoning(evil.into()));
        s.blocks.push(Block::Notice(evil.into()));
        s.blocks.push(Block::Error(evil.into()));
        s.blocks.push(tool(
            "execute_command",
            &format!("{{\"command\":{evil:?}}}"),
            Some((evil, false)),
        ));
        s.blocks.push(Block::Agent {
            status: None,
            text: evil.into(),
        });
        s.input.set(evil);
        s.session_id = Some(evil.into());
        s.usage.model = Some(evil.into());
        for (w, h) in [(80u16, 24u16), (20, 8)] {
            let t = term(&s, w, h);
            let buf = t.backend().buffer().clone();
            for y in 0..buf.area.height {
                for x in 0..buf.area.width {
                    let sym = buf[(x, y)].symbol();
                    assert!(
                        !sym.chars().any(|c| c.is_control()),
                        "control character {sym:?} on screen at ({x},{y}) size {w}x{h}"
                    );
                }
            }
        }
    }
}
