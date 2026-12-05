//! Orchestrator UI: the agents panel above the input and the full-screen worker transcript.
//!
//! ```text
//!  ⟡ orchestrator · claude-opus-5-5 · 3 agents · 2 running · $0.0123
//!  ├─ ⠋ explore  haiku-5-5   12s  1.2k↑ 340↓ $0.0042  reading src/auth/mod.rs
//!  ├─ ✓ code     sonnet-5-5  31s  8.1k↑ 2.0k↓ $0.0210  added the --version flag
//!  └─ ✗ review   haiku-5-5    9s  2.2k↑ 120↓ $0.0011  2 tests failed
//! ```

use pipishrimp_protocol::{AgentActivityKind, AgentRole, AgentStatus};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use unicode_width::UnicodeWidthChar;

use super::agents::{first_line, fmt_elapsed, fmt_usage, fmt_usd, role_name, short_model, Worker};
use super::graph::{render_graph, GraphNode};
use super::markdown;
use super::render::{scrollback_lines, spinner};
use super::state::ChatState;
use super::tools::truncate;

/// Most rows the panel may take (header + workers + footer).
pub const PANEL_MAX_ROWS: usize = 8;
const ROLE_W: usize = 7;
/// Longest name column when workers have profile names.
const LABEL_MAX: usize = 12;
/// Narrowest activity column worth showing next to the optional columns.
const MIN_ACTIVITY: usize = 14;
const MODEL_MAX: usize = 14;

fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

pub fn role_color(r: AgentRole) -> Color {
    match r {
        AgentRole::Explore => Color::Cyan,
        AgentRole::Code => Color::Magenta,
        AgentRole::Review => Color::Yellow,
        AgentRole::General => Color::Gray,
    }
}

/// Status glyph and its style; `phase` desynchronises the spinners of parallel workers.
pub fn status_glyph(w: &Worker, tick: u64, phase: u64) -> (&'static str, Style) {
    match w.status {
        AgentStatus::Running if w.cancelling => (spinner(tick + phase), dim()),
        AgentStatus::Running => (spinner(tick + phase), Style::default().fg(Color::Yellow)),
        AgentStatus::Done => ("✓", Style::default().fg(Color::Green)),
        AgentStatus::Failed => ("✗", Style::default().fg(Color::Red)),
        AgentStatus::Cancelled => ("⊘", dim()),
        AgentStatus::TimedOut => ("⏱", Style::default().fg(Color::Yellow)),
    }
}

fn status_word(s: AgentStatus) -> &'static str {
    match s {
        AgentStatus::Running => "running",
        AgentStatus::Done => "done",
        AgentStatus::Failed => "failed",
        AgentStatus::Cancelled => "cancelled",
        AgentStatus::TimedOut => "timed out",
    }
}

fn cw(s: &str) -> usize {
    s.chars().map(|c| c.width().unwrap_or(0)).sum()
}

fn pad_right(s: &str, w: usize) -> String {
    let n = cw(s);
    format!("{s}{}", " ".repeat(w.saturating_sub(n)))
}

fn pad_left(s: &str, w: usize) -> String {
    let n = cw(s);
    format!("{}{s}", " ".repeat(w.saturating_sub(n)))
}

/// Cut a line to `width` display columns (never splits a wide char).
pub fn clip_line(line: Line<'static>, width: usize) -> Line<'static> {
    let mut left = width;
    let mut spans = Vec::new();
    for sp in line.spans {
        if left == 0 {
            break;
        }
        let w = cw(&sp.content);
        if w <= left {
            left -= w;
            spans.push(sp);
        } else {
            let mut t = String::new();
            let mut used = 0;
            for c in sp.content.chars() {
                let n = c.width().unwrap_or(0);
                if used + n > left {
                    break;
                }
                t.push(c);
                used += n;
            }
            spans.push(Span::styled(t, sp.style));
            break;
        }
    }
    Line::from(spans)
}

fn total_cost(s: &ChatState) -> f64 {
    match s.agents.cost {
        Some(c) => c.orchestrator_usd + c.workers_usd,
        None => s.agents.workers.iter().filter_map(|w| w.cost_usd).sum(),
    }
}

fn orchestrator_model(s: &ChatState) -> Option<String> {
    s.agents
        .cfg
        .orchestrator_model
        .clone()
        .or_else(|| s.model.clone())
        .or_else(|| s.usage.model.clone())
}

fn counts(s: &ChatState) -> String {
    let n = s.agents.workers.len();
    let r = s.agents.running_count();
    let mut out = format!("{n} agent{}", if n == 1 { "" } else { "s" });
    if r > 0 {
        out.push_str(&format!(" · {r} running"));
    }
    let c = total_cost(s);
    if c > 0.0 {
        out.push_str(&format!(" · {}", fmt_usd(c)));
    }
    out
}

fn single_line(s: &ChatState, width: usize) -> Line<'static> {
    let r = s.agents.running_count();
    let accent = if r > 0 { Color::Yellow } else { Color::Cyan };
    let mut spans = vec![
        Span::styled(
            " ⟡ ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(counts(s), Style::default().fg(accent)),
    ];
    spans.push(Span::styled(
        if s.agents.focused {
            "   Space expands · Esc leaves"
        } else {
            "   Ctrl-G to expand"
        },
        dim(),
    ));
    clip_line(Line::from(spans), width)
}

fn header(s: &ChatState, width: usize) -> Line<'static> {
    let model = orchestrator_model(s)
        .map(|m| format!(" · {m}"))
        .unwrap_or_default();
    let bold = if s.agents.focused {
        Modifier::BOLD
    } else {
        Modifier::empty()
    };
    clip_line(
        Line::from(vec![
            Span::styled(
                " ⟡ ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "orchestrator",
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(model, dim()),
            Span::styled(format!(" · {}", counts(s)), dim().add_modifier(bold)),
        ]),
        width,
    )
}

struct Cols {
    /// Width of the name column: the role name, or a profile name (up to `LABEL_MAX`).
    label: usize,
    model: usize,
    elapsed: usize,
    tokens: usize,
    cost: usize,
}

/// Which optional columns fit next to a usable activity column.
fn plan_columns(ws: &[&Worker], width: usize) -> (Cols, usize) {
    let label = ws
        .iter()
        .map(|w| cw(w.label()))
        .max()
        .unwrap_or(0)
        .clamp(ROLE_W, LABEL_MAX);
    let fixed = 1 + 3 + 2 + label + 1;
    let mut rem = width.saturating_sub(fixed);
    let max_of = |f: &dyn Fn(&Worker) -> String| ws.iter().map(|w| cw(&f(w))).max().unwrap_or(0);
    let want_elapsed = max_of(&|w| fmt_elapsed(w.elapsed_ms(), false)).max(3);
    let want_cost = max_of(&|w| w.cost_usd.map(fmt_usd).unwrap_or_default());
    let want_model = max_of(&|w| truncate(&short_model(&w.model), MODEL_MAX)).min(MODEL_MAX);
    let want_tokens = max_of(&|w| w.usage.as_ref().map(fmt_usage).unwrap_or_default());
    let mut cols = Cols {
        label,
        model: 0,
        elapsed: 0,
        tokens: 0,
        cost: 0,
    };
    let mut take = |want: usize, slot: &mut usize| {
        if want > 0 && rem >= want + 1 + MIN_ACTIVITY {
            *slot = want;
            rem -= want + 1;
        }
    };
    take(want_elapsed, &mut cols.elapsed);
    take(want_cost, &mut cols.cost);
    take(want_model, &mut cols.model);
    take(want_tokens, &mut cols.tokens);
    (cols, rem)
}

fn activity(w: &Worker) -> (String, Style) {
    if w.running() {
        return match &w.last_activity {
            Some((kind, t)) => {
                let st = match kind {
                    AgentActivityKind::Tool => dim(),
                    AgentActivityKind::Text => dim().add_modifier(Modifier::ITALIC),
                    AgentActivityKind::Status => dim(),
                };
                (t.clone(), st)
            }
            None => ("starting…".into(), dim()),
        };
    }
    let text = w
        .summary
        .as_deref()
        .map(first_line)
        .filter(|t| !t.is_empty());
    let text = text
        .map(str::to_string)
        .unwrap_or_else(|| status_word(w.status).to_string());
    let st = match w.status {
        AgentStatus::Failed => Style::default().fg(Color::Red).add_modifier(Modifier::DIM),
        AgentStatus::TimedOut => Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::DIM),
        _ => dim(),
    };
    (text, st)
}

#[allow(clippy::too_many_arguments)]
fn worker_row(
    w: &Worker,
    branch: &str,
    selected: bool,
    cols: &Cols,
    act_w: usize,
    mw: usize,
    tick: u64,
    phase: u64,
    width: usize,
) -> Line<'static> {
    let (glyph, gst) = status_glyph(w, tick, phase);
    let bold = if selected {
        Modifier::BOLD
    } else {
        Modifier::empty()
    };
    let mut spans = vec![
        Span::styled(
            if selected { "▸" } else { " " },
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("{branch} "), dim()),
        Span::styled(format!("{glyph} "), gst),
        Span::styled(
            pad_right(&truncate(w.label(), cols.label), cols.label),
            Style::default()
                .fg(role_color(w.role))
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];
    if cols.model > 0 {
        let m = truncate(&short_model(&w.model), mw);
        spans.push(Span::styled(
            format!("{} ", pad_right(&m, cols.model)),
            dim().add_modifier(bold),
        ));
    }
    if cols.elapsed > 0 {
        let e = fmt_elapsed(w.elapsed_ms(), false);
        spans.push(Span::styled(
            format!("{} ", pad_left(&e, cols.elapsed)),
            Style::default().add_modifier(bold),
        ));
    }
    if cols.tokens > 0 {
        let t = w.usage.as_ref().map(fmt_usage).unwrap_or_default();
        spans.push(Span::styled(
            format!("{} ", pad_left(&t, cols.tokens)),
            dim(),
        ));
    }
    if cols.cost > 0 {
        let c = w.cost_usd.map(fmt_usd).unwrap_or_default();
        spans.push(Span::styled(format!("{} ", pad_left(&c, cols.cost)), dim()));
    }
    if act_w >= MIN_ACTIVITY {
        let (t, st) = activity(w);
        spans.push(Span::styled(truncate(&t, act_w), st.add_modifier(bold)));
    }
    clip_line(Line::from(spans), width)
}

fn hint(width: usize) -> &'static str {
    // The long hint is 79 columns and the footer indents it by up to 5.
    if width >= 86 {
        "↑↓ select · Enter transcript · x cancel · v list/graph · Space fold · Esc leave"
    } else if width >= 44 {
        "↑↓ · Enter open · x cancel · Esc"
    } else {
        "Enter · x · Esc"
    }
}

/// Header + fan-out graph (+ hint when focused); `None` falls back to the list.
fn graph_lines(s: &ChatState, width: usize, max_rows: usize) -> Option<Vec<Line<'static>>> {
    let a = &s.agents;
    if a.list_view || width > u16::MAX as usize {
        return None;
    }
    let focused = a.focused;
    let rows = max_rows.saturating_sub(1 + usize::from(focused));
    let nodes: Vec<GraphNode> = a
        .workers
        .iter()
        .enumerate()
        .map(|(i, w)| GraphNode {
            role: w.role,
            label: w.label().to_string(),
            status: w.status,
            cancelling: w.cancelling,
            task: first_line(&w.task).to_string(),
            elapsed: fmt_elapsed(w.elapsed_ms(), false),
            activity: activity_text(w),
            age_ms: if w.base_ms == 0 {
                w.started.elapsed().as_millis() as u64
            } else {
                u64::MAX
            },
            selected: focused && i == a.selected,
        })
        .collect();
    let g = render_graph(&nodes, s.tick, width as u16, rows as u16);
    if g.is_empty() {
        return None;
    }
    let mut lines = vec![header(s, width)];
    lines.extend(g);
    if focused {
        lines.push(clip_line(
            Line::from(Span::styled(
                format!("   {}", hint(width)),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::DIM),
            )),
            width,
        ));
    }
    Some(lines)
}

fn activity_text(w: &Worker) -> Option<String> {
    let (t, _) = activity(w);
    Some(t).filter(|t| !t.is_empty())
}

/// The panel as lines (at most `max_rows`, never wider than `width`); empty when it is not shown.
pub fn panel_lines(s: &ChatState, width: usize, max_rows: usize) -> Vec<Line<'static>> {
    let a = &s.agents;
    if !a.panel_visible() || max_rows == 0 || width < 8 {
        return vec![];
    }
    if a.collapsed || max_rows < 3 {
        return vec![single_line(s, width)];
    }
    if let Some(lines) = graph_lines(s, width, max_rows) {
        return lines;
    }
    let n = a.workers.len();
    let avail = max_rows - 1; // header
    let focused = a.focused;
    let (slots, footer) = if !focused && n <= avail {
        (n, false)
    } else if n < avail {
        (n, true)
    } else {
        (avail - 1, true)
    };
    if slots < 2 && n >= 2 {
        return vec![single_line(s, width)];
    }
    let more = n - slots;
    let start = if focused {
        (a.selected + 1).saturating_sub(slots).min(n - slots)
    } else {
        a.workers
            .iter()
            .position(|w| w.running())
            .unwrap_or(n - slots)
            .min(n - slots)
    };
    let shown: Vec<&Worker> = a.workers[start..start + slots].iter().collect();
    let (cols, act_w) = plan_columns(&shown, width);
    let mut lines = vec![header(s, width)];
    for (i, w) in shown.iter().enumerate() {
        let last = more == 0 && i + 1 == shown.len();
        let branch = if last { "└─" } else { "├─" };
        let idx = start + i;
        lines.push(worker_row(
            w,
            branch,
            focused && idx == a.selected,
            &cols,
            act_w,
            cols.model,
            s.tick,
            idx as u64 * 3,
            width,
        ));
    }
    if footer {
        let mut spans = Vec::new();
        if more > 0 {
            spans.push(Span::styled(format!(" └─ +{more} more"), dim()));
            if focused {
                spans.push(Span::styled(" · ", dim()));
            }
        } else {
            spans.push(Span::raw("     "));
        }
        if focused {
            spans.push(Span::styled(
                hint(width),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::DIM),
            ));
        }
        lines.push(clip_line(Line::from(spans), width));
    }
    lines
}

/// Rows the panel wants on a screen with `space` spare rows.
pub fn panel_rows_for(s: &ChatState, width: usize, space: usize) -> Vec<Line<'static>> {
    panel_lines(s, width, space.min(PANEL_MAX_ROWS))
}

fn view_status(w: &Worker) -> String {
    format!(
        "{} {}",
        status_word(w.status),
        fmt_elapsed(w.elapsed_ms(), false)
    )
}

/// Full-area, read-only live transcript of the worker `agents.view` points at.
pub fn draw_worker_view(f: &mut Frame, s: &ChatState) {
    let area = f.area();
    let Some(w) = s.agents.viewed() else { return };
    let width = area.width as usize;
    let (glyph, gst) = status_glyph(w, s.tick, 0);

    let mut head = vec![
        Span::styled(
            " ◆ ",
            Style::default()
                .fg(role_color(w.role))
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            w.label().to_string(),
            Style::default()
                .fg(role_color(w.role))
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            w.profile
                .as_ref()
                .map(|_| format!(" ({})", role_name(w.role)))
                .unwrap_or_default(),
            dim(),
        ),
        Span::styled(format!(" · {}", w.model), dim()),
        Span::raw(" · "),
        Span::styled(format!("{glyph} "), gst),
        Span::styled(view_status(w), gst),
    ];
    let mut extra = Vec::new();
    if let Some(u) = &w.usage {
        extra.push(fmt_usage(u));
    }
    if let Some(c) = w.cost_usd {
        extra.push(fmt_usd(c));
    }
    if !extra.is_empty() {
        head.push(Span::styled(format!(" · {}", extra.join(" · ")), dim()));
    }
    let task = format!(
        " {} {}",
        w.id,
        truncate(first_line(&w.task), width.saturating_sub(6).max(8))
    );

    let mut lines = scrollback_lines(&w.transcript.blocks, width, s.tick, w.running());
    if let Some(sum) = w
        .summary
        .as_deref()
        .filter(|t| !t.trim().is_empty() && !w.running())
    {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(" ── summary ──", dim())));
        for mut l in markdown::render(sum, width.saturating_sub(2)) {
            l.spans.insert(0, Span::raw("  "));
            lines.push(l);
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            if w.running() {
                "  waiting for output…"
            } else {
                "  (no output)"
            },
            dim(),
        )));
    }

    let [head_area, task_area, body_area, foot_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas::<4>(area);
    f.render_widget(
        Paragraph::new(clip_line(Line::from(head), width)),
        head_area,
    );
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(task, dim()))),
        task_area,
    );

    let h = body_area.height as usize;
    let total = lines.len();
    let a = &s.agents;
    a.view_h.set(h);
    a.view_total.set(total);
    let mut scroll = a.view_scroll.get();
    scroll = scroll.min(total.saturating_sub(h));
    a.view_scroll.set(scroll);
    let end = total - scroll;
    let start = end.saturating_sub(h);
    let shown: Vec<Line<'static>> = lines[start..end].to_vec();
    f.render_widget(
        Paragraph::new(shown),
        Rect::new(body_area.x, body_area.y, body_area.width, body_area.height),
    );

    let follow = if scroll > 0 {
        format!("↓ {scroll} newer · End follows")
    } else {
        "following".to_string()
    };
    let foot = format!(
        " Esc back · ↑↓ PgUp/PgDn scroll · ←→ switch · t tools{} · {follow}",
        if w.running() { " · x cancel" } else { "" }
    );
    f.render_widget(
        Paragraph::new(Line::from(foot)).style(Style::default().add_modifier(Modifier::REVERSED)),
        foot_area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use pipishrimp_protocol::TokenUsage;

    fn text(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn state(n: usize) -> ChatState {
        let mut s = ChatState::default();
        s.agents.list_view = true;
        for i in 1..=n {
            s.agents.started(
                &format!("a{i}"),
                &format!("w{i}"),
                AgentRole::Explore,
                "claude-haiku-5-5",
                "task",
            );
        }
        s
    }

    #[test]
    fn clip_never_splits_wide_chars() {
        let l = Line::from(vec![Span::raw("ab"), Span::raw("日本語")]);
        assert_eq!(text(&clip_line(l.clone(), 6)), "ab日本");
        assert_eq!(text(&clip_line(l.clone(), 5)), "ab日");
        assert_eq!(text(&clip_line(l.clone(), 4)), "ab日");
        assert_eq!(text(&clip_line(l, 100)), "ab日本語");
    }

    #[test]
    fn hidden_without_workers_or_when_toggled() {
        let mut s = ChatState::default();
        assert!(panel_lines(&s, 80, 8).is_empty());
        s.agents.started("a1", "w1", AgentRole::Code, "m", "t");
        assert!(!panel_lines(&s, 80, 8).is_empty());
        s.agents.hidden = true;
        assert!(panel_lines(&s, 80, 8).is_empty());
    }

    #[test]
    fn rows_for_each_status() {
        let mut s = state(0);
        s.model = Some("claude-opus-5-5".into());
        s.agents
            .started("a1", "w1", AgentRole::Explore, "claude-haiku-5-5", "t");
        s.agents
            .started("a2", "w2", AgentRole::Code, "claude-sonnet-5-5", "t");
        s.agents
            .started("a3", "w3", AgentRole::Review, "claude-haiku-5-5", "t");
        s.agents.started("a4", "w4", AgentRole::General, "m", "t");
        s.agents.started("a5", "w5", AgentRole::General, "m", "t");
        s.agents
            .activity("a1", AgentActivityKind::Tool, "reading src/main.rs");
        s.agents.workers[0].base_ms = 12_000;
        let u = TokenUsage {
            input_tokens: 1234,
            output_tokens: 340,
            model: None,
            ..Default::default()
        };
        s.agents.finished(
            "a2",
            AgentStatus::Done,
            "added the flag",
            Some(u),
            Some(0.0042),
            31_000,
        );
        s.agents.finished(
            "a3",
            AgentStatus::Failed,
            "2 tests failed",
            None,
            None,
            9_000,
        );
        s.agents
            .finished("a4", AgentStatus::Cancelled, "", None, None, 3_000);
        s.agents
            .finished("a5", AgentStatus::TimedOut, "", None, None, 600_000);
        let rows: Vec<String> = panel_lines(&s, 100, 8).iter().map(text).collect();
        assert_eq!(rows.len(), 6, "{rows:#?}");
        assert!(
            rows[0].contains("⟡ orchestrator · claude-opus-5-5")
                && rows[0].contains("5 agents · 1 running"),
            "{}",
            rows[0]
        );
        assert!(
            rows[1].contains("├─")
                && rows[1].contains(SPIN)
                && rows[1].contains("explore")
                && rows[1].contains("12s"),
            "{}",
            rows[1]
        );
        assert!(
            rows[1].contains("reading src/main.rs") && rows[1].contains("haiku-5-5"),
            "{}",
            rows[1]
        );
        assert!(
            rows[2].contains("✓") && rows[2].contains("code") && rows[2].contains("31s"),
            "{}",
            rows[2]
        );
        assert!(
            rows[2].contains("1.2k↑ 340↓")
                && rows[2].contains("$0.0042")
                && rows[2].contains("added the flag"),
            "{}",
            rows[2]
        );
        assert!(
            rows[3].contains("✗") && rows[3].contains("2 tests failed"),
            "{}",
            rows[3]
        );
        assert!(
            rows[4].contains("⊘") && rows[4].contains("cancelled"),
            "{}",
            rows[4]
        );
        assert!(
            rows[5].contains("└─") && rows[5].contains("⏱") && rows[5].contains("10m00s"),
            "{}",
            rows[5]
        );
    }

    const SPIN: &str = "⠋";

    #[test]
    fn never_wider_than_the_terminal() {
        let mut s = state(0);
        s.agents.started(
            "a1",
            "w1",
            AgentRole::Code,
            "claude-sonnet-5-5-20250929",
            "t",
        );
        s.agents
            .started("a2", "w2", AgentRole::Review, "模型名称很长的模型", "t");
        s.agents.activity(
            "a1",
            AgentActivityKind::Text,
            "正在读取很长的文件路径并且分析其中的内容 and then some more text",
        );
        let u = TokenUsage {
            input_tokens: 123_456,
            output_tokens: 7_890,
            model: None,
            ..Default::default()
        };
        s.agents.finished(
            "a2",
            AgentStatus::Done,
            "完成了，一切正常 ✓ done",
            Some(u),
            Some(1.5),
            3_725_000,
        );
        for w in [9, 12, 20, 30, 40, 60, 80, 120, 200] {
            for rows in [1, 2, 3, 8] {
                for focused in [false, true] {
                    s.agents.focused = focused;
                    for l in panel_lines(&s, w, rows) {
                        assert!(cw(&text(&l)) <= w, "w={w} rows={rows}: {:?}", text(&l));
                    }
                    assert!(panel_lines(&s, w, rows).len() <= rows);
                }
            }
        }
    }

    #[test]
    fn narrow_drops_columns_but_keeps_role_and_activity() {
        let mut s = state(0);
        s.agents
            .started("a1", "w1", AgentRole::Explore, "claude-haiku-5-5", "t");
        s.agents
            .activity("a1", AgentActivityKind::Tool, "grep fn main");
        let u = TokenUsage {
            input_tokens: 5000,
            output_tokens: 900,
            model: None,
            ..Default::default()
        };
        s.agents.workers[0].usage = Some(u);
        s.agents.workers[0].cost_usd = Some(0.0123);
        let wide = text(&panel_lines(&s, 120, 8)[1]);
        assert!(
            wide.contains("5.0k↑ 900↓") && wide.contains("$0.01") && wide.contains("haiku-5-5")
        );
        let narrow = text(&panel_lines(&s, 44, 8)[1]);
        assert!(
            !narrow.contains("↑") && narrow.contains("explore") && narrow.contains("grep fn main"),
            "{narrow}"
        );
    }

    #[test]
    fn collapses_when_short_and_when_folded() {
        let mut s = state(3);
        s.agents
            .finished("a1", AgentStatus::Done, "x", None, Some(0.004), 1000);
        s.agents.cost_update(0.0, 0.006, None);
        let one = panel_lines(&s, 80, 2);
        assert_eq!(one.len(), 1);
        let t = text(&one[0]);
        assert!(t.contains("⟡ 3 agents · 2 running · $0.006"), "{t}");
        s.agents.collapsed = true;
        assert_eq!(panel_lines(&s, 80, 8).len(), 1);
        assert!(panel_lines(&s, 80, 0).is_empty());
    }

    #[test]
    fn plus_n_more_and_selection_window() {
        let mut s = state(12);
        let rows = panel_lines(&s, 90, 8);
        assert_eq!(rows.len(), 8);
        let last = text(&rows[7]);
        assert!(last.contains("└─ +6 more"), "{last}");
        assert!(rows[1..7].iter().all(|r| text(r).contains("├─")));
        // focus on the last worker scrolls the window to it and shows the hint
        s.agents.focused = true;
        s.agents.selected = 11;
        let rows: Vec<String> = panel_lines(&s, 90, 8).iter().map(text).collect();
        assert!(
            rows[6].contains("▸") && rows[6].contains("explore"),
            "{rows:#?}"
        );
        assert!(
            rows[7].contains("+6 more") && rows[7].contains("Enter transcript"),
            "{}",
            rows[7]
        );
        // a handful of workers fit; the hint gets its own line only when focused
        let mut few = state(3);
        assert_eq!(panel_lines(&few, 90, 8).len(), 4);
        few.agents.focused = true;
        let r: Vec<String> = panel_lines(&few, 90, 8).iter().map(text).collect();
        assert_eq!(r.len(), 5);
        assert!(r[3].contains("└─") && r[4].contains("Esc leave"), "{r:#?}");
    }

    #[test]
    fn unfocused_window_prefers_running_workers() {
        let mut s = state(10);
        for i in 1..=7 {
            s.agents
                .finished(&format!("a{i}"), AgentStatus::Done, "ok", None, None, 1);
        }
        let rows: Vec<String> = panel_lines(&s, 90, 8).iter().map(text).collect();
        // first running worker is a8 and it is within the window; a1 is not
        assert!(rows.iter().any(|r| r.contains("starting…")), "{rows:#?}");
        assert!(rows.last().unwrap().contains("more"));
    }

    fn graph_state(n: usize) -> ChatState {
        let mut s = state(n);
        s.agents.list_view = false;
        for w in &mut s.agents.workers {
            w.base_ms = 5_000; // not a fresh spawn: no draw-in animation
        }
        s
    }

    #[test]
    fn graph_is_the_default_expanded_view() {
        let mut s = graph_state(3);
        let rows: Vec<String> = panel_lines(&s, 80, 8).iter().map(text).collect();
        assert_eq!(rows.len(), 4, "{rows:#?}");
        assert!(rows[0].contains("orchestrator"));
        assert!(rows[1].contains('╭') && rows[2].contains("◉ main") && rows[3].contains('╰'));
        assert!(rows.iter().all(|r| cw(r) <= 80));
        // narrow terminals and the `v` toggle give the list back
        let narrow: Vec<String> = panel_lines(&s, 40, 8).iter().map(text).collect();
        assert!(narrow.iter().all(|r| !r.contains("◉ main")));
        s.agents.list_view = true;
        let list: Vec<String> = panel_lines(&s, 80, 8).iter().map(text).collect();
        assert!(list[1].contains("├─") && !list.iter().any(|r| r.contains("◉ main")));
    }

    #[test]
    fn graph_shows_selection_hint_and_collapses() {
        let mut s = graph_state(10);
        s.agents.focused = true;
        s.agents.selected = 9;
        let rows: Vec<String> = panel_lines(&s, 90, 8).iter().map(text).collect();
        assert_eq!(rows.len(), 8, "{rows:#?}");
        assert!(rows.iter().any(|r| r.contains('▸')), "{rows:#?}");
        assert!(rows[6].contains("+") && rows[6].contains("more"));
        assert!(rows[7].contains("v list/graph"));
        s.agents.collapsed = true;
        assert_eq!(panel_lines(&s, 90, 8).len(), 1);
    }
}
