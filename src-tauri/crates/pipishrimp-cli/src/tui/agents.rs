//! Orchestrator mode, client side: worker bookkeeping built from protocol events.
//! Pure state, no I/O; rendering lives in `panel.rs`.

use std::cell::{Cell, RefCell};
use std::time::Instant;

use pipishrimp_protocol::{
    AgentActivityKind, AgentRole, AgentStatus, AgentSummary, Event, OrchestratorConfig, TokenUsage,
};

use super::slots::{merge, slots, Item, Slot};
use super::state::Block;
use super::tools::truncate;

/// Lines kept per worker transcript (oldest dropped first).
pub const TRANSCRIPT_MAX_LINES: usize = 2000;
/// A single streamed text block is cut from the front beyond this size.
const TEXT_BLOCK_MAX_BYTES: usize = 256 * 1024;
/// Tool results kept in a worker transcript.
const TOOL_RESULT_MAX_BYTES: usize = 32 * 1024;
/// Workers remembered per session (finished ones are dropped first).
const MAX_WORKERS: usize = 64;

pub fn role_name(r: AgentRole) -> &'static str {
    match r {
        AgentRole::Explore => "explore",
        AgentRole::Code => "code",
        AgentRole::Review => "review",
        AgentRole::General => "general",
    }
}

pub fn is_running(s: AgentStatus) -> bool {
    s == AgentStatus::Running
}

/// First non-empty line, trimmed.
pub fn first_line(s: &str) -> &str {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
}

/// `$0.42`, `$0.0042`, `$0.001`: two decimals from a cent up, otherwise up to four with
/// trailing zeros trimmed (at least three).
pub fn fmt_usd(v: f64) -> String {
    if v <= 0.0 || !v.is_finite() {
        return "$0.00".into();
    }
    if v >= 0.01 {
        return format!("${v:.2}");
    }
    let mut s = format!("{v:.4}");
    if s.ends_with('0') {
        s.pop();
    }
    format!("${s}")
}

/// `850ms`-free human duration: `4.2s` under a minute when `precise`, else `12s`, `1m05s`, `1h02m`.
pub fn fmt_elapsed(ms: u64, precise: bool) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        return if precise {
            format!("{:.1}s", ms as f64 / 1000.0)
        } else {
            format!("{secs}s")
        };
    }
    if secs < 3600 {
        return format!("{}m{:02}s", secs / 60, secs % 60);
    }
    format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
}

/// `1.2k`, `340`, `2.1M`.
pub fn fmt_tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=9_999 => format!("{:.1}k", n as f64 / 1000.0),
        10_000..=999_999 => format!("{}k", n / 1000),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

/// `1.2k↑ 340↓` (input up, output down).
pub fn fmt_usage(u: &TokenUsage) -> String {
    format!(
        "{}↑ {}↓",
        fmt_tokens(u.input_tokens),
        fmt_tokens(u.output_tokens)
    )
}

/// Short model label: drops a `vendor/` path, a `claude-` prefix and a trailing `-YYYYMMDD`.
pub fn short_model(m: &str) -> String {
    let m = m.rsplit('/').next().unwrap_or(m);
    let m = m.strip_prefix("claude-").unwrap_or(m);
    let cut = m.rfind('-').filter(|&i| {
        let tail = &m[i + 1..];
        tail.len() == 8 && tail.chars().all(|c| c.is_ascii_digit())
    });
    cut.map_or(m, |i| &m[..i]).to_string()
}

/// `orch $0.42 · workers $0.06 · saved ≈ $0.31`; `None` when there is nothing to show.
pub fn cost_label(c: &CostSplit) -> Option<String> {
    let saved = c.saved_estimate_usd.filter(|v| *v > 0.0);
    if c.orchestrator_usd <= 0.0 && c.workers_usd <= 0.0 && saved.is_none() {
        return None;
    }
    let mut s = format!(
        "orch {} · workers {}",
        fmt_usd(c.orchestrator_usd),
        fmt_usd(c.workers_usd)
    );
    if let Some(v) = saved {
        s.push_str(&format!(" · saved ≈ {}", fmt_usd(v)));
    }
    Some(s)
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CostSplit {
    pub orchestrator_usd: f64,
    pub workers_usd: f64,
    pub saved_estimate_usd: Option<f64>,
}

/// Bounded, line-counted transcript of one worker (same `Block`s as the main chat).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Transcript {
    pub blocks: Vec<Block>,
    lines: usize,
}

fn est_lines(b: &Block) -> usize {
    match b {
        Block::User(t)
        | Block::Assistant(t)
        | Block::Reasoning(t)
        | Block::Notice(t)
        | Block::Error(t)
        | Block::Diff(t) => t.matches('\n').count() + 1,
        Block::Tool { .. } => 2,
        Block::Agent { .. } => 1,
        Block::Usage(_) => 5,
        Block::Plan(steps) => steps.len(),
    }
}

impl Transcript {
    pub fn line_count(&self) -> usize {
        self.lines
    }

    fn recount(&mut self) {
        self.lines = self.blocks.iter().map(est_lines).sum();
    }

    fn trim(&mut self) {
        while self.lines > TRANSCRIPT_MAX_LINES && self.blocks.len() > 1 {
            let b = self.blocks.remove(0);
            self.lines -= est_lines(&b).min(self.lines);
        }
        // One enormous block: keep its tail.
        if let Some(Block::Assistant(t) | Block::Reasoning(t)) = self.blocks.last_mut() {
            if t.len() > TEXT_BLOCK_MAX_BYTES {
                let mut cut = t.len() - TEXT_BLOCK_MAX_BYTES / 2;
                while !t.is_char_boundary(cut) {
                    cut += 1;
                }
                t.drain(..cut);
                self.recount();
            }
        }
        while self.lines > TRANSCRIPT_MAX_LINES && self.blocks.len() > 1 {
            let b = self.blocks.remove(0);
            self.lines -= est_lines(&b).min(self.lines);
        }
    }

    pub fn push_text(&mut self, content: &str) {
        match self.blocks.last_mut() {
            Some(Block::Assistant(s)) => {
                s.push_str(content);
                self.lines += content.matches('\n').count();
            }
            _ => {
                self.lines += content.matches('\n').count() + 1;
                self.blocks.push(Block::Assistant(content.to_string()));
            }
        }
        self.trim();
    }

    pub fn push_reasoning(&mut self, content: &str) {
        match self.blocks.last_mut() {
            Some(Block::Reasoning(s)) => {
                s.push_str(content);
                self.lines += content.matches('\n').count();
            }
            _ => {
                self.lines += content.matches('\n').count() + 1;
                self.blocks.push(Block::Reasoning(content.to_string()));
            }
        }
        self.trim();
    }

    pub fn push_block(&mut self, b: Block) {
        self.lines += est_lines(&b);
        self.blocks.push(b);
        self.trim();
    }

    pub fn set_result(&mut self, id: &str, mut content: String, is_error: bool) {
        if content.len() > TOOL_RESULT_MAX_BYTES {
            let mut cut = TOOL_RESULT_MAX_BYTES;
            while !content.is_char_boundary(cut) {
                cut -= 1;
            }
            content.truncate(cut);
            content.push_str("\n… (truncated)");
        }
        let slot = self.blocks.iter_mut().rev().find_map(|b| match b {
            Block::Tool { id: i, result, .. } if i == id => Some(result),
            _ => None,
        });
        match slot {
            Some(r) => *r = Some((content, is_error)),
            None => self.push_block(Block::Notice(format!(
                "tool result {id}: {}",
                first_line(&content)
            ))),
        }
    }

    pub fn toggle_tools(&mut self) {
        let any_collapsed = self.blocks.iter().any(|b| {
            matches!(
                b,
                Block::Tool {
                    collapsed: true,
                    ..
                }
            )
        });
        for b in &mut self.blocks {
            if let Block::Tool { collapsed, .. } = b {
                *collapsed = !any_collapsed;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct Worker {
    pub id: String,
    pub session_id: String,
    pub role: AgentRole,
    /// Name of the worker profile it was spawned with (display text, already cleaned).
    pub profile: Option<String>,
    pub model: String,
    pub task: String,
    pub status: AgentStatus,
    /// Elapsed time reported when we learned about the worker (0 for a fresh spawn).
    pub base_ms: u64,
    pub started: Instant,
    /// Final elapsed time once the worker ended.
    pub final_ms: Option<u64>,
    pub usage: Option<TokenUsage>,
    pub cost_usd: Option<f64>,
    pub last_activity: Option<(AgentActivityKind, String)>,
    pub summary: Option<String>,
    pub cancelling: bool,
    pub transcript: Transcript,
}

impl Worker {
    pub fn new(id: &str, session_id: &str, role: AgentRole, model: &str, task: &str) -> Self {
        Self {
            id: id.into(),
            session_id: session_id.into(),
            role,
            profile: None,
            model: model.into(),
            task: task.into(),
            status: AgentStatus::Running,
            base_ms: 0,
            started: Instant::now(),
            final_ms: None,
            usage: None,
            cost_usd: None,
            last_activity: None,
            summary: None,
            cancelling: false,
            transcript: Transcript::default(),
        }
    }

    pub fn running(&self) -> bool {
        is_running(self.status)
    }

    /// What the worker is called: its profile name, else its role.
    pub fn label(&self) -> &str {
        self.profile
            .as_deref()
            .unwrap_or_else(|| role_name(self.role))
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.final_ms
            .unwrap_or_else(|| self.base_ms + self.started.elapsed().as_millis() as u64)
    }
}

/// The selected node, by identity.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Sel {
    /// Nothing chosen yet / nothing to choose.
    #[default]
    None,
    /// The `main` node above the graph (only selectable while orchestrator mode is on).
    Main,
    /// A standby slot, by its key.
    Ghost(String),
    /// A live worker, by id.
    Live(String),
}

/// What a clickable rectangle does (recorded while drawing, read by the mouse handler).
#[derive(Debug, Clone, PartialEq)]
pub enum Hit {
    /// A row of the agents panel: select it and do what Enter does there.
    Row(Sel),
    /// The transcript view's header / footer: go back.
    Back,
}

/// Where the selection currently sits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pos {
    Nothing,
    Main,
    /// Index into `items()`.
    At(usize),
}

/// Everything the UI knows about the orchestrator and its workers.
#[derive(Default)]
pub struct Agents {
    /// Settings in effect (`enabled` is the on/off switch).
    pub cfg: OrchestratorConfig,
    pub workers: Vec<Worker>,
    pub cost: Option<CostSplit>,
    /// Ctrl-G: the panel owns the keyboard.
    pub focused: bool,
    /// Which node the cursor is on, by identity (not by position: the item order shifts when a
    /// slot owner finishes). Read it through `cursor()` / `on_main()` / `selected_item()`.
    pub sel: Sel,
    /// Last known position of the selection: where to land when its identity vanishes.
    pub sel_pos: usize,
    /// Panel folded to its one-line form.
    pub collapsed: bool,
    /// `/agents` hid the panel.
    pub hidden: bool,
    /// `v` in the panel: plain list instead of the fan-out graph.
    pub list_view: bool,
    /// Agent id whose live transcript fills the screen.
    pub view: Option<String>,
    /// Transcript overlay: lines scrolled up from the bottom (0 = follow), plus renderer feedback.
    pub view_scroll: Cell<usize>,
    pub view_total: Cell<usize>,
    pub view_h: Cell<usize>,
    /// Clickable rectangles of the last frame (screen coordinates; the renderer refills them).
    pub hits: RefCell<Vec<(ratatui::layout::Rect, Hit)>>,
    /// The one-time "Ctrl-G then Enter watches it live" notice was printed this session.
    pub watch_hint_shown: bool,
}

impl Agents {
    pub fn enabled(&self) -> bool {
        self.cfg.enabled
    }

    pub fn reset(&mut self) {
        let cfg = self.cfg.clone();
        *self = Self {
            cfg,
            ..Default::default()
        };
    }

    /// The clickable rectangle under screen cell `(x, y)` in the last frame, if any.
    pub fn hit_at(&self, x: u16, y: u16) -> Option<Hit> {
        self.hits
            .borrow()
            .iter()
            .find(|(r, _)| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height)
            .map(|(_, h)| h.clone())
    }

    /// The identity of a graph/list node.
    pub fn item_sel(&self, item: Item) -> Sel {
        match item {
            Item::Live(i) => Sel::Live(self.workers[i].id.clone()),
            Item::Ghost(si) => Sel::Ghost(self.slots()[si].key.clone()),
        }
    }

    pub fn running_count(&self) -> usize {
        self.workers.iter().filter(|w| w.running()).count()
    }

    pub fn find(&self, id: &str) -> Option<&Worker> {
        self.workers.iter().find(|w| w.id == id)
    }

    pub fn find_mut(&mut self, id: &str) -> Option<&mut Worker> {
        self.workers.iter_mut().find(|w| w.id == id)
    }

    /// Standby slots shown in the graph: none while orchestrator mode is off.
    pub fn slots(&self) -> Vec<Slot> {
        if self.enabled() {
            slots(&self.cfg)
        } else {
            vec![]
        }
    }

    /// The graph's nodes in order.
    pub fn items(&self) -> Vec<Item> {
        merge(&self.slots(), &self.workers)
    }

    /// Where the selection sits in the current item order. A ghost follows its slot (also when a
    /// worker has since taken it); `main` is only valid while the mode is on; a vanished
    /// identity lands on its last position, clamped.
    pub fn position(&self) -> Pos {
        let items = self.items();
        let found = match &self.sel {
            Sel::Main if self.enabled() => return Pos::Main,
            Sel::Live(id) => items
                .iter()
                .position(|it| matches!(it, Item::Live(i) if self.workers[*i].id == *id)),
            Sel::Ghost(key) => self.slots().iter().position(|s| s.key == *key),
            _ => None,
        };
        match found {
            Some(p) => Pos::At(p),
            None if items.is_empty() => Pos::Nothing,
            // `main` while the mode is off: the first live worker.
            None if self.sel == Sel::Main => Pos::At(0),
            None => Pos::At(self.sel_pos.min(items.len() - 1)),
        }
    }

    /// Index of the selected node in `items()` (`None` on `main` or with nothing to select).
    pub fn cursor(&self) -> Option<usize> {
        match self.position() {
            Pos::At(p) => Some(p),
            _ => None,
        }
    }

    pub fn on_main(&self) -> bool {
        self.position() == Pos::Main
    }

    /// The selected node (`None` while `main` is selected).
    pub fn selected_item(&self) -> Option<Item> {
        self.items().get(self.cursor()?).copied()
    }

    /// The selected live worker (`None` on a standby slot or `main`).
    pub fn selected_worker(&self) -> Option<&Worker> {
        match self.selected_item()? {
            Item::Live(i) => self.workers.get(i),
            Item::Ghost(_) => None,
        }
    }

    pub fn viewed(&self) -> Option<&Worker> {
        self.view.as_deref().and_then(|id| self.find(id))
    }

    pub fn panel_visible(&self) -> bool {
        !self.hidden && (self.enabled() || !self.workers.is_empty())
    }

    fn set_pos(&mut self, pos: Pos) {
        let items = self.items();
        match pos {
            Pos::Main => self.sel = Sel::Main,
            Pos::At(p) if p < items.len() => {
                self.sel_pos = p;
                self.sel = match items[p] {
                    Item::Live(i) => Sel::Live(self.workers[i].id.clone()),
                    Item::Ghost(si) => Sel::Ghost(self.slots()[si].key.clone()),
                };
            }
            _ => self.sel = Sel::None,
        }
    }

    /// Re-anchor the selection after the mode, the workers or the focus changed.
    pub fn clamp_selection(&mut self) {
        let pos = self.position();
        self.set_pos(pos);
    }

    /// Select the item at `index` of `items()` (clamped).
    pub fn select_index(&mut self, index: usize) {
        let last = self.items().len().checked_sub(1);
        self.set_pos(last.map_or(Pos::Nothing, |l| Pos::At(index.min(l))));
    }

    /// Select a live worker by id.
    pub fn select_worker(&mut self, id: &str) {
        if self.find(id).is_some() {
            self.sel = Sel::Live(id.to_string());
            self.clamp_selection();
        }
    }

    pub fn select_prev(&mut self) {
        match self.position() {
            Pos::Main => {}
            Pos::At(p) if p > 0 => self.set_pos(Pos::At(p - 1)),
            _ if self.enabled() => self.set_pos(Pos::Main),
            pos => self.set_pos(pos),
        }
    }

    pub fn select_next(&mut self) {
        let n = self.items().len();
        match self.position() {
            Pos::Main if n > 0 => self.set_pos(Pos::At(0)),
            Pos::At(p) => self.set_pos(Pos::At((p + 1).min(n - 1))),
            pos => self.set_pos(pos),
        }
    }

    fn upsert(
        &mut self,
        id: &str,
        session_id: &str,
        role: AgentRole,
        profile: Option<&str>,
        model: &str,
        task: &str,
    ) -> &mut Worker {
        // The name comes from the core (untrusted text): no control characters, bounded.
        let profile = profile
            .map(|p| {
                p.chars()
                    .filter(|c| !c.is_control())
                    .take(24)
                    .collect::<String>()
            })
            .filter(|p| !p.is_empty());
        if let Some(i) = self.workers.iter().position(|w| w.id == id) {
            let w = &mut self.workers[i];
            if !session_id.is_empty() {
                w.session_id = session_id.into();
            }
            if profile.is_some() {
                w.profile = profile;
            }
            return w;
        }
        if self.workers.len() >= MAX_WORKERS {
            if let Some(i) = self.workers.iter().position(|w| !w.running()) {
                self.workers.remove(i);
                self.clamp_selection();
            }
        }
        let mut w = Worker::new(id, session_id, role, model, task);
        w.profile = profile;
        self.workers.push(w);
        self.workers.last_mut().expect("just pushed")
    }

    /// `agent_started` without a profile.
    pub fn started(
        &mut self,
        id: &str,
        session_id: &str,
        role: AgentRole,
        model: &str,
        task: &str,
    ) -> String {
        self.started_as(id, session_id, role, None, model, task)
    }

    /// `agent_started`. Returns the inline notice for the orchestrator transcript.
    pub fn started_as(
        &mut self,
        id: &str,
        session_id: &str,
        role: AgentRole,
        profile: Option<&str>,
        model: &str,
        task: &str,
    ) -> String {
        let w = self.upsert(id, session_id, role, profile, model, task);
        let label = match &w.profile {
            Some(p) => format!("{p} ({})", role_name(w.role)),
            None => role_name(w.role).to_string(),
        };
        // Revive the panel if the user had hidden it.
        self.hidden = false;
        format!(
            "spawned {label} agent {id}: {}",
            truncate(first_line(task), 400)
        )
    }

    pub fn activity(&mut self, id: &str, kind: AgentActivityKind, summary: &str) {
        if let Some(w) = self.find_mut(id) {
            if w.running() {
                w.last_activity = Some((kind, first_line(summary).to_string()));
            }
        }
    }

    /// `agent_finished`. Returns the inline notice.
    pub fn finished(
        &mut self,
        id: &str,
        status: AgentStatus,
        summary: &str,
        usage: Option<TokenUsage>,
        cost_usd: Option<f64>,
        elapsed_ms: u64,
    ) -> String {
        // An end without a start (resumed session): keep a stub so the row exists.
        let w = self.upsert(id, "", AgentRole::General, None, "?", "");
        w.status = status;
        w.final_ms = Some(elapsed_ms);
        w.summary = Some(summary.to_string());
        w.cancelling = false;
        if usage.is_some() {
            w.usage = usage;
        }
        if cost_usd.is_some() {
            w.cost_usd = cost_usd;
        }
        let word = match status {
            AgentStatus::Done | AgentStatus::Running => "finished",
            AgentStatus::Failed => "failed",
            AgentStatus::Cancelled => "cancelled",
            AgentStatus::TimedOut => "timed out",
        };
        let mut meta = fmt_elapsed(elapsed_ms, true);
        if let Some(c) = cost_usd {
            meta.push_str(&format!(", {}", fmt_usd(c)));
        }
        let first = first_line(summary);
        let tail = if first.is_empty() {
            String::new()
        } else {
            format!(": {}", truncate(first, 400))
        };
        format!("{id} {word} ({meta}){tail}")
    }

    pub fn cost_update(&mut self, orchestrator_usd: f64, workers_usd: f64, saved: Option<f64>) {
        self.cost = Some(CostSplit {
            orchestrator_usd,
            workers_usd,
            saved_estimate_usd: saved,
        });
    }

    /// Route an event delivered under a worker's own session id into its transcript.
    /// Returns true when `session_id` belongs to a worker (the event is consumed).
    /// The worker running under this session id.
    pub fn worker_by_session(&self, session_id: &str) -> Option<&Worker> {
        self.workers
            .iter()
            .find(|w| !w.session_id.is_empty() && w.session_id == session_id)
    }

    pub fn route_worker_event(&mut self, session_id: &str, ev: &Event) -> bool {
        let Some(w) = self
            .workers
            .iter_mut()
            .find(|w| !w.session_id.is_empty() && w.session_id == session_id)
        else {
            return false;
        };
        match ev {
            Event::TextDelta { content } => w.transcript.push_text(content),
            Event::ReasoningDelta { content } => w.transcript.push_reasoning(content),
            Event::ToolCall { tool } => w.transcript.push_block(Block::Tool {
                id: tool.id.clone(),
                name: tool.name.clone(),
                args: tool.arguments.clone(),
                result: None,
                collapsed: true,
            }),
            Event::ToolResult {
                id,
                content,
                is_error,
                ..
            } => w.transcript.set_result(id, content.clone(), *is_error),
            Event::Error { error, .. } => w.transcript.push_block(Block::Error(error.clone())),
            Event::StatusUpdate { message } => {
                w.last_activity = Some((AgentActivityKind::Status, first_line(message).to_string()))
            }
            _ => {}
        }
        true
    }

    /// Merge an `agent.list` snapshot (e.g. after resuming or reconnecting).
    pub fn sync(&mut self, list: &[AgentSummary]) {
        for a in list {
            let known = self.find(&a.agent_id).is_some();
            let w = self.upsert(
                &a.agent_id,
                &a.session_id,
                a.role,
                a.profile.as_deref(),
                &a.model,
                &a.task,
            );
            if !known {
                w.base_ms = a.elapsed_ms;
            }
            if a.status != AgentStatus::Running || !w.running() {
                w.status = a.status;
                w.final_ms = Some(a.elapsed_ms);
            }
            if a.usage.is_some() {
                w.usage = a.usage.clone();
            }
            if a.cost_usd.is_some() {
                w.cost_usd = a.cost_usd;
            }
            if w.running() {
                if let Some(t) = &a.last_activity {
                    w.last_activity = Some((AgentActivityKind::Status, t.clone()));
                }
            }
            if a.summary.is_some() {
                w.summary = a.summary.clone();
            }
        }
        self.clamp_selection();
    }

    /// Plain-text listing for `/agents list`.
    pub fn describe(&self) -> String {
        if self.workers.is_empty() {
            return "no worker agents in this session".into();
        }
        let mut out = String::new();
        for w in &self.workers {
            let st = match w.status {
                AgentStatus::Running => "running",
                AgentStatus::Done => "done",
                AgentStatus::Failed => "failed",
                AgentStatus::Cancelled => "cancelled",
                AgentStatus::TimedOut => "timed out",
            };
            out.push_str(&format!(
                "{}  {:<7} {:<9} {:>6}  {}  {}\n",
                w.id,
                w.label(),
                st,
                fmt_elapsed(w.elapsed_ms(), false),
                short_model(&w.model),
                truncate(first_line(&w.task), 48)
            ));
        }
        out.trim_end().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pipishrimp_protocol::ToolCall;

    #[test]
    fn money_and_time_formats() {
        assert_eq!(fmt_usd(0.0), "$0.00");
        assert_eq!(fmt_usd(0.0042), "$0.0042");
        assert_eq!(fmt_usd(0.001), "$0.001");
        assert_eq!(fmt_usd(0.06), "$0.06");
        assert_eq!(fmt_usd(12.345), "$12.35");
        assert_eq!(fmt_elapsed(4200, true), "4.2s");
        assert_eq!(fmt_elapsed(12_900, false), "12s");
        assert_eq!(fmt_elapsed(65_000, false), "1m05s");
        assert_eq!(fmt_elapsed(3_720_000, false), "1h02m");
        assert_eq!(fmt_tokens(340), "340");
        assert_eq!(fmt_tokens(1234), "1.2k");
        assert_eq!(fmt_tokens(48_000), "48k");
        assert_eq!(fmt_tokens(2_100_000), "2.1M");
        let u = TokenUsage {
            input_tokens: 1234,
            output_tokens: 340,
            model: None,
            ..Default::default()
        };
        assert_eq!(fmt_usage(&u), "1.2k↑ 340↓");
    }

    #[test]
    fn model_names_are_shortened() {
        assert_eq!(short_model("claude-haiku-5-5"), "haiku-5-5");
        assert_eq!(short_model("claude-sonnet-4-20250514"), "sonnet-4");
        assert_eq!(short_model("openai/gpt-4.1-mini"), "gpt-4.1-mini");
        assert_eq!(short_model("deepseek-chat"), "deepseek-chat");
    }

    #[test]
    fn cost_label_rules() {
        let z = CostSplit::default();
        assert_eq!(cost_label(&z), None);
        assert_eq!(
            cost_label(&CostSplit {
                saved_estimate_usd: Some(0.0),
                ..z
            }),
            None
        );
        let c = CostSplit {
            orchestrator_usd: 0.42,
            workers_usd: 0.06,
            saved_estimate_usd: Some(0.31),
        };
        assert_eq!(
            cost_label(&c).unwrap(),
            "orch $0.42 · workers $0.06 · saved ≈ $0.31"
        );
        let c = CostSplit {
            saved_estimate_usd: None,
            ..c
        };
        assert_eq!(cost_label(&c).unwrap(), "orch $0.42 · workers $0.06");
        let c = CostSplit {
            saved_estimate_usd: Some(-0.1),
            ..c
        };
        assert_eq!(cost_label(&c).unwrap(), "orch $0.42 · workers $0.06");
    }

    #[test]
    fn lifecycle_and_notices() {
        let mut a = Agents::default();
        let n = a.started(
            "a1",
            "w1",
            AgentRole::Explore,
            "claude-haiku-5-5",
            "\n  find the auth code\nmore",
        );
        assert_eq!(n, "spawned explore agent a1: find the auth code");
        a.started("a2", "w2", AgentRole::Code, "m", "t");
        assert_eq!(a.running_count(), 2);
        a.activity(
            "a1",
            AgentActivityKind::Tool,
            "read_file src/lib.rs\nsecond",
        );
        assert_eq!(
            a.find("a1").unwrap().last_activity.as_ref().unwrap().1,
            "read_file src/lib.rs"
        );
        let u = TokenUsage {
            input_tokens: 10,
            output_tokens: 2,
            model: None,
            ..Default::default()
        };
        let n = a.finished(
            "a1",
            AgentStatus::Done,
            "found it\nmore",
            Some(u),
            Some(0.001),
            4200,
        );
        assert_eq!(n, "a1 finished (4.2s, $0.001): found it");
        assert_eq!(a.running_count(), 1);
        assert_eq!(a.find("a1").unwrap().elapsed_ms(), 4200);
        // activity after the end is ignored
        a.activity("a1", AgentActivityKind::Text, "late");
        assert_eq!(
            a.find("a1").unwrap().last_activity.as_ref().unwrap().1,
            "read_file src/lib.rs"
        );
        let n = a.finished("a2", AgentStatus::TimedOut, "", None, None, 600_000);
        assert_eq!(n, "a2 timed out (10m00s)");
        // finish without start creates a stub
        a.finished("zz", AgentStatus::Failed, "boom", None, None, 10);
        assert_eq!(a.workers.len(), 3);
        // restarting an id does not duplicate
        a.started("a1", "w1", AgentRole::Explore, "m", "again");
        assert_eq!(a.workers.len(), 3);
    }

    #[test]
    fn worker_events_route_by_session_id() {
        let mut a = Agents::default();
        a.started("a1", "w1", AgentRole::Explore, "m", "t");
        assert!(!a.route_worker_event(
            "other",
            &Event::TextDelta {
                content: "x".into()
            }
        ));
        assert!(a.route_worker_event(
            "w1",
            &Event::TextDelta {
                content: "he".into()
            }
        ));
        a.route_worker_event(
            "w1",
            &Event::TextDelta {
                content: "llo".into(),
            },
        );
        a.route_worker_event(
            "w1",
            &Event::ToolCall {
                tool: ToolCall {
                    id: "c".into(),
                    name: "grep".into(),
                    arguments: "{}".into(),
                    extra_content: None,
                },
            },
        );
        a.route_worker_event(
            "w1",
            &Event::ToolResult {
                id: "c".into(),
                content: "ok".into(),
                is_error: false,
                images: vec![],
            },
        );
        a.route_worker_event(
            "w1",
            &Event::ReasoningDelta {
                content: "hm".into(),
            },
        );
        let t = &a.find("a1").unwrap().transcript;
        assert_eq!(t.blocks.len(), 3);
        assert_eq!(t.blocks[0], Block::Assistant("hello".into()));
        assert!(matches!(&t.blocks[1], Block::Tool { result: Some((r, false)), .. } if r == "ok"));
    }

    #[test]
    fn transcript_is_bounded() {
        let mut t = Transcript::default();
        for i in 0..5000 {
            t.push_block(Block::Notice(format!("line {i}")));
        }
        assert!(t.line_count() <= TRANSCRIPT_MAX_LINES);
        assert_eq!(t.blocks.len(), TRANSCRIPT_MAX_LINES);
        assert!(matches!(t.blocks.last(), Some(Block::Notice(n)) if n == "line 4999"));
        assert!(matches!(t.blocks.first(), Some(Block::Notice(n)) if n == "line 3000"));
        // streaming one text block with many newlines trims from the front too
        let mut t = Transcript::default();
        for _ in 0..3000 {
            t.push_text("a\n");
        }
        assert_eq!(t.blocks.len(), 1);
        // a single huge block is cut to a bounded size
        let mut t = Transcript::default();
        t.push_text(&"é".repeat(400 * 1024));
        assert!(matches!(&t.blocks[0], Block::Assistant(s) if s.len() <= TEXT_BLOCK_MAX_BYTES));
        // huge tool results are truncated
        let mut t = Transcript::default();
        t.push_block(Block::Tool {
            id: "c".into(),
            name: "n".into(),
            args: "{}".into(),
            result: None,
            collapsed: true,
        });
        t.set_result("c", "x".repeat(100_000), false);
        assert!(
            matches!(&t.blocks[0], Block::Tool { result: Some((r, _)), .. } if r.len() < 40_000)
        );
    }

    #[test]
    fn sync_merges_snapshot() {
        let mut a = Agents::default();
        let s = AgentSummary {
            agent_id: "a1".into(),
            parent_session_id: "p".into(),
            session_id: "w1".into(),
            role: AgentRole::Review,
            model: "m".into(),
            task: "t".into(),
            profile: Some("tester\u{1b}[31m".into()),
            status: AgentStatus::Running,
            elapsed_ms: 5000,
            usage: None,
            cost_usd: None,
            last_activity: Some("running tests".into()),
            summary: None,
        };
        a.sync(std::slice::from_ref(&s));
        assert_eq!(a.workers.len(), 1);
        assert!(a.find("a1").unwrap().elapsed_ms() >= 5000);
        // The profile name is shown cleaned (no control characters) and replaces the role label.
        assert_eq!(a.find("a1").unwrap().label(), "tester[31m");
        let done = AgentSummary {
            status: AgentStatus::Done,
            elapsed_ms: 7000,
            summary: Some("ok".into()),
            ..s
        };
        a.sync(&[done]);
        let w = a.find("a1").unwrap();
        assert_eq!(
            (w.status, w.elapsed_ms(), w.summary.as_deref()),
            (AgentStatus::Done, 7000, Some("ok"))
        );
    }

    #[test]
    fn profile_name_labels_the_worker_and_the_spawn_notice() {
        let mut a = Agents::default();
        let n = a.started_as("a1", "w1", AgentRole::Review, Some("tester"), "m", "run it");
        assert_eq!(n, "spawned tester (review) agent a1: run it");
        let n = a.started("a2", "w2", AgentRole::Code, "m", "fix");
        assert_eq!(n, "spawned code agent a2: fix");
        assert_eq!(a.find("a1").unwrap().label(), "tester");
        assert_eq!(a.find("a2").unwrap().label(), "code");
        assert!(a.describe().contains("tester"), "{}", a.describe());
        // An over-long name from the core is bounded.
        a.started_as(
            "a3",
            "w3",
            AgentRole::Code,
            Some(&"x".repeat(100)),
            "m",
            "t",
        );
        assert_eq!(a.find("a3").unwrap().label().chars().count(), 24);
    }

    fn orch(enabled: bool) -> Agents {
        let mut a = Agents::default();
        a.cfg.enabled = enabled;
        a
    }

    fn add(a: &mut Agents, id: &str, role: AgentRole) {
        a.workers.push(Worker::new(id, "", role, "m", "t"));
    }

    fn finish(a: &mut Agents, id: &str) {
        a.find_mut(id).unwrap().status = AgentStatus::Done;
    }

    #[test]
    fn selection_stays_on_the_worker_when_the_slot_owner_finishes() {
        let mut a = orch(true);
        add(&mut a, "a", AgentRole::Explore);
        add(&mut a, "b", AgentRole::Explore);
        a.select_index(0);
        assert_eq!(a.selected_worker().unwrap().id, "a");
        finish(&mut a, "a");
        // b now owns the explore slot (index 0); a moved to the tail.
        assert_eq!(a.items()[0], Item::Live(1));
        assert_eq!(a.selected_worker().unwrap().id, "a", "still a, not b");
        assert_eq!(a.cursor(), Some(a.items().len() - 1));
        a.clamp_selection();
        assert_eq!(a.sel, Sel::Live("a".into()));
        // Up/Down move relative to the current order.
        a.select_prev();
        assert_eq!(a.cursor(), Some(a.items().len() - 2));
    }

    #[test]
    fn a_selected_ghost_follows_its_slot_to_the_live_node() {
        let mut a = orch(true);
        a.select_index(1); // code standby
        assert_eq!(a.sel, Sel::Ghost("code".into()));
        assert!(a.selected_worker().is_none());
        add(&mut a, "c", AgentRole::Code);
        assert_eq!(a.selected_worker().unwrap().id, "c");
        a.clamp_selection();
        assert_eq!(a.sel, Sel::Live("c".into()));
        assert_eq!(a.cursor(), Some(1));
    }

    #[test]
    fn stale_main_is_not_selectable_after_the_mode_goes_off() {
        let mut a = orch(true);
        add(&mut a, "a", AgentRole::Code);
        a.sel = Sel::Main;
        assert!(a.on_main());
        a.cfg.enabled = false;
        assert!(!a.on_main());
        assert_eq!(a.selected_worker().unwrap().id, "a");
        a.clamp_selection();
        assert_eq!(a.sel, Sel::Live("a".into()));
        a.select_prev(); // nothing above the first worker with the mode off
        assert_eq!(a.selected_worker().unwrap().id, "a");
        // the same with no workers: nothing selected, nothing panics
        let mut e = orch(true);
        e.sel = Sel::Main;
        e.cfg.enabled = false;
        e.clamp_selection();
        assert_eq!(e.sel, Sel::None);
        assert!(e.selected_item().is_none() && !e.on_main());
        e.select_next();
        e.select_prev();
        assert_eq!(e.position(), Pos::Nothing);
    }

    #[test]
    fn a_vanished_worker_clamps_and_main_navigation_works() {
        let mut a = orch(false);
        add(&mut a, "a", AgentRole::Code);
        add(&mut a, "b", AgentRole::Code);
        a.select_index(1);
        a.workers.remove(1);
        assert_eq!(a.selected_worker().unwrap().id, "a");
        a.workers.clear();
        a.clamp_selection();
        assert_eq!(a.position(), Pos::Nothing);
        let mut m = orch(true);
        m.select_index(0);
        m.select_prev();
        assert!(m.on_main());
        m.select_next();
        assert_eq!(m.cursor(), Some(0));
    }
}
