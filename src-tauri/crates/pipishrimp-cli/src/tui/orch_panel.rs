//! `/orchestrate` panel: tabs for the main agent, the sub-agents' default and the four worker
//! roles; the model list of the selected tab below. While it is open it owns the keyboard (see
//! `ChatState::orch_key`), so no key reaches the input box or the history. Every Enter saves the
//! choice at once to the persisted `[orchestrator]` config (never the API key).

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::commands::{clip, ArgData};
use super::state::{Action, ChatState};
use crate::onboarding::config::OrchestratorSettings;
use crate::orchestrator;

/// Tallest the panel gets (borders included).
pub const MAX_H: u16 = 14;
/// `main` -> orchestratorModel, `subs` -> defaultWorkerModel, the rest -> workerModels[role].
pub const TABS: [&str; 6] = ["main", "subs", "explore", "code", "review", "general"];
const PAGE: usize = 7;
const FOOTER: &str = "←→ agent · ↑↓ model · Enter apply · Del inherit · Esc close";

pub struct OrchPanel {
    pub tab: usize,
    pub sel: usize,
    pub filter: String,
    /// Last action (or the model-list fallback note), shown above the footer.
    pub status: Option<String>,
    /// What is saved right now (the panel is the writer while it is open).
    pub settings: OrchestratorSettings,
}

/// One row of the model list; `id` is `None` for the `inherit` entry.
pub struct Entry {
    pub id: Option<String>,
    pub text: String,
}

impl OrchPanel {
    pub fn new(settings: OrchestratorSettings) -> Self {
        OrchPanel {
            tab: 0,
            sel: 0,
            filter: String::new(),
            status: None,
            settings,
        }
    }

    /// The model the tab was given by the user (`None` = inherit).
    pub fn assigned(&self, tab: usize) -> Option<String> {
        let s = &self.settings;
        match tab {
            0 => s.orchestrator_model.clone(),
            1 => s
                .worker_model_chosen
                .then(|| s.default_worker_model.clone())
                .flatten(),
            _ => s.worker_models.get(TABS[tab]).cloned(),
        }
    }

    /// The suggested worker default (stored by `/orchestrate on`) until the user chooses.
    pub fn suggested(&self, tab: usize) -> Option<String> {
        let s = &self.settings;
        (tab == 1 && !s.worker_model_chosen)
            .then(|| s.default_worker_model.clone())
            .flatten()
    }

    fn tab_value(&self, tab: usize) -> String {
        match (self.assigned(tab), self.suggested(tab)) {
            (Some(m), _) => m,
            (None, Some(m)) => format!("sugg:{m}"),
            _ => "inherit".into(),
        }
    }

    /// `inherit` first, then the models (live list, or the built-in suggestions), filtered by
    /// what was typed. The current and suggested ids are always present.
    pub fn entries(&self, data: &ArgData, session: Option<&str>) -> Vec<Entry> {
        let (cur, sug) = (self.assigned(self.tab), self.suggested(self.tab));
        let base = if data.models.is_empty() {
            &data.model_fallback
        } else {
            &data.models
        };
        let mut ids: Vec<String> = Vec::new();
        for m in cur.iter().chain(sug.iter()).chain(base.iter()) {
            if !ids.contains(m) {
                ids.push(m.clone());
            }
        }
        let f = self.filter.to_lowercase();
        let mut out = Vec::new();
        if f.is_empty() {
            let what = match self.tab {
                0 => format!("session model ({})", session.unwrap_or("default")),
                1 => "main model".to_string(),
                _ => "subs default".to_string(),
            };
            out.push(Entry {
                id: None,
                text: format!(
                    "{}inherit · {what}",
                    if cur.is_none() && sug.is_none() {
                        "✓ "
                    } else {
                        "  "
                    }
                ),
            });
        }
        for id in ids.into_iter().filter(|i| i.to_lowercase().contains(&f)) {
            let mark = if cur.as_ref() == Some(&id) {
                "✓ "
            } else {
                "  "
            };
            let tag = if sug.as_ref() == Some(&id) {
                "  (suggested)"
            } else {
                ""
            };
            out.push(Entry {
                text: format!("{mark}{id}{tag}"),
                id: Some(id),
            });
        }
        out
    }

    /// Put the highlight on the tab's current model (or `inherit`).
    fn select_current(&mut self, data: &ArgData, session: Option<&str>) {
        let cur = self.assigned(self.tab).or_else(|| self.suggested(self.tab));
        let e = self.entries(data, session);
        self.sel = cur
            .and_then(|c| e.iter().position(|x| x.id.as_ref() == Some(&c)))
            .unwrap_or(0);
    }

    fn switch(&mut self, to: usize, data: &ArgData, session: Option<&str>) {
        self.tab = to % TABS.len();
        self.filter.clear();
        self.select_current(data, session);
    }

    /// Give the selected tab `id` (`None` = inherit) and save it. The new settings.
    fn apply(&mut self, id: Option<&str>) -> OrchestratorSettings {
        let name = TABS[self.tab];
        let mut s = self.settings.clone();
        match self.tab {
            0 => orchestrator::set_main_model(&mut s, id.unwrap_or("none")),
            1 => {
                let _ = orchestrator::set_worker_model(&mut s, "default", id.unwrap_or("none"));
                // An explicit `inherit` is a choice too: no suggestion comes back.
                s.worker_model_chosen = true;
            }
            _ => {
                let _ = orchestrator::set_worker_model(&mut s, name, id.unwrap_or("none"));
            }
        }
        s.worker_hint_shown = true;
        let saved = crate::onboarding::config::save_orchestrator(s.clone());
        self.settings = s.clone();
        self.status = Some(format!(
            "{name} -> {} {}",
            id.unwrap_or("inherit"),
            if saved {
                "saved"
            } else {
                "(this session only)"
            }
        ));
        s
    }
}

impl ChatState {
    /// Refresh the `(current)` / `(suggested)` marks of the typed `/orchestrate worker|main ` menus.
    pub fn orch_refresh_marks(&mut self) {
        let s = orchestrator::saved();
        let worker = s.default_worker_model.clone();
        self.arg_data.worker_current = if s.worker_chosen() {
            worker.clone()
        } else {
            None
        };
        self.arg_data.worker_suggested = if s.worker_chosen() { None } else { worker };
        self.arg_data.main_current = s.orchestrator_model.clone().or_else(|| self.model.clone());
    }

    /// `/orchestrate status` text: mode and where the main and worker models come from.
    pub fn orch_status_text(&self) -> String {
        format!(
            "orchestrator mode {}\n{}\n  change: /orchestrate (panel), /orchestrate main|worker <id>",
            if self.agents.enabled() { "on" } else { "off" },
            orchestrator::choices_text(&orchestrator::saved(), self.model.as_deref())
        )
    }

    /// Open the panel (the caller has checked that no turn is running) and ask for the live list.
    pub fn orch_open(&mut self) {
        let mut p = OrchPanel::new(orchestrator::saved());
        if self.model_source.is_none() {
            p.status = Some("no key to list models with: built-in suggestions".into());
        } else if self.models_fetch == super::menu::Fetch::Idle {
            self.models_fetch = super::menu::Fetch::Wanted;
        }
        let data = self.arg_data();
        p.select_current(&data, self.model.as_deref());
        self.orch_panel = Some(p);
    }

    /// Every key while the panel is open. Nothing falls through to the input or the history.
    pub fn orch_key(&mut self, key: KeyEvent) -> Action {
        let Some(mut p) = self.orch_panel.take() else {
            return Action::None;
        };
        let data = self.arg_data();
        let session = self.model.clone();
        let session = session.as_deref();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let n = p.entries(&data, session).len();
        let mut action = Action::None;
        let mut keep = true;
        match key.code {
            KeyCode::Char('c') if ctrl => keep = false,
            KeyCode::Esc if p.filter.is_empty() => keep = false,
            KeyCode::Esc => {
                p.filter.clear();
                p.sel = 0;
            }
            KeyCode::Left | KeyCode::BackTab => {
                let t = (p.tab + TABS.len() - 1) % TABS.len();
                p.switch(t, &data, session);
            }
            KeyCode::Right | KeyCode::Tab => {
                let t = p.tab + 1;
                p.switch(t, &data, session);
            }
            KeyCode::Up if n > 0 => p.sel = (p.sel + n - 1) % n,
            KeyCode::Down if n > 0 => p.sel = (p.sel + 1) % n,
            KeyCode::PageUp => p.sel = p.sel.saturating_sub(PAGE),
            KeyCode::PageDown => p.sel = (p.sel + PAGE).min(n.saturating_sub(1)),
            KeyCode::Home => p.sel = 0,
            KeyCode::End => p.sel = n.saturating_sub(1),
            KeyCode::Enter => {
                let e = p.entries(&data, session);
                let pick = match e.get(p.sel) {
                    Some(x) => Some(x.id.clone()),
                    // A filter that matches nothing: the typed text is a custom id.
                    None => orchestrator::clean_model_id(&p.filter).map(Some),
                };
                match pick {
                    Some(id) => {
                        action = Action::OrchSync(p.apply(id.as_deref()));
                        p.filter.clear();
                        p.select_current(&data, session);
                    }
                    None => p.status = Some("not a usable model id".into()),
                }
            }
            KeyCode::Delete => action = Action::OrchSync(p.apply(None)),
            KeyCode::Backspace => {
                p.filter.pop();
                p.sel = 0;
            }
            KeyCode::Char(c) if !ctrl && !alt && !c.is_control() && p.filter.len() < 64 => {
                p.filter.push(c);
                p.sel = 0;
            }
            _ => {}
        }
        if keep {
            self.orch_panel = Some(p);
        }
        if matches!(action, Action::OrchSync(_)) {
            self.orch_refresh_marks();
        }
        action
    }
}

fn cw(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

fn pad(s: &str, w: usize) -> String {
    format!("{s}{}", " ".repeat(w.saturating_sub(cw(s))))
}

/// The tab row and the (dim) value row, scrolled sideways so the selected tab is visible.
fn tab_lines(p: &OrchPanel, w: usize) -> (Line<'static>, Line<'static>) {
    let cells: Vec<(String, String)> = (0..TABS.len())
        .map(|i| (format!(" {} ", TABS[i]), clip(&p.tab_value(i), 16)))
        .collect();
    let width = |i: usize| cw(&cells[i].0).max(cw(&cells[i].1) + 1);
    let mut start = 0;
    while start < p.tab && (start..=p.tab).map(|i| width(i) + 1).sum::<usize>() > w {
        start += 1;
    }
    let (mut top, mut vals) = (Vec::new(), Vec::new());
    let mut used = 0;
    for (i, (label, value)) in cells.iter().enumerate().skip(start) {
        let cwid = width(i);
        if used + cwid > w {
            break;
        }
        let style = if i == p.tab {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default()
        };
        top.push(Span::styled(pad(&clip(label, cwid), cwid), style));
        vals.push(Span::styled(
            pad(&format!(" {value}"), cwid),
            Style::default().add_modifier(Modifier::DIM),
        ));
        top.push(Span::raw(" "));
        vals.push(Span::raw(" "));
        used += cwid + 1;
    }
    (Line::from(top), Line::from(vals))
}

/// The panel's lines for an inner area of `w` x `h`; fewer lines survive on small terminals.
pub fn panel_lines(
    p: &OrchPanel,
    data: &ArgData,
    session: Option<&str>,
    w: usize,
    h: usize,
) -> Vec<Line<'static>> {
    if w == 0 || h == 0 {
        return vec![];
    }
    let dim = Style::default().add_modifier(Modifier::DIM);
    let (tabs, vals) = tab_lines(p, w);
    let footer = Line::from(Span::styled(clip(FOOTER, w), dim));
    let name = TABS[p.tab];
    let header_text = if !p.filter.is_empty() {
        format!("model for {name}  filter: {}", p.filter)
    } else {
        format!("model for {name}  (type to filter)")
    };
    let header = Line::from(Span::styled(
        clip(&header_text, w),
        Style::default().add_modifier(Modifier::BOLD),
    ));
    let status = p.status.as_ref().map(|s| {
        Line::from(Span::styled(
            clip(&format!("· {s}"), w),
            Style::default().fg(Color::Cyan),
        ))
    });
    match h {
        1 => return vec![tabs],
        2 => return vec![tabs, footer],
        3 => return vec![tabs, vals, footer],
        4 => return vec![tabs, vals, header, footer],
        _ => {}
    }
    let with_status = h >= 7;
    let rows = h - 4 - usize::from(with_status);
    let entries = p.entries(data, session);
    let n = entries.len();
    let top = p.sel.saturating_sub(rows / 2).min(n.saturating_sub(rows));
    let mut out = vec![tabs, vals, header];
    for (i, e) in entries.iter().enumerate().skip(top).take(rows) {
        let selected = i == p.sel;
        let mut text = format!("{} {}", if selected { "›" } else { " " }, e.text);
        text = pad(&clip(&text, w), w);
        let more_above = i == top && top > 0;
        let more_below = i + 1 == top + rows && top + rows < n;
        if (more_above || more_below) && w > 2 {
            let mut c = clip(&text, w - 2);
            c = pad(&c, w - 1);
            c.push(if more_above { '▲' } else { '▼' });
            text = c;
        }
        let style = if selected {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        out.push(Line::from(Span::styled(text, style)));
    }
    if n == 0 {
        out.push(Line::from(Span::styled(
            clip("no match (Enter uses what you typed as the model id)", w),
            dim,
        )));
    }
    while out.len() < h - 1 - usize::from(with_status) {
        out.push(Line::raw(""));
    }
    if with_status {
        out.push(status.unwrap_or_else(|| Line::raw("")));
    }
    out.push(footer);
    out.truncate(h);
    out
}

/// Draw the panel as a bordered box directly above the input box.
pub fn draw(
    f: &mut Frame,
    bounds: Rect,
    input_area: Rect,
    p: &OrchPanel,
    data: &ArgData,
    session: Option<&str>,
) {
    let avail = input_area.y.saturating_sub(bounds.y);
    let h = avail.min(MAX_H);
    if h < 3 || input_area.width < 3 {
        return;
    }
    let r = Rect::new(input_area.x, input_area.y - h, input_area.width, h);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" orchestrator ");
    let inner = block.inner(r);
    f.render_widget(Clear, r);
    f.render_widget(block, r);
    let lines = panel_lines(
        p,
        data,
        session,
        inner.width as usize,
        inner.height as usize,
    );
    f.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onboarding::config;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn temp_cfg() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        config::save(&config::Config {
            provider: Some("anthropic".into()),
            ..Default::default()
        })
        .unwrap();
        dir
    }
    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }
    fn chat(models: usize) -> ChatState {
        let mut s = ChatState {
            model: Some("sess".into()),
            ..Default::default()
        };
        s.arg_data.models = (0..models).map(|i| format!("model-{i:02}")).collect();
        s.orch_open();
        s
    }
    fn panel(s: &ChatState) -> &OrchPanel {
        s.orch_panel.as_ref().unwrap()
    }
    fn dump(s: &ChatState, w: u16, h: u16) -> (String, Terminal<TestBackend>) {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| super::super::render::draw(f, s)).unwrap();
        let b = t.backend().buffer().clone();
        let text = (0..b.area.height)
            .map(|y| {
                (0..b.area.width)
                    .map(|x| b[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        (text, t)
    }

    #[test]
    fn tabs_wrap_and_every_tab_applies_and_persists() {
        let _d = temp_cfg();
        let mut s = chat(3);
        assert_eq!(panel(&s).tab, 0);
        s.on_key(key(KeyCode::Left));
        assert_eq!(panel(&s).tab, 5, "wraps backwards");
        s.on_key(key(KeyCode::Right));
        assert_eq!(panel(&s).tab, 0, "wraps forwards");
        // Set every tab to a different model: Enter saves immediately and keeps the panel open.
        for (i, want) in ["m-a", "m-b", "m-c", "m-d", "m-e", "m-f"]
            .iter()
            .enumerate()
        {
            assert_eq!(panel(&s).tab, i);
            s.on_key(key(KeyCode::Char('m')));
            s.on_key(key(KeyCode::Char('-')));
            s.on_key(key(KeyCode::Char(want.chars().last().unwrap())));
            // No match: the typed text is a custom id.
            let a = s.on_key(key(KeyCode::Enter));
            assert!(matches!(a, Action::OrchSync(_)), "{a:?}");
            assert!(s.orch_panel.is_some());
            let saved = orchestrator::saved();
            let got = match i {
                0 => saved.orchestrator_model,
                1 => saved.default_worker_model,
                _ => saved.worker_models.get(TABS[i]).cloned(),
            };
            assert_eq!(got.as_deref(), Some(*want), "tab {i}");
            s.on_key(key(KeyCode::Tab));
        }
        let wire = config::load_orchestrator();
        assert_eq!(wire.orchestrator_model.as_deref(), Some("m-a"));
        assert_eq!(wire.default_worker_model.as_deref(), Some("m-b"));
        assert_eq!(
            wire.worker_models.get("review").map(String::as_str),
            Some("m-e")
        );
        assert!(orchestrator::saved().worker_model_chosen);
        // The status line names the last action.
        assert!(panel(&s)
            .status
            .as_deref()
            .unwrap()
            .contains("general -> m-f saved"));
    }

    #[test]
    fn inherit_filter_and_esc_order() {
        let _d = temp_cfg();
        let mut s = chat(12);
        s.on_key(key(KeyCode::Right)); // subs
        s.on_key(key(KeyCode::Down)); // model-00 (inherit is first)
        assert!(matches!(s.on_key(key(KeyCode::Enter)), Action::OrchSync(_)));
        assert_eq!(
            orchestrator::saved().default_worker_model.as_deref(),
            Some("model-00")
        );
        // The current model is highlighted again after applying (✓ mark).
        let e = panel(&s).entries(&s.arg_data(), Some("sess"));
        assert!(e[panel(&s).sel].text.starts_with("✓ model-00"));
        // Delete resets to inherit; a chosen inherit never brings the suggestion back.
        // ('d' is NOT special: it starts a filter, so ids like "deepseek" can be typed.)
        assert!(matches!(
            s.on_key(key(KeyCode::Delete)),
            Action::OrchSync(_)
        ));
        let o = orchestrator::saved();
        assert!(o.default_worker_model.is_none() && o.worker_model_chosen);
        assert!(panel(&s)
            .status
            .as_deref()
            .unwrap()
            .contains("subs -> inherit"));
        s.on_key(key(KeyCode::Right)); // explore
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Enter));
        assert_eq!(
            orchestrator::saved()
                .worker_models
                .get("explore")
                .map(String::as_str),
            Some("model-00")
        );
        s.on_key(key(KeyCode::Delete));
        assert!(orchestrator::saved().worker_models.is_empty());
        // Filter: characters narrow the list, Backspace edits it, Esc clears before closing.
        s.on_key(key(KeyCode::Char('1')));
        let names: Vec<String> = panel(&s)
            .entries(&s.arg_data(), None)
            .into_iter()
            .map(|e| e.text.trim().to_string())
            .collect();
        assert_eq!(names, ["model-01", "model-10", "model-11"]);
        s.on_key(key(KeyCode::Char('1')));
        assert_eq!(panel(&s).entries(&s.arg_data(), None).len(), 1);
        s.on_key(key(KeyCode::Backspace));
        assert_eq!(panel(&s).filter, "1");
        s.on_key(key(KeyCode::Esc));
        assert!(
            panel(&s).filter.is_empty() && s.orch_panel.is_some(),
            "first Esc clears the filter"
        );
        s.on_key(key(KeyCode::Esc));
        assert!(s.orch_panel.is_none(), "second Esc closes");
    }

    #[test]
    fn a_d_starts_the_filter_so_ids_like_deepseek_can_be_typed() {
        let _d = temp_cfg();
        let mut s = chat(3);
        for c in "deep".chars() {
            s.on_key(key(KeyCode::Char(c)));
        }
        assert_eq!(panel(&s).filter, "deep");
    }

    #[test]
    fn suggested_current_and_navigation_keys() {
        let _d = temp_cfg();
        let mut o = orchestrator::saved();
        o.default_worker_model = Some("model-03".into());
        assert!(config::save_orchestrator(o));
        let mut s = chat(5);
        s.on_key(key(KeyCode::Right));
        let e = panel(&s).entries(&s.arg_data(), None);
        assert!(e.iter().any(|x| x.text.contains("model-03  (suggested)")));
        assert!(
            !e.iter().any(|x| x.text.starts_with("✓ model-03")),
            "suggested is not current"
        );
        assert_eq!(e[panel(&s).sel].id.as_deref(), Some("model-03"));
        s.on_key(key(KeyCode::Home));
        assert_eq!(panel(&s).sel, 0);
        s.on_key(key(KeyCode::Up));
        assert_eq!(panel(&s).sel, 5, "Up wraps to the last of inherit + 5");
        s.on_key(key(KeyCode::Down));
        assert_eq!(panel(&s).sel, 0);
        s.on_key(key(KeyCode::End));
        assert_eq!(panel(&s).sel, 5);
        s.on_key(key(KeyCode::PageUp));
        assert_eq!(panel(&s).sel, 0);
        s.on_key(key(KeyCode::PageDown));
        assert_eq!(panel(&s).sel, 5);
    }

    #[test]
    fn keys_never_reach_the_input_or_history_and_ctrl_c_only_closes() {
        let _d = temp_cfg();
        let mut s = chat(4);
        s.history.push("earlier message");
        s.input.set("typed");
        let cur = s.input.cursor();
        s.orch_open();
        for k in [
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::Tab,
            KeyCode::BackTab,
            KeyCode::PageUp,
            KeyCode::Backspace,
            KeyCode::Char('z'),
        ] {
            let a = s.on_key(key(k));
            assert_eq!(a, Action::None, "{k:?}");
            assert_eq!(s.input.text(), "typed", "{k:?}");
            assert_eq!(s.input.cursor(), cur, "{k:?}");
            assert!(!s.history.browsing(), "{k:?}");
        }
        s.on_paste("pasted");
        assert_eq!(s.input.text(), "typed");
        assert!(
            s.menu_view().is_none(),
            "no command popup while the panel is open"
        );
        let a = s.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(a, Action::None, "Ctrl-C neither quits nor cancels");
        assert!(s.orch_panel.is_none());
        assert_eq!(s.input.text(), "typed");
    }

    #[test]
    fn closes_on_session_reset_and_failed_fetch_is_shown_in_the_panel() {
        let _d = temp_cfg();
        let mut s = chat(2);
        s.arg_data.models.clear();
        s.arg_data.model_fallback = vec!["builtin-1".into()];
        s.set_models(Err("network error".into()));
        assert!(panel(&s)
            .status
            .as_deref()
            .unwrap()
            .contains("built-in suggestions"));
        let e = panel(&s).entries(&s.arg_data(), None);
        assert_eq!(e[1].id.as_deref(), Some("builtin-1"));
        s.reset_session("s2".into());
        assert!(s.orch_panel.is_none());
    }

    #[test]
    fn opening_asks_for_the_live_list_once() {
        let _d = temp_cfg();
        let mut s = ChatState {
            model_source: Some(super::super::menu::ModelSource {
                style: crate::onboarding::providers::Style::Anthropic,
                base_url: "http://x".into(),
                api_key: "k".into(),
            }),
            ..Default::default()
        };
        s.orch_open();
        assert!(s.take_models_request().is_some());
        assert!(s.take_models_request().is_none());
        s.set_models(Ok(vec!["live-1".into()]));
        assert_eq!(
            panel(&s).entries(&s.arg_data(), None)[1].id.as_deref(),
            Some("live-1")
        );
    }

    #[test]
    fn renders_at_many_sizes_through_the_real_draw_path() {
        let _d = temp_cfg();
        let mut s = chat(30);
        for (w, h) in [
            (40u16, 8u16),
            (40, 24),
            (80, 8),
            (80, 24),
            (200, 8),
            (200, 24),
            (3, 3),
            (10, 5),
        ] {
            let (text, _) = dump(&s, w, h);
            if w >= 40 && h >= 8 {
                assert!(text.contains("main"), "{w}x{h}\n{text}");
            }
            if w >= 80 && h == 24 {
                for t in TABS {
                    assert!(text.contains(t), "{w}x{h} {t}\n{text}");
                }
                assert!(
                    text.contains("orchestrator") && text.contains("inherit"),
                    "{text}"
                );
                assert!(
                    text.contains("←→ agent") && text.contains("Esc close"),
                    "{text}"
                );
                assert!(text.contains('▼') && !text.contains('▲'), "{text}");
            }
        }
        // Scrolled to the end: the up marker shows, the down marker is gone.
        s.on_key(key(KeyCode::End));
        let (text, _) = dump(&s, 80, 24);
        assert!(
            text.contains('▲') && !text.contains('▼') && text.contains("model-29"),
            "{text}"
        );
        // The selected tab is reverse + bold; a model's mark and tab value show.
        s.on_key(key(KeyCode::Right));
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Enter));
        let (text, t) = dump(&s, 80, 24);
        assert!(
            text.contains("✓ model-00") && text.contains("subs -> model-00 saved"),
            "{text}"
        );
        let b = t.backend().buffer().clone();
        let hl = (0..b.area.height).any(|y| {
            (0..b.area.width).any(|x| {
                let c = &b[(x, y)];
                c.symbol() == "s"
                    && c.modifier.contains(Modifier::REVERSED | Modifier::BOLD)
                    && b[(x + 1, y)].symbol() == "u"
            })
        });
        assert!(hl, "selected tab highlighted\n{text}");
        // Tiny areas never panic, whatever is open.
        for w in 1..30u16 {
            for h in 1..12u16 {
                let _ = dump(&s, w, h);
            }
        }
    }

    #[test]
    fn status_text_names_the_models() {
        let _d = temp_cfg();
        let s = chat(2);
        assert!(s.orch_status_text().contains("main agent model"));
    }
}
