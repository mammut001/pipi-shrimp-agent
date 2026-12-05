//! Orchestrator fan-out graph: one `main` node on the left, a branch to every worker on the right.
//!
//! ```text
//!         ╭───▶ ⠋ explore  grep for the parser            12s
//!  ◉ main ┼───▶ ✓ code     add the flag                   31s
//!         ╰───▶ ✗ review   2 tests failed                  9s
//! ```
//!
//! Pure rendering: styles and animation come from the arguments only. Task and activity text is
//! untrusted: control characters are blanked and everything is cut by display width.

use pipishrimp_protocol::{AgentRole, AgentStatus};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

use super::panel::{clip_line, role_color};
use super::render::spinner;
use super::tools::truncate;

/// Below this width the caller keeps the plain list.
pub const MIN_WIDTH: u16 = 44;
/// Width of the `main` column (marker, label, dash); the trunk glyph follows.
pub const MAIN_W: usize = 8;
/// Branch cells between the trunk and the arrow.
const CELLS: usize = 3;
const ROLE_W: usize = 7;
/// Longest name column when workers have profile names.
const LABEL_MAX: usize = 12;
/// A fresh worker's branch is drawn over roughly this long.
const SPAWN_STEP_MS: u64 = 90;

pub struct GraphNode {
    pub role: AgentRole,
    /// Profile name, else the role name.
    pub label: String,
    pub status: AgentStatus,
    pub cancelling: bool,
    pub task: String,
    pub elapsed: String,
    pub activity: Option<String>,
    /// Milliseconds since the worker appeared (`u64::MAX` when it was not seen spawning).
    pub age_ms: u64,
    pub selected: bool,
    /// A standby slot nobody works in: drawn dim and dashed; `task` holds its model text.
    pub ghost: bool,
}

fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

fn cw(s: &str) -> usize {
    s.chars().map(|c| c.width().unwrap_or(0)).sum()
}

fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

fn glyph(n: &GraphNode, tick: u64) -> (&'static str, Style) {
    match n.status {
        AgentStatus::Running if n.cancelling => (spinner(tick), dim()),
        AgentStatus::Running => (spinner(tick), Style::default().fg(Color::Cyan)),
        AgentStatus::Done => ("✓", Style::default().fg(Color::Green)),
        AgentStatus::Failed => ("✗", Style::default().fg(Color::Red)),
        AgentStatus::Cancelled => ("⊘", Style::default().fg(Color::Gray)),
        AgentStatus::TimedOut => ("◴", Style::default().fg(Color::Red)),
    }
}

fn branch_color(s: AgentStatus) -> Color {
    match s {
        AgentStatus::Running => Color::Cyan,
        AgentStatus::Done => Color::Green,
        AgentStatus::Failed | AgentStatus::TimedOut => Color::Red,
        AgentStatus::Cancelled => Color::Gray,
    }
}

/// Branch slots (cells + arrow) drawn so far; the worker cell appears once all are.
fn drawn_slots(n: &GraphNode) -> usize {
    if n.ghost {
        return CELLS + 1;
    }
    ((n.age_ms / SPAWN_STEP_MS) as usize).min(CELLS + 1)
}

/// The CELLS line cells plus the arrow for one worker.
fn branch(n: &GraphNode, tick: u64, phase: u64) -> Vec<Span<'static>> {
    if n.ghost {
        let st = Style::default()
            .fg(role_color(n.role))
            .add_modifier(Modifier::DIM);
        return (0..=CELLS)
            .map(|i| Span::styled(if i == CELLS { "▷" } else { "┄" }, st))
            .collect();
    }
    let color = branch_color(n.status);
    let drawn = drawn_slots(n);
    let running = n.status == AgentStatus::Running;
    let bright = ((tick + phase) % (CELLS as u64 + 1)) as usize;
    (0..=CELLS)
        .map(|i| {
            if i >= drawn {
                return Span::raw(" ");
            }
            let on = running && i == bright && !n.cancelling;
            let (ch, st) = match (i == CELLS, running) {
                (true, _) => ("▶", Style::default().fg(color)),
                (false, true) if on => {
                    ("─", Style::default().fg(color).add_modifier(Modifier::BOLD))
                }
                (false, true) => ("╌", Style::default().fg(color).add_modifier(Modifier::DIM)),
                (false, false) => ("─", Style::default().fg(color).add_modifier(Modifier::DIM)),
            };
            let st = if i == CELLS && !on {
                st.add_modifier(Modifier::DIM)
            } else {
                st
            };
            Span::styled(ch, st)
        })
        .collect()
}

/// Standby node: `○ name  model`, all dim in the slot's colour.
fn ghost_cell(n: &GraphNode, room: usize, lw: usize) -> Vec<Span<'static>> {
    let st = Style::default()
        .fg(role_color(n.role))
        .add_modifier(Modifier::DIM);
    let bold = if n.selected {
        Modifier::BOLD
    } else {
        Modifier::empty()
    };
    let model = truncate(&clean(&n.task), room.saturating_sub(1 + 2 + lw + 1));
    vec![
        Span::styled(
            if n.selected { "▸" } else { " " },
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("○ ", st),
        Span::styled(
            format!("{} ", pad(&truncate(&clean(&n.label), lw), lw)),
            st.add_modifier(bold),
        ),
        Span::styled(model, dim().add_modifier(bold)),
    ]
}

fn cell(n: &GraphNode, tick: u64, room: usize, lw: usize) -> Vec<Span<'static>> {
    if n.ghost {
        return ghost_cell(n, room, lw);
    }
    let (g, gst) = glyph(n, tick);
    let bold = if n.selected {
        Modifier::BOLD
    } else {
        Modifier::empty()
    };
    let elapsed = clean(&n.elapsed);
    let ew = cw(&elapsed);
    let mut spans = vec![
        Span::styled(
            if n.selected { "▸" } else { " " },
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("{g} "), gst),
        Span::styled(
            format!("{} ", pad(&truncate(&clean(&n.label), lw), lw)),
            Style::default()
                .fg(role_color(n.role))
                .add_modifier(Modifier::BOLD),
        ),
    ];
    // marker + glyph + space + role + space
    let used = 1 + 2 + lw + 1;
    let rest = room.saturating_sub(used + ew + 1);
    let task = clean(&n.task);
    let act = n.activity.as_deref().map(clean).filter(|a| !a.is_empty());
    let (task_w, act_w) = match &act {
        Some(_) if rest >= 36 => (rest / 2, rest - rest / 2 - 2),
        _ => (rest, 0),
    };
    let t = truncate(&task, task_w);
    let tw = cw(&t);
    spans.push(Span::styled(t, Style::default().add_modifier(bold)));
    let mut filled = tw;
    if let (Some(a), true) = (&act, act_w >= 8) {
        let pad = task_w.saturating_sub(tw) + 2;
        let a = truncate(a, act_w);
        filled = tw + pad + cw(&a);
        spans.push(Span::raw(" ".repeat(pad)));
        spans.push(Span::styled(a, dim()));
    }
    spans.push(Span::raw(" ".repeat(rest.saturating_sub(filled) + 1)));
    spans.push(Span::styled(elapsed, dim().add_modifier(bold)));
    spans
}

fn pad(s: &str, w: usize) -> String {
    format!("{s}{}", " ".repeat(w.saturating_sub(cw(s))))
}

/// Fan-out graph as lines (at most `max_rows`, never wider than `width`). Empty when it does not
/// fit (narrow terminal, no nodes, or several nodes squeezed into one row): use the list.
/// The window of shown nodes always contains the selected one.
pub fn render_graph(
    workers: &[GraphNode],
    main_selected: bool,
    tick: u64,
    width: u16,
    max_rows: u16,
) -> Vec<Line<'static>> {
    render_graph_rows(workers, main_selected, tick, width, max_rows).0
}

/// One drawn graph row: the node it shows (`None` for the "+N more" row) and whether the `main`
/// node sits on it.
pub type GraphRow = (Option<usize>, bool);

/// Like [`render_graph`], plus what each line shows (for click hit-testing).
pub fn render_graph_rows(
    workers: &[GraphNode],
    main_selected: bool,
    tick: u64,
    width: u16,
    max_rows: u16,
) -> (Vec<Line<'static>>, Vec<GraphRow>) {
    let n = workers.len();
    let rows = max_rows as usize;
    if width < MIN_WIDTH || n == 0 || rows == 0 || (n > 1 && rows < 2) {
        return (vec![], vec![]);
    }
    let w = width as usize;
    let slots = if n <= rows { n } else { rows - 1 };
    let more = n - slots;
    let sel = workers.iter().position(|x| x.selected).unwrap_or(0);
    let start = (sel + 1).saturating_sub(slots).min(n - slots);
    let centre = (slots.max(1) - 1) / 2;
    let any_running = workers.iter().any(|x| x.status == AgentStatus::Running);
    let main_st = if any_running {
        Style::default().fg(Color::Cyan)
    } else {
        dim()
    };
    let room = w.saturating_sub(MAIN_W + 1 + CELLS + 1 + 1);
    let lw = workers
        .iter()
        .map(|x| cw(&clean(&x.label)))
        .max()
        .unwrap_or(0)
        .clamp(ROLE_W, LABEL_MAX);
    let mut lines = Vec::new();
    let mut hits: Vec<GraphRow> = Vec::new();
    for (k, node) in workers[start..start + slots].iter().enumerate() {
        let idx = start + k;
        hits.push((Some(idx), k == centre));
        let mut spans = Vec::new();
        if k == centre {
            let bold = Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD);
            spans.push(Span::styled(if main_selected { "▸" } else { " " }, bold));
            spans.push(Span::styled("◉ main", bold));
            spans.push(Span::styled("─", main_st));
        } else {
            spans.push(Span::raw(" ".repeat(MAIN_W)));
        }
        let last = k + 1 == slots && more == 0;
        let trunk = match (slots == 1 && more == 0, k == 0, last, k == centre) {
            (true, ..) => "─",
            (_, true, _, true) => "┬",
            (_, true, _, false) => "╭",
            (_, _, true, true) => "┴",
            (_, _, true, false) => "╰",
            (_, _, _, true) => "┼",
            _ => "├",
        };
        spans.push(Span::styled(trunk, main_st));
        spans.extend(branch(node, tick, idx as u64 * 3));
        spans.push(Span::raw(" "));
        if drawn_slots(node) > CELLS {
            spans.extend(cell(node, tick, room, lw));
        }
        lines.push(clip_line(Line::from(spans), w));
    }
    if more > 0 {
        lines.push(clip_line(
            Line::from(vec![
                Span::raw(" ".repeat(MAIN_W)),
                Span::styled(format!("╰─ +{more} more"), dim()),
            ]),
            w,
        ));
        hits.push((None, false));
    }
    (lines, hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn node(status: AgentStatus, task: &str) -> GraphNode {
        GraphNode {
            role: AgentRole::Explore,
            label: "explore".into(),
            status,
            cancelling: false,
            task: task.into(),
            elapsed: "12s".into(),
            activity: None,
            age_ms: u64::MAX,
            selected: false,
            ghost: false,
        }
    }

    fn plain(ns: &[GraphNode], tick: u64, w: u16, rows: u16) -> Vec<String> {
        render_graph(ns, false, tick, w, rows)
            .iter()
            .map(text)
            .collect()
    }

    #[test]
    fn single_worker_is_a_straight_arrow() {
        let out = plain(&[node(AgentStatus::Done, "scan the repo")], 0, 60, 6);
        assert_eq!(out.len(), 1);
        assert!(out[0].starts_with(" ◉ main──▶") || out[0].starts_with(" ◉ main─"));
        assert!(out[0].contains("───▶"), "{}", out[0]);
        assert!(out[0].contains("✓ explore") && out[0].contains("scan the repo"));
        assert!(out[0].trim_end().ends_with("12s"));
    }

    #[test]
    fn three_workers_branch_from_the_centre() {
        let ns = [
            node(AgentStatus::Done, "a"),
            node(AgentStatus::Failed, "b"),
            node(AgentStatus::Cancelled, "c"),
        ];
        let out = plain(&ns, 0, 80, 8);
        let snap: Vec<String> = out.iter().map(|l| l.trim_end().to_string()).collect();
        let row = |head: &str, g: &str, t: &str| {
            let left = format!("{head}  {g} explore {t}");
            format!("{left}{}12s", " ".repeat(80 - 3 - cw(&left)))
        };
        let expect = [
            row("        ╭───▶", "✓", "a"),
            row(" ◉ main─┼───▶", "✗", "b"),
            row("        ╰───▶", "⊘", "c"),
        ];
        assert_eq!(snap, expect);
        assert!(out.iter().all(|l| cw(l) <= 80));
    }

    #[test]
    fn seven_workers_collapse_the_rest() {
        let ns: Vec<GraphNode> = (0..7).map(|_| node(AgentStatus::Done, "t")).collect();
        let out = plain(&ns, 0, 80, 5);
        assert_eq!(out.len(), 5);
        assert!(out[0].contains('╭') && out[3].contains('├'));
        assert!(out[4].trim() == "╰─ +3 more", "{:?}", out[4]);
        let all = plain(&ns, 0, 80, 8);
        assert_eq!(all.len(), 7);
        assert!(all[6].contains('╰') && all[3].contains('┼'));
    }

    #[test]
    fn window_follows_the_selection() {
        let mut ns: Vec<GraphNode> = (0..7).map(|_| node(AgentStatus::Done, "t")).collect();
        ns[6].selected = true;
        ns[6].task = "last".into();
        let out = plain(&ns, 0, 80, 4);
        assert!(out.iter().any(|l| l.contains("▸") && l.contains("last")));
    }

    #[test]
    fn narrow_or_empty_gives_nothing() {
        let ns = [node(AgentStatus::Done, "t")];
        assert!(render_graph(&ns, false, 0, 43, 6).is_empty());
        assert!(render_graph(&[], false, 0, 80, 6).is_empty());
        let two = [node(AgentStatus::Done, "t"), node(AgentStatus::Done, "t")];
        assert!(render_graph(&two, false, 0, 80, 1).is_empty());
    }

    fn glyph_colour(l: &Line, g: &str) -> Option<Color> {
        l.spans
            .iter()
            .find(|s| s.content.starts_with(g))
            .and_then(|s| s.style.fg)
    }

    #[test]
    fn colours_per_status_and_role() {
        let c = |st| render_graph(&[node(st, "t")], false, 0, 60, 3)[0].clone();
        assert_eq!(glyph_colour(&c(AgentStatus::Done), "✓"), Some(Color::Green));
        assert_eq!(glyph_colour(&c(AgentStatus::Failed), "✗"), Some(Color::Red));
        assert_eq!(
            glyph_colour(&c(AgentStatus::TimedOut), "◴"),
            Some(Color::Red)
        );
        assert_eq!(
            glyph_colour(&c(AgentStatus::Cancelled), "⊘"),
            Some(Color::Gray)
        );
        assert_eq!(
            glyph_colour(&c(AgentStatus::Running), "⠋"),
            Some(Color::Cyan)
        );
        assert_eq!(
            glyph_colour(&c(AgentStatus::Done), "explore"),
            Some(Color::Cyan)
        );
        let mut n = node(AgentStatus::Done, "t");
        n.role = AgentRole::Code;
        n.label = "code".into();
        assert_eq!(
            glyph_colour(&render_graph(&[n], false, 0, 60, 3)[0], "code"),
            Some(Color::Magenta)
        );
        let mut n = node(AgentStatus::Done, "t");
        n.role = AgentRole::General;
        n.label = "general".into();
        assert_eq!(
            glyph_colour(&render_graph(&[n], false, 0, 60, 3)[0], "general"),
            Some(Color::Gray)
        );
    }

    #[test]
    fn only_running_branches_animate() {
        let ns = [
            node(AgentStatus::Running, "r"),
            node(AgentStatus::Done, "d"),
            node(AgentStatus::Failed, "f"),
        ];
        let a = plain(&ns, 0, 80, 8);
        let b = plain(&ns, 1, 80, 8);
        assert_ne!(a[0], b[0]);
        assert_eq!(a[1], b[1]);
        assert_eq!(a[2], b[2]);
        // The bright dash travels: same cells, different one lit.
        let lit = |t: u64| -> Vec<bool> {
            render_graph(&ns[..1], false, t, 80, 3)[0]
                .spans
                .iter()
                .filter(|s| s.content == "─" && s.style.add_modifier.contains(Modifier::BOLD))
                .map(|_| true)
                .collect()
        };
        assert!(lit(0).len() <= 1 && lit(1).len() <= 1);
    }

    #[test]
    fn spawn_draws_the_branch_progressively() {
        let mut n = node(AgentStatus::Running, "t");
        n.age_ms = 0;
        let l0 = plain(&[n], 0, 60, 3);
        assert!(!l0[0].contains('▶') && !l0[0].contains("explore"));
        let mut n = node(AgentStatus::Running, "t");
        n.age_ms = SPAWN_STEP_MS * 2;
        let l2 = plain(&[n], 0, 60, 3);
        assert!(!l2[0].contains('▶'));
        let mut n = node(AgentStatus::Running, "t");
        n.age_ms = SPAWN_STEP_MS * 5;
        assert!(plain(&[n], 0, 60, 3)[0].contains("explore"));
    }

    #[test]
    fn wide_and_hostile_text_stays_in_bounds() {
        let mut n = node(
            AgentStatus::Done,
            "日本語のタスク😀😀😀 \u{1b}[31mred\u{7}\nx",
        );
        n.activity = Some("読み込み中 ✨✨✨✨✨✨✨✨✨✨✨✨".into());
        for w in [44u16, 45, 57, 80, 120] {
            for l in render_graph(&[n_clone(&n)], false, 3, w, 4) {
                let t = text(&l);
                assert!(cw(&t) <= w as usize, "{w}: {t}");
                assert!(!t.chars().any(|c| c.is_control()), "{t:?}");
            }
        }
    }

    fn n_clone(n: &GraphNode) -> GraphNode {
        GraphNode {
            task: n.task.clone(),
            elapsed: n.elapsed.clone(),
            activity: n.activity.clone(),
            ..node(n.status, "")
        }
    }
}
