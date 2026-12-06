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

use super::agents::{
    first_line, fmt_elapsed, fmt_usage, fmt_usd, role_name, short_model, Hit, Sel, Worker,
};
use super::graph::{render_graph_rows, GraphNode, MAIN_W};
use super::markdown;
use super::render::{scrollback_lines, spinner};
use super::slots::{Item, Slot};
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
    if n == 0 {
        return "idle".into();
    }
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
        } else if r > 0 {
            "   Ctrl-G to watch live"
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
    let mut spans = vec![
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
    ];
    if watch_hint_shown(s) {
        spans.push(Span::styled(format!(" · {WATCH_HINT}"), dim()));
    }
    clip_line(Line::from(spans), width)
}

/// Shown in the panel header while a worker runs and the panel is not focused.
pub const WATCH_HINT: &str = "Ctrl-G to watch live";

fn watch_hint_shown(s: &ChatState) -> bool {
    s.agents.running_count() > 0 && !s.agents.focused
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

fn hint(width: usize, slot: bool) -> &'static str {
    // The long hint is 79 columns and the footer indents it by up to 5.
    if slot {
        if width >= 70 {
            "↑↓ select · Enter choose model · v list/graph · Space fold · Esc leave"
        } else {
            "↑↓ · Enter model · Esc"
        }
    } else if width >= 86 {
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
    let slots = a.slots();
    let cursor = a.cursor();
    let nodes: Vec<GraphNode> = a
        .items()
        .into_iter()
        .enumerate()
        .map(|(i, item)| match item {
            Item::Ghost(si) => GraphNode {
                role: slots[si].role,
                label: slots[si].key.clone(),
                status: AgentStatus::Done,
                cancelling: false,
                task: model_text(&slots[si]),
                elapsed: String::new(),
                activity: None,
                age_ms: u64::MAX,
                selected: focused && cursor == Some(i),
                ghost: true,
            },
            Item::Live(wi) => {
                let w = &a.workers[wi];
                GraphNode {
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
                    selected: focused && cursor == Some(i),
                    ghost: false,
                }
            }
        })
        .collect();
    let (g, graph_rows) = render_graph_rows(
        &nodes,
        focused && a.on_main(),
        s.tick,
        width as u16,
        rows as u16,
    );
    if g.is_empty() {
        return None;
    }
    let mut lines = vec![header(s, width)];
    lines.extend(g);
    {
        let items = a.items();
        let mut hits = a.hits.borrow_mut();
        let w = width as u16;
        let main_w = (MAIN_W + 1) as u16;
        for (k, (node, main)) in graph_rows.iter().enumerate() {
            let y = (1 + k) as u16;
            let mut x0 = 0;
            if *main && a.enabled() && w > main_w {
                hits.push((Rect::new(0, y, main_w, 1), Hit::Row(Sel::Main)));
                x0 = main_w;
            }
            if let Some(i) = node {
                hits.push((
                    Rect::new(x0, y, w.saturating_sub(x0), 1),
                    Hit::Row(a.item_sel(items[*i])),
                ));
            }
        }
    }
    if focused {
        lines.push(clip_line(
            Line::from(Span::styled(
                format!("   {}", hint(width, a.selected_worker().is_none())),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::DIM),
            )),
            width,
        ));
    }
    Some(lines)
}

/// A slot's model as shown on its standby node.
fn model_text(slot: &Slot) -> String {
    slot.model
        .as_deref()
        .map_or("inherit".to_string(), short_model)
}

fn activity_text(w: &Worker) -> Option<String> {
    let (t, _) = activity(w);
    Some(t).filter(|t| !t.is_empty())
}

/// The panel as lines (at most `max_rows`, never wider than `width`); empty when it is not shown.
pub fn panel_lines(s: &ChatState, width: usize, max_rows: usize) -> Vec<Line<'static>> {
    let a = &s.agents;
    a.hits.borrow_mut().clear();
    if !a.panel_visible() || max_rows == 0 || width < 8 {
        return vec![];
    }
    if a.collapsed || max_rows < 3 {
        return vec![single_line(s, width)];
    }
    if let Some(lines) = graph_lines(s, width, max_rows) {
        return lines;
    }
    if a.workers.is_empty() {
        return idle_list(s, width, max_rows);
    }
    // Standby slots are rows too, so `selected` (an index into the items) always lands on a row.
    let items = a.items();
    let n = items.len();
    let sel = if a.focused { a.cursor() } else { None };
    let sel_worker = match a.selected_item() {
        Some(Item::Live(i)) => Some(i),
        _ => None,
    };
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
        (sel.unwrap_or(0) + 1).saturating_sub(slots).min(n - slots)
    } else {
        items
            .iter()
            .position(|it| matches!(it, Item::Live(i) if a.workers[*i].running()))
            .unwrap_or(n - slots)
            .min(n - slots)
    };
    let shown_items = &items[start..start + slots];
    let shown: Vec<&Worker> = shown_items
        .iter()
        .filter_map(|it| match it {
            Item::Live(i) => Some(&a.workers[*i]),
            Item::Ghost(_) => None,
        })
        .collect();
    let (cols, act_w) = plan_columns(&shown, width);
    let all_slots = a.slots();
    let lw = cols.label;
    let mut lines = vec![header(s, width)];
    for (i, item) in shown_items.iter().enumerate() {
        let last = more == 0 && i + 1 == shown_items.len();
        let branch = if last { "└─" } else { "├─" };
        let idx = start + i;
        let is_sel = sel == Some(idx);
        a.hits.borrow_mut().push((
            Rect::new(0, lines.len() as u16, width as u16, 1),
            Hit::Row(a.item_sel(*item)),
        ));
        lines.push(match item {
            Item::Live(wi) => worker_row(
                &a.workers[*wi],
                branch,
                is_sel,
                &cols,
                act_w,
                cols.model,
                s.tick,
                idx as u64 * 3,
                width,
            ),
            Item::Ghost(si) => ghost_row(&all_slots[*si], branch, is_sel, lw, width),
        });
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
                hint(width, sel_worker.is_none()),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::DIM),
            ));
        }
        lines.push(clip_line(Line::from(spans), width));
    }
    lines
}

/// A standby slot as a list row: dim, `○`, name and assigned model.
fn ghost_row(slot: &Slot, branch: &str, sel: bool, lw: usize, width: usize) -> Line<'static> {
    let st = Style::default()
        .fg(role_color(slot.role))
        .add_modifier(Modifier::DIM);
    let bold = if sel {
        Modifier::BOLD
    } else {
        Modifier::empty()
    };
    clip_line(
        Line::from(vec![
            Span::styled(
                if sel { "▸" } else { " " },
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{branch} "), dim()),
            Span::styled("○ ", st),
            Span::styled(
                pad_right(&truncate(&slot.key, lw), lw),
                st.add_modifier(bold),
            ),
            Span::styled(format!(" {}", model_text(slot)), dim().add_modifier(bold)),
        ]),
        width,
    )
}

/// List view with no worker yet: the standby slots, dim, with their models.
fn idle_list(s: &ChatState, width: usize, max_rows: usize) -> Vec<Line<'static>> {
    let a = &s.agents;
    let slots = a.slots();
    let n = slots.len();
    let avail = max_rows - 1; // header
    let footer = a.focused || n > avail;
    let shown = n.min(if footer { avail - 1 } else { avail });
    let cursor = if a.focused { a.cursor() } else { None };
    let start = if let Some(c) = cursor {
        (c + 1).saturating_sub(shown).min(n - shown)
    } else {
        0
    };
    let lw = slots
        .iter()
        .map(|x| cw(&x.key))
        .max()
        .unwrap_or(0)
        .clamp(ROLE_W, LABEL_MAX);
    let mut lines = vec![header(s, width)];
    for (i, slot) in slots[start..start + shown].iter().enumerate() {
        let idx = start + i;
        let sel = cursor == Some(idx);
        let branch = if idx + 1 == n { "└─" } else { "├─" };
        a.hits.borrow_mut().push((
            Rect::new(0, lines.len() as u16, width as u16, 1),
            Hit::Row(Sel::Ghost(slot.key.clone())),
        ));
        lines.push(ghost_row(slot, branch, sel, lw, width));
    }
    if footer {
        let more = n - shown;
        let mut text = String::from("     ");
        if more > 0 {
            text = format!(" └─ +{more} more");
        }
        if a.focused {
            text.push_str(&format!(" · {}", hint(width, true)));
        }
        lines.push(clip_line(
            Line::from(Span::styled(
                text,
                Style::default().fg(Color::Cyan).add_modifier(Modifier::DIM),
            )),
            width,
        ));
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
    if w.running() {
        head.push(Span::styled(
            "  ● LIVE",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ));
    }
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
        " Esc back{} · ↑↓ PgUp/PgDn scroll · ←→ switch · t tools{} · {follow}",
        if s.mouse { " (or click here)" } else { "" },
        if w.running() { " · x cancel" } else { "" }
    );
    {
        let mut hits = a.hits.borrow_mut();
        hits.clear();
        hits.push((head_area, Hit::Back));
        hits.push((foot_area, Hit::Back));
    }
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
    fn watch_hint_only_while_running_and_unfocused() {
        let head = |s: &ChatState| text(&panel_lines(s, 100, 8)[0]);
        // graph and list view both
        for list in [false, true] {
            let mut s = state(1);
            s.agents.list_view = list;
            assert!(head(&s).contains(WATCH_HINT), "running: {}", head(&s));
            s.agents.focused = true;
            assert!(!head(&s).contains(WATCH_HINT), "focused: {}", head(&s));
            s.agents.focused = false;
            s.agents
                .finished("a1", AgentStatus::Done, "ok", None, None, 1000);
            assert!(!head(&s).contains(WATCH_HINT), "idle: {}", head(&s));
        }
        // folded panel says it too
        let mut s = state(1);
        s.agents.collapsed = true;
        assert!(head(&s).contains("Ctrl-G to watch live"));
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
        s.agents.select_index(11);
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
        s.agents.select_index(9);
        let rows: Vec<String> = panel_lines(&s, 90, 8).iter().map(text).collect();
        assert_eq!(rows.len(), 8, "{rows:#?}");
        assert!(rows.iter().any(|r| r.contains('▸')), "{rows:#?}");
        assert!(rows[6].contains("+") && rows[6].contains("more"));
        assert!(rows[7].contains("v list/graph"));
        s.agents.collapsed = true;
        assert_eq!(panel_lines(&s, 90, 8).len(), 1);
    }

    // ---- standby (ghost) nodes ----

    fn idle(profiles: &[(&str, AgentRole, Option<&str>)]) -> ChatState {
        let mut s = ChatState::default();
        s.agents.cfg.enabled = true;
        s.agents
            .cfg
            .worker_models
            .insert("code".into(), "claude-sonnet-5-5".into());
        for (n, role, model) in profiles {
            s.agents.cfg.worker_profiles.insert(
                n.to_string(),
                pipishrimp_protocol::WorkerProfile {
                    role: *role,
                    model: model.map(str::to_string),
                    prompt: None,
                    agent: None,
                },
            );
        }
        s
    }

    fn rows(s: &ChatState, w: usize, r: usize) -> Vec<String> {
        panel_lines(s, w, r)
            .iter()
            .map(|l| text(l).trim_end().to_string())
            .collect()
    }

    #[test]
    fn idle_graph_shows_main_and_the_four_roles() {
        let s = idle(&[]);
        let out = rows(&s, 80, 8);
        let expect = [
            " ⟡ orchestrator · idle",
            "        ╭┄┄┄▷  ○ explore inherit",
            " ◉ main─┼┄┄┄▷  ○ code    sonnet-5-5",
            "        ├┄┄┄▷  ○ review  inherit",
            "        ╰┄┄┄▷  ○ general inherit",
        ];
        assert_eq!(out, expect, "{out:#?}");
    }

    #[test]
    fn idle_graph_with_profiles_and_widths() {
        let s = idle(&[
            ("tester", AgentRole::Review, Some("claude-haiku-5-5")),
            ("runner", AgentRole::General, None),
        ]);
        let out = rows(&s, 80, 8);
        assert_eq!(out.len(), 7, "{out:#?}");
        assert!(
            out[5].contains("○ runner") && out[5].contains("inherit"),
            "{out:#?}"
        );
        assert!(
            out[6].contains("○ tester") && out[6].contains("haiku-5-5"),
            "{out:#?}"
        );
        for w in [44usize, 80, 120] {
            let o = rows(&s, w, 8);
            assert!(o.iter().any(|r| r.contains("◉ main")), "{w}");
            assert!(o.iter().all(|r| cw(r) <= w), "{w}: {o:#?}");
            assert!(o.iter().any(|r| r.contains("○ tester")), "{w}");
        }
        // too many slots for the rows: the rest collapses
        let few = rows(&s, 80, 5);
        assert_eq!(few.len(), 5);
        assert!(few[4].contains("+3 more"), "{few:#?}");
    }

    #[test]
    fn a_live_worker_lights_up_its_ghost() {
        let mut s = idle(&[("tester", AgentRole::Review, None)]);
        s.agents
            .started("a1", "w1", AgentRole::Code, "m", "add the flag");
        s.agents.workers[0].base_ms = 5_000;
        s.agents.started_as(
            "a2",
            "w2",
            AgentRole::Review,
            Some("tester"),
            "m",
            "run tests",
        );
        s.agents.workers[1].base_ms = 5_000;
        let out = rows(&s, 80, 8);
        assert!(out[0].contains("2 agents"), "{out:#?}");
        let find = |k: &str| out.iter().find(|r| r.contains(k)).unwrap().clone();
        assert!(find("code").contains("⠋") && find("code").contains("add the flag"));
        assert!(find("tester").contains("⠋") && find("tester").contains("run tests"));
        assert!(find("explore").contains("○") && find("review").contains("○"));
        assert!(
            !out.iter().any(|r| r.contains("sonnet-5-5")),
            "the live node replaced the ghost"
        );
        // an extra explorer is appended after the slots, a second code worker too
        s.agents.started("a3", "w3", AgentRole::Code, "m", "second");
        s.agents.workers[2].base_ms = 5_000;
        let out = rows(&s, 80, 8);
        assert!(out.last().unwrap().contains("second"), "{out:#?}");
    }

    #[test]
    fn list_view_draws_ghosts_so_the_selection_lands_on_a_row() {
        let mut s = idle(&[]);
        s.agents
            .started("a1", "w1", AgentRole::Code, "m", "add the flag");
        s.agents.list_view = true;
        s.agents.focused = true;
        s.agents.select_index(0); // the explore standby slot
        let out = rows(&s, 80, 10);
        assert!(
            out.iter()
                .any(|r| r.contains('▸') && r.contains("○ explore")),
            "{out:#?}"
        );
        assert!(out.iter().any(|r| r.contains("code")), "{out:#?}");
    }

    #[test]
    fn many_workers_collapse_with_ghosts_in_front() {
        let mut s = idle(&[]);
        for i in 0..9 {
            s.agents
                .started(&format!("a{i}"), "", AgentRole::Explore, "m", "t");
            s.agents.workers[i].base_ms = 5_000;
        }
        let out = rows(&s, 80, 8);
        assert_eq!(out.len(), 8);
        assert!(out[7].contains("+6 more"), "{out:#?}");
    }

    #[test]
    fn ghost_style_is_dim_dashed_and_live_is_not() {
        let mut s = idle(&[]);
        s.agents.started("a1", "w1", AgentRole::Code, "m", "t");
        s.agents.workers[0].base_ms = 5_000;
        let lines = panel_lines(&s, 80, 8);
        let row = |k: &str| lines.iter().find(|l| text(l).contains(k)).unwrap().clone();
        let span = |l: &Line<'static>, k: &str| {
            l.spans
                .iter()
                .find(|x| x.content.contains(k))
                .unwrap()
                .style
        };
        let ghost = row("explore");
        let st = span(&ghost, "explore");
        assert_eq!(st.fg, Some(Color::Cyan));
        assert!(st.add_modifier.contains(Modifier::DIM));
        assert!(span(&ghost, "┄").add_modifier.contains(Modifier::DIM));
        let live = row("code");
        let st = span(&live, "code");
        assert_eq!(st.fg, Some(Color::Magenta));
        assert!(!st.add_modifier.contains(Modifier::DIM));
        assert!(text(&live).contains('▶') && !text(&live).contains('○'));
        // general is gray, review is yellow, also dim
        assert_eq!(span(&row("general"), "general").fg, Some(Color::Gray));
        assert_eq!(span(&row("review"), "review").fg, Some(Color::Yellow));
    }

    #[test]
    fn idle_graph_does_not_animate() {
        let mut s = idle(&[]);
        let a = rows(&s, 80, 8);
        s.tick = 5;
        assert_eq!(a, rows(&s, 80, 8));
    }

    #[test]
    fn visible_with_zero_workers_only_when_enabled() {
        let mut s = idle(&[]);
        assert!(!panel_lines(&s, 80, 8).is_empty());
        s.agents.hidden = true;
        assert!(panel_lines(&s, 80, 8).is_empty());
        s.agents.hidden = false;
        s.agents.cfg.enabled = false;
        assert!(panel_lines(&s, 80, 8).is_empty());
    }

    #[test]
    fn idle_list_view_shows_the_slots_dim() {
        let mut s = idle(&[("tester", AgentRole::Review, None)]);
        s.agents.list_view = true;
        let out = rows(&s, 80, 8);
        assert_eq!(out.len(), 6, "{out:#?}");
        assert!(
            out[1].contains("├─ ○ explore") && out[5].contains("└─ ○ tester"),
            "{out:#?}"
        );
        s.agents.focused = true;
        s.agents.select_index(1);
        let out = rows(&s, 80, 8);
        assert!(out[2].contains('▸') && out[2].contains("code"), "{out:#?}");
        assert!(
            out.last().unwrap().contains("Enter choose model"),
            "{out:#?}"
        );
    }

    #[test]
    fn focus_marker_on_main_and_on_a_ghost() {
        let mut s = idle(&[]);
        s.agents.focused = true;
        s.agents.sel = crate::tui::agents::Sel::Main;
        let out = rows(&s, 80, 8);
        assert!(out.iter().any(|r| r.contains("▸◉ main")), "{out:#?}");
        s.agents.select_index(2);
        let out = rows(&s, 80, 8);
        assert!(out.iter().any(|r| r.contains("▸○ review")), "{out:#?}");
        assert!(!out.iter().any(|r| r.contains("▸◉")));
    }

    #[test]
    fn no_panic_at_tiny_sizes() {
        let mut s = idle(&[("tester", AgentRole::Review, Some("m"))]);
        s.agents.started("a1", "w1", AgentRole::Code, "m", "t");
        for list in [false, true] {
            s.agents.list_view = list;
            for focused in [false, true] {
                s.agents.focused = focused;
                for w in 0..60 {
                    for r in 0..10 {
                        for l in panel_lines(&s, w, r) {
                            assert!(cw(&text(&l)) <= w);
                        }
                        assert!(panel_lines(&s, w, r).len() <= r);
                    }
                }
            }
        }
        let z = idle(&[]);
        for w in 0..60 {
            for r in 0..10 {
                let _ = panel_lines(&z, w, r);
            }
        }
    }
}
