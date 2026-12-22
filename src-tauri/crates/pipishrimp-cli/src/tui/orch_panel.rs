//! `/orchestrate` panel: tabs for the main agent, the sub-agents' default, the four worker
//! roles and one per worker profile; the model list of the selected tab below. While it is open it owns the keyboard (see
//! `ChatState::orch_key`), so no key reaches the input box or the history. Every Enter saves the
//! choice at once to the persisted `[orchestrator]` config (never the API key).

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use pipishrimp_protocol::AgentRole;

use super::commands::{clip, ArgData};
use super::panel::role_color;
use super::state::{Action, ChatState};
use crate::onboarding::config::OrchestratorSettings;
use crate::orchestrator;

/// Tallest the panel gets (borders included).
pub const MAX_H: u16 = 14;
/// `main` -> orchestratorModel, `subs` -> defaultWorkerModel, the next four ->
/// workerModels[role]; every further tab is a worker profile (its own model).
pub const TABS: [&str; 6] = ["main", "subs", "explore", "code", "review", "general"];
const PAGE: usize = 7;
const PROFILE_HINT: &str = "name your own workers: /orchestrate profile add <name> <role>";
const FOOTER: &str = "←→ agent · ↑↓ model · Enter apply · Del inherit · Esc close";

/// The list `row_ids` was taken from. A model id is followed only while the tab, agent menu
/// and filter stay the same; any of those changing is a new list, so `sel` stays an index.
struct RowList {
    tab: usize,
    agent: Option<&'static str>,
    filter: String,
}

pub struct OrchPanel {
    pub tab: usize,
    pub sel: usize,
    /// Ids of the rows `sel` was chosen against (`None` is inherit, or the "asking…" placeholder).
    /// The model list loads in the background; the same id stays highlighted when rows shift.
    row_ids: Vec<Option<String>>,
    rows_for: RowList,
    pub filter: String,
    /// Last action (or the model-list fallback note), shown above the footer.
    pub status: Option<String>,
    /// What is saved right now (the panel is the writer while it is open).
    pub settings: OrchestratorSettings,
    /// External coding agents found on PATH that can run a worker: (binary, display name).
    pub agents: Vec<(&'static str, &'static str)>,
    /// Set after Enter on an agent: the list shows that agent's own models.
    pub agent_menu: Option<&'static str>,
    /// Each agent's own model list, fetched in the background the first time its menu opens.
    pub agent_models: AgentModels,
    /// Whether opening an agent's menu may run its model-list command (off in tests).
    pub fetch_agent_models: bool,
}

/// `None` while the list is being fetched.
pub type AgentModels =
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<&'static str, Option<Vec<String>>>>>;

/// One row of the model list; `id` is `None` for the `inherit` entry.
pub struct Entry {
    pub id: Option<String>,
    pub text: String,
}

impl OrchPanel {
    pub fn new(settings: OrchestratorSettings) -> Self {
        // tests never depend on (or start) what happens to be installed on the machine
        let path = if cfg!(test) {
            Default::default()
        } else {
            std::env::var_os("PATH").unwrap_or_default()
        };
        let agents = pipishrimp_core::external::scan(&path)
            .into_iter()
            .filter(|f| f.agent.unattended.is_some())
            .map(|f| (f.agent.binary, f.agent.name))
            .collect();
        OrchPanel {
            tab: 0,
            sel: 0,
            row_ids: Vec::new(),
            rows_for: RowList {
                tab: 0,
                agent: None,
                filter: String::new(),
            },
            filter: String::new(),
            status: None,
            settings,
            agents,
            agent_menu: None,
            agent_models: Default::default(),
            fetch_agent_models: !cfg!(test),
        }
    }

    /// The models offered for `agent`: `claude` takes its aliases and the provider's claude ids;
    /// the others print their own list (`None` while it is being fetched).
    fn models_for(&self, agent: &str, data: &ArgData) -> Option<Vec<String>> {
        if agent == "claude" {
            let base = if data.models.is_empty() {
                &data.model_fallback
            } else {
                &data.models
            };
            let mut out: Vec<String> = ["sonnet", "opus", "haiku"].map(String::from).to_vec();
            // only ids the claude CLI takes as they are (`claude-sonnet-5-5`), not a gateway's
            // `anthropic/claude-sonnet-5.5`
            out.extend(
                base.iter()
                    .filter(|m| {
                        m.starts_with("claude-")
                            && m.chars()
                                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                    })
                    .cloned(),
            );
            return Some(out);
        }
        self.agent_models
            .lock()
            .unwrap()
            .get(agent)
            .cloned()
            .flatten()
    }

    /// Start fetching `agent`'s model list once (a background thread; the list fills in later).
    fn fetch_models(&self, agent: &'static str) {
        if agent == "claude" || !self.fetch_agent_models {
            return;
        }
        let mut cache = self.agent_models.lock().unwrap();
        if cache.contains_key(agent) {
            return;
        }
        cache.insert(agent, None);
        let cache = self.agent_models.clone();
        std::thread::spawn(move || {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let list = pipishrimp_core::external::scan(&path)
                .into_iter()
                .find(|f| f.agent.binary == agent)
                .map(|f| {
                    pipishrimp_core::external::list_models(&f, std::time::Duration::from_secs(30))
                })
                .unwrap_or_default();
            cache.lock().unwrap().insert(agent, Some(list));
        });
    }

    /// The rows of an agent's model menu: its own default first, then its models.
    fn agent_entries(&self, agent: &str, data: &ArgData) -> Vec<Entry> {
        let cur = self.assigned(self.tab);
        let f = self.filter.to_lowercase();
        let mark = |id: &str| {
            if cur.as_deref() == Some(id) {
                "✓ "
            } else {
                "  "
            }
        };
        let mut out = Vec::new();
        let plain = format!("{}{agent}", pipishrimp_protocol::EXTERNAL_AGENT_PREFIX);
        if f.is_empty() {
            out.push(Entry {
                text: format!("{}default · {agent} picks its own model", mark(&plain)),
                id: Some(plain.clone()),
            });
        }
        match self.models_for(agent, data) {
            None => out.push(Entry {
                text: format!("  … asking {agent} for its models"),
                id: None,
            }),
            Some(list) => {
                for m in list.iter().filter(|m| m.to_lowercase().contains(&f)) {
                    let id = format!("{plain}:{m}");
                    out.push(Entry {
                        text: format!("{}{m}", mark(&id)),
                        id: Some(id),
                    });
                }
            }
        }
        out
    }

    /// Whether the tab may run an external agent: every worker tab (`subs`, the roles, the
    /// profiles), not the main agent.
    fn takes_agents(&self, tab: usize) -> bool {
        tab != 0
    }

    /// Number of tabs: the six fixed ones plus one per profile.
    pub fn count(&self) -> usize {
        TABS.len() + self.settings.worker_profiles.len()
    }

    /// The profile behind `tab` (`None` for the fixed tabs).
    fn profile(&self, tab: usize) -> Option<(&String, &pipishrimp_protocol::WorkerProfile)> {
        self.settings
            .worker_profiles
            .iter()
            .nth(tab.checked_sub(TABS.len())?)
    }

    /// The tab's name: a fixed tab, or the profile name.
    fn name(&self, tab: usize) -> &str {
        match self.profile(tab) {
            Some((n, _)) => n,
            None => TABS[tab.min(TABS.len() - 1)],
        }
    }

    /// The model the tab was given by the user (`None` = inherit).
    pub fn assigned(&self, tab: usize) -> Option<String> {
        let s = &self.settings;
        if let Some((_, p)) = self.profile(tab) {
            return match (&p.agent, &p.model) {
                (Some(a), Some(m)) => Some(format!(
                    "{}{a}:{m}",
                    pipishrimp_protocol::EXTERNAL_AGENT_PREFIX
                )),
                (Some(a), None) => {
                    Some(format!("{}{a}", pipishrimp_protocol::EXTERNAL_AGENT_PREFIX))
                }
                (None, m) => m.clone(),
            };
        }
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
        if let Some((_, p)) = self.profile(tab) {
            let role = super::agents::role_name(p.role);
            let chosen = match (&p.agent, &p.model) {
                (Some(a), Some(m)) => {
                    format!("{}{a}:{m}", pipishrimp_protocol::EXTERNAL_AGENT_PREFIX)
                }
                (Some(a), None) => format!("{}{a}", pipishrimp_protocol::EXTERNAL_AGENT_PREFIX),
                (None, m) => m.clone().unwrap_or_else(|| "inherit".into()),
            };
            return format!("{role} · {chosen}");
        }
        match (self.assigned(tab), self.suggested(tab)) {
            (Some(m), _) => m,
            (None, Some(m)) => format!("sugg:{m}"),
            _ => "inherit".into(),
        }
    }

    /// `inherit` first, then the models (live list, or the built-in suggestions), filtered by
    /// what was typed. The current and suggested ids are always present.
    pub fn entries(&self, data: &ArgData, session: Option<&str>) -> Vec<Entry> {
        if let Some(agent) = self.agent_menu {
            return self.agent_entries(agent, data);
        }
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
                t if self.profile(t).is_some() => {
                    let role = self
                        .profile(t)
                        .map_or("", |(_, p)| super::agents::role_name(p.role));
                    format!("{role} model")
                }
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
        if self.takes_agents(self.tab) {
            for (binary, name) in &self.agents {
                let id = format!("{}{binary}", pipishrimp_protocol::EXTERNAL_AGENT_PREFIX);
                if !format!("{id} {name}").to_lowercase().contains(&f) {
                    continue;
                }
                // `agent:claude` or `agent:claude:<model>` both count as this agent being chosen
                let chosen = cur
                    .as_deref()
                    .and_then(pipishrimp_core::external::parse_agent_model);
                let (mark, model) = match chosen {
                    Some((a, m)) if a == *binary => {
                        ("✓ ", m.map(|m| format!(" · {m}")).unwrap_or_default())
                    }
                    _ => ("  ", String::new()),
                };
                out.push(Entry {
                    text: format!("{mark}{id}{model}  ({name}: own worktree, your own login; Enter picks its model)"),
                    id: Some(id),
                });
            }
        }
        // a saved agent choice that is not installed (any more) stays visible, so it can be changed
        if let Some(id) = cur.as_ref().filter(|c| {
            pipishrimp_core::external::parse_agent_model(c)
                .is_some_and(|(a, _)| !self.agents.iter().any(|(b, _)| *b == a))
                && c.to_lowercase().contains(&f)
        }) {
            out.push(Entry {
                text: format!("✓ {id}  (not installed here)"),
                id: Some(id.clone()),
            });
        }
        for id in ids.into_iter().filter(|i| {
            i.to_lowercase().contains(&f)
                && !i.starts_with(pipishrimp_protocol::EXTERNAL_AGENT_PREFIX)
        }) {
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
            .and_then(|c| {
                e.iter()
                    .position(|x| x.id.as_ref() == Some(&c))
                    .or_else(|| {
                        // `agent:claude:<model>` highlights the `agent:claude` row
                        e.iter().position(|x| {
                            x.id.as_deref().is_some_and(|id| {
                                id.starts_with(pipishrimp_protocol::EXTERNAL_AGENT_PREFIX)
                                    && c.starts_with(&format!("{id}:"))
                            })
                        })
                    })
            })
            .unwrap_or(0);
    }

    fn switch(&mut self, to: usize, data: &ArgData, session: Option<&str>) {
        self.agent_menu = None;
        self.tab = to % self.count();
        self.filter.clear();
        self.select_current(data, session);
    }

    fn same_rows(&self) -> bool {
        self.rows_for.tab == self.tab
            && self.rows_for.agent == self.agent_menu
            && self.rows_for.filter == self.filter
    }

    /// Index to highlight. When this is still the list `sel` was moved on and that list has
    /// since loaded new rows, stay on the same id instead of the old index.
    fn resolved_sel(&self, entries: &[Entry]) -> usize {
        let n = entries.len();
        if n == 0 {
            return 0;
        }
        let unchanged = self.row_ids.len() == n
            && self
                .row_ids
                .iter()
                .zip(entries)
                .all(|(id, e)| id == &e.id);
        if self.row_ids.is_empty() || !self.same_rows() || unchanged {
            return self.sel.min(n - 1);
        }
        let kept = self.row_ids.get(self.sel).cloned().flatten();
        entries
            .iter()
            .position(|e| e.id == kept)
            .unwrap_or(self.sel.min(n - 1))
    }

    fn remember_rows(&mut self, entries: Vec<Entry>) {
        let n = entries.len();
        if n > 0 {
            self.sel = self.sel.min(n - 1);
        }
        self.row_ids = entries.into_iter().map(|e| e.id).collect();
        self.rows_for = RowList {
            tab: self.tab,
            agent: self.agent_menu,
            filter: self.filter.clone(),
        };
    }

    /// Point `sel` at the same model after a list load, then remember these rows.
    fn follow_selection(&mut self, data: &ArgData, session: Option<&str>) {
        let entries = self.entries(data, session);
        self.sel = self.resolved_sel(&entries);
        self.remember_rows(entries);
    }

    /// Remember the rows `sel` indexes now, without moving it. Used after a key that
    /// deliberately changed the list (a filter, a tab, an agent menu).
    fn remember_selection(&mut self, data: &ArgData, session: Option<&str>) {
        let entries = self.entries(data, session);
        self.remember_rows(entries);
    }

    /// Give the selected tab `id` (`None` = inherit) and save it. The new settings.
    fn apply(&mut self, id: Option<&str>) -> OrchestratorSettings {
        let name = self.name(self.tab).to_string();
        let name = name.as_str();
        let mut s = self.settings.clone();
        match self.tab {
            _ if self.profile(self.tab).is_some() => {
                let external = id.and_then(pipishrimp_core::external::parse_agent_model);
                let cmds = match external {
                    // the agent, and the model it runs with (its own default when none)
                    Some((a, m)) => vec![
                        orchestrator::ProfileCmd::Agent {
                            name: name.to_string(),
                            agent: Some(a.to_string()),
                        },
                        orchestrator::ProfileCmd::Model {
                            name: name.to_string(),
                            model: m.map(str::to_string),
                        },
                    ],
                    // a model (or inherit) also turns an earlier agent choice off
                    None => vec![
                        orchestrator::ProfileCmd::Agent {
                            name: name.to_string(),
                            agent: None,
                        },
                        orchestrator::ProfileCmd::Model {
                            name: name.to_string(),
                            model: id.map(str::to_string),
                        },
                    ],
                };
                for cmd in &cmds {
                    if let Err(e) = orchestrator::apply_profile(&mut s, cmd) {
                        self.status = Some(e);
                        return self.settings.clone();
                    }
                }
            }
            0 => orchestrator::set_main_model(&mut s, id.unwrap_or("none")),
            1 => {
                if let Err(e) =
                    orchestrator::set_worker_model(&mut s, "default", id.unwrap_or("none"))
                {
                    self.status = Some(e);
                    return self.settings.clone();
                }
                // An explicit `inherit` is a choice too: no suggestion comes back.
                s.worker_model_chosen = true;
            }
            _ => {
                if let Err(e) = orchestrator::set_worker_model(&mut s, name, id.unwrap_or("none")) {
                    self.status = Some(e);
                    return self.settings.clone();
                }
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
        self.arg_data.profiles = s
            .worker_profiles
            .iter()
            .map(|(n, p)| (n.clone(), super::agents::role_name(p.role).to_string()))
            .collect();
    }

    /// `/orchestrate status` text: mode and where the main and worker models come from.
    pub fn orch_status_text(&self) -> String {
        format!(
            "orchestrator mode {}\n{}\n  change: /orchestrate (panel), /orchestrate main|worker <id>, /orchestrate profile",
            if self.agents.enabled() { "on" } else { "off" },
            orchestrator::choices_text(&orchestrator::saved(), self.model.as_deref())
        )
    }

    /// Open the panel (the caller has checked that no turn is running) and ask for the live list.
    pub fn orch_open(&mut self) {
        self.orch_open_at(0);
    }

    /// Like `orch_open`, on tab `tab` (0 = main; clamped).
    pub fn orch_open_at(&mut self, tab: usize) {
        let mut p = OrchPanel::new(orchestrator::saved());
        if self.model_source.is_none() {
            p.status = Some("no key to list models with: built-in suggestions".into());
        } else if self.models_fetch == super::menu::Fetch::Idle {
            self.models_fetch = super::menu::Fetch::Wanted;
        }
        p.tab = tab.min(p.count() - 1);
        let data = self.arg_data();
        let session = self.model.clone();
        p.select_current(&data, session.as_deref());
        p.remember_selection(&data, session.as_deref());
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
        // A model list may have loaded since the last key: stay on the same id before moving.
        p.follow_selection(&data, session);
        let n = p.row_ids.len();
        let mut action = Action::None;
        let mut keep = true;
        match key.code {
            KeyCode::Char('c') if ctrl => keep = false,
            // in an agent's model menu, Esc goes back to the tab's list first
            KeyCode::Esc if p.filter.is_empty() && p.agent_menu.is_some() => {
                p.agent_menu = None;
                p.select_current(&data, session);
            }
            KeyCode::Esc if p.filter.is_empty() => keep = false,
            KeyCode::Esc => {
                p.filter.clear();
                p.sel = 0;
            }
            KeyCode::Left | KeyCode::BackTab => {
                let t = (p.tab + p.count() - 1) % p.count();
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
                // Enter on an agent opens its own model list instead of saving at once
                let opens = p
                    .agent_menu
                    .is_none()
                    .then(|| e.get(p.sel).and_then(|x| x.id.as_deref()))
                    .flatten()
                    .and_then(|id| id.strip_prefix(pipishrimp_protocol::EXTERNAL_AGENT_PREFIX))
                    .and_then(|a| p.agents.iter().find(|(b, _)| *b == a).map(|(b, _)| *b));
                if let Some(agent) = opens {
                    p.agent_menu = Some(agent);
                    p.filter.clear();
                    p.fetch_models(agent);
                    p.select_current(&data, session);
                    if p.agent_menu.is_some() {
                        let cur = p.assigned(p.tab);
                        let rows = p.entries(&data, session);
                        p.sel = cur
                            .and_then(|c| {
                                rows.iter()
                                    .position(|x| x.id.as_deref() == Some(c.as_str()))
                            })
                            .unwrap_or(0);
                    }
                    p.remember_selection(&data, session);
                    self.orch_panel = Some(p);
                    return Action::None;
                }
                let pick = match e.get(p.sel) {
                    // the "asking…" row while the list loads: a typed model is still taken
                    Some(x) if x.id.is_none() && p.agent_menu.is_some() => {
                        orchestrator::clean_model_id(&p.filter).and_then(|m| {
                            p.agent_menu.map(|a| {
                                Some(format!(
                                    "{}{a}:{m}",
                                    pipishrimp_protocol::EXTERNAL_AGENT_PREFIX
                                ))
                            })
                        })
                    }
                    Some(x) => Some(x.id.clone()),
                    // A filter that matches nothing: the typed text is a custom id (in an agent's
                    // menu: a model for that agent).
                    None => orchestrator::clean_model_id(&p.filter).map(|m| {
                        Some(match p.agent_menu {
                            Some(a) => {
                                format!("{}{a}:{m}", pipishrimp_protocol::EXTERNAL_AGENT_PREFIX)
                            }
                            None => m,
                        })
                    }),
                };
                match pick {
                    Some(id) => {
                        action = Action::OrchSync(p.apply(id.as_deref()));
                        p.agent_menu = None;
                        p.filter.clear();
                        p.select_current(&data, session);
                    }
                    None => p.status = Some("not a usable model id".into()),
                }
            }
            KeyCode::Delete => {
                p.agent_menu = None;
                action = Action::OrchSync(p.apply(None));
            }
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
            p.remember_selection(&data, session);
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
    let cells: Vec<(String, String)> = (0..p.count())
        .map(|i| (format!(" {} ", p.name(i)), clip(&p.tab_value(i), 22)))
        .collect();
    // A cell never gets wider than the row, so a long profile name still shows (clipped).
    let width = |i: usize| cw(&cells[i].0).max(cw(&cells[i].1) + 1).min(w.max(1));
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
        // Role tabs and profiles carry their role's colour (explore cyan, code magenta, ...).
        let role = match (p.profile(i), i) {
            (Some((_, pr)), _) => Some(pr.role),
            (None, 2) => Some(AgentRole::Explore),
            (None, 3) => Some(AgentRole::Code),
            (None, 4) => Some(AgentRole::Review),
            (None, 5) => Some(AgentRole::General),
            _ => None,
        };
        let mut style = Style::default();
        if let Some(r) = role {
            style = style.fg(role_color(r));
        }
        if i == p.tab {
            style = style.add_modifier(Modifier::REVERSED | Modifier::BOLD);
        }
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
    let name = match p.profile(p.tab) {
        Some((n, pr)) => format!("{n} ({})", super::agents::role_name(pr.role)),
        None => p.name(p.tab).to_string(),
    };
    let name = match p.agent_menu {
        Some(a) => format!("{name} · {a}'s own models (Esc back)"),
        None => name,
    };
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
    let with_hint = h >= 8 && p.settings.worker_profiles.is_empty();
    let rows = h - 4 - usize::from(with_status) - usize::from(with_hint);
    let entries = p.entries(data, session);
    let n = entries.len();
    let cursor = p.resolved_sel(&entries);
    let top = cursor.saturating_sub(rows / 2).min(n.saturating_sub(rows));
    let mut out = vec![tabs, vals, header];
    for (i, e) in entries.iter().enumerate().skip(top).take(rows) {
        let selected = i == cursor;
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
    while out.len() < h - 1 - usize::from(with_status) - usize::from(with_hint) {
        out.push(Line::raw(""));
    }
    if with_status {
        out.push(status.unwrap_or_else(|| Line::raw("")));
    }
    if with_hint {
        out.push(Line::from(Span::styled(clip(PROFILE_HINT, w), dim)));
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
        // the panel scans this machine's PATH; tests must not depend on what is installed here
        s.orch_panel.as_mut().unwrap().agents.clear();
        s.orch_panel.as_mut().unwrap().fetch_agent_models = false;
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

    fn with_profiles(list: &[(&str, &str)]) {
        let mut o = orchestrator::saved();
        for (n, r) in list {
            let cmd = orchestrator::ProfileCmd::Add {
                name: n.to_string(),
                role: r.to_string(),
                model: None,
            };
            orchestrator::apply_profile(&mut o, &cmd).unwrap();
        }
        assert!(config::save_orchestrator(o));
    }

    #[test]
    fn profiles_get_their_own_tabs_and_models_persist_to_the_profile() {
        let _d = temp_cfg();
        with_profiles(&[("tester", "review"), ("runner", "code")]);
        let mut s = chat(3);
        assert_eq!(panel(&s).count(), 8);
        // Profiles are listed by name after the six fixed tabs; Left from the first wraps to the last.
        s.on_key(key(KeyCode::Left));
        assert_eq!(panel(&s).tab, 7);
        for _ in 0..2 {
            s.on_key(key(KeyCode::Right));
        }
        assert_eq!(panel(&s).tab, 1);
        for _ in 0..5 {
            s.on_key(key(KeyCode::Right));
        }
        assert_eq!(panel(&s).tab, 6, "first profile (alphabetical): runner");
        let (text, _) = dump(&s, 100, 24);
        assert!(
            text.contains("runner") && text.contains("code · inherit") && text.contains("tester"),
            "{text}"
        );
        assert!(
            text.contains("model for runner (code)") && text.contains("inherit · code model"),
            "{text}"
        );
        // Down + Enter picks a model for the profile only.
        s.on_key(key(KeyCode::Down));
        assert!(matches!(s.on_key(key(KeyCode::Enter)), Action::OrchSync(_)));
        let saved = orchestrator::saved();
        assert_eq!(
            saved.worker_profiles["runner"].model.as_deref(),
            Some("model-00")
        );
        assert_eq!(saved.worker_profiles["tester"].model, None);
        assert!(saved.worker_models.is_empty() && saved.default_worker_model.is_none());
        assert_eq!(
            config::load_orchestrator().worker_profiles["runner"]
                .model
                .as_deref(),
            Some("model-00")
        );
        assert!(panel(&s)
            .status
            .as_deref()
            .unwrap()
            .contains("runner -> model-00 saved"));
        let (text, _) = dump(&s, 100, 24);
        assert!(
            text.contains("code · model-00") && text.contains("✓ model-00"),
            "{text}"
        );
        // A typed custom id works like on the other tabs; Delete inherits again.
        s.on_key(key(KeyCode::Right));
        for c in "my-id".chars() {
            s.on_key(key(KeyCode::Char(c)));
        }
        s.on_key(key(KeyCode::Enter));
        assert_eq!(
            orchestrator::saved().worker_profiles["tester"]
                .model
                .as_deref(),
            Some("my-id")
        );
        assert!(matches!(
            s.on_key(key(KeyCode::Delete)),
            Action::OrchSync(_)
        ));
        assert_eq!(orchestrator::saved().worker_profiles["tester"].model, None);
        // The fixed tabs still write where they always did.
        s.on_key(key(KeyCode::Right));
        assert_eq!(panel(&s).tab, 0);
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Enter));
        assert_eq!(
            orchestrator::saved().orchestrator_model.as_deref(),
            Some("model-00")
        );
        assert_eq!(orchestrator::saved().worker_profiles.len(), 2);
    }

    #[test]
    fn the_profile_hint_shows_only_without_profiles() {
        let _d = temp_cfg();
        let s = chat(3);
        let (text, _) = dump(&s, 100, 24);
        assert!(text.contains("/orchestrate profile add"), "{text}");
        assert!(text.contains("Esc close"), "{text}");
        with_profiles(&[("tester", "review")]);
        let s = chat(3);
        let (text, _) = dump(&s, 100, 24);
        assert!(!text.contains("/orchestrate profile add"), "{text}");
        assert!(
            text.contains("Esc close") && text.contains("review · inherit"),
            "{text}"
        );
        // Short panels drop the hint before anything else.
        with_profiles(&[]);
        let s = chat(3);
        let (text, _) = dump(&s, 100, 12);
        assert!(!text.contains("profile add"), "{text}");
    }

    #[test]
    fn many_and_long_profile_names_stay_reachable_at_narrow_widths() {
        let _d = temp_cfg();
        let long = "a-very-long-profile-name";
        with_profiles(&[(long, "explore"), ("b", "general"), ("c", "review")]);
        let mut s = chat(5);
        for _ in 0..6 {
            s.on_key(key(KeyCode::Right));
        }
        assert_eq!(panel(&s).tab, 6, "{long} sorts first");
        for w in 14..90u16 {
            let (text, _) = dump(&s, w, 12);
            assert!(
                text.contains("a-very") || w < 20,
                "selected profile tab visible at width {w}\n{text}"
            );
        }
        // Walk every tab at a narrow width: the selected tab is always on screen.
        for i in 0..panel(&s).count() {
            let (text, _) = dump(&s, 30, 12);
            let name = panel(&s)
                .name(panel(&s).tab)
                .chars()
                .take(5)
                .collect::<String>();
            assert!(text.contains(&name), "tab {i} ({name}) at width 30\n{text}");
            s.on_key(key(KeyCode::Right));
        }
        for w in 1..30u16 {
            for h in 1..14u16 {
                let _ = dump(&s, w, h);
            }
        }
    }

    #[test]
    fn status_text_lists_profiles() {
        let _d = temp_cfg();
        with_profiles(&[("tester", "review")]);
        let s = chat(1);
        assert!(s.orch_status_text().contains("profile tester: review"));
    }

    fn graph_chat() -> (ChatState, tempfile::TempDir) {
        let dir = temp_cfg();
        let mut st = config::load()
            .unwrap()
            .unwrap()
            .orchestrator
            .unwrap_or_default();
        st.enabled = true;
        orchestrator::apply_profile(
            &mut st,
            &orchestrator::ProfileCmd::Add {
                name: "tester".into(),
                role: "review".into(),
                model: None,
            },
        )
        .unwrap();
        assert!(config::save_orchestrator(st.clone()));
        let mut s = ChatState {
            model: Some("sess".into()),
            ..Default::default()
        };
        s.agents.cfg = st.to_protocol();
        (s, dir)
    }

    fn ctrl_g() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)
    }

    #[test]
    fn enter_on_a_ghost_opens_the_panel_on_its_tab() {
        let (mut s, _d) = graph_chat();
        assert!(s.agents.workers.is_empty());
        s.on_key(ctrl_g());
        assert!(s.agents.focused, "focus works with no workers");
        // the selection starts on explore; one Down: the code slot (tab 3)
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Enter));
        assert_eq!(panel(&s).tab, 3);
        assert!(!s.agents.focused);
        // the profile slot is last: tab 6
        s.orch_panel = None;
        s.on_key(ctrl_g());
        for _ in 0..4 {
            s.on_key(key(KeyCode::Down));
        }
        s.on_key(key(KeyCode::Enter));
        assert_eq!(panel(&s).tab, 6);
        assert_eq!(panel(&s).name(6), "tester");
        // main is above the first node: tab 0
        s.orch_panel = None;
        s.on_key(ctrl_g());
        for _ in 0..8 {
            s.on_key(key(KeyCode::Up));
        }
        s.on_key(key(KeyCode::Enter));
        assert_eq!(panel(&s).tab, 0);
    }

    #[test]
    fn x_does_nothing_on_a_ghost_and_enter_on_a_worker_still_opens_its_transcript() {
        let (mut s, _d) = graph_chat();
        s.agents
            .started("a1", "w1", AgentRole::Explore, "m", "look around");
        s.on_key(ctrl_g());
        assert_eq!(
            s.on_key(key(KeyCode::Char('x'))),
            Action::CancelAgent("a1".into())
        );
        s.on_key(key(KeyCode::Down));
        assert_eq!(s.on_key(key(KeyCode::Char('x'))), Action::None);
        s.on_key(key(KeyCode::Up));
        s.on_key(key(KeyCode::Enter));
        assert_eq!(s.agents.view.as_deref(), Some("a1"));
        assert!(s.orch_panel.is_none());
    }

    #[test]
    fn slot_labels_follow_the_saved_choice() {
        let (mut s, _d) = graph_chat();
        let before: Vec<String> = super::super::panel::panel_lines(&s, 80, 8)
            .iter()
            .map(|l| l.spans.iter().map(|x| x.content.as_ref()).collect())
            .collect();
        assert!(before
            .iter()
            .any(|r| r.contains("○ review") && r.contains("inherit")));
        s.agents.focused = true;
        s.agents.select_index(2);
        s.on_key(key(KeyCode::Enter));
        s.arg_data.models = vec!["claude-haiku-5-5".into()];
        s.on_key(key(KeyCode::Down));
        let a = s.on_key(key(KeyCode::Enter));
        let Action::OrchSync(st) = a else {
            panic!("{a:?}")
        };
        s.agents.cfg = st.to_protocol(); // what the app does with OrchSync
        let after: Vec<String> = super::super::panel::panel_lines(&s, 80, 8)
            .iter()
            .map(|l| l.spans.iter().map(|x| x.content.as_ref()).collect())
            .collect();
        assert!(
            after
                .iter()
                .any(|r| r.contains("○ review") && r.contains("haiku-5-5")),
            "{after:#?}"
        );
    }

    #[test]
    fn external_agents_are_choices_for_every_worker_tab_but_not_the_main_agent() {
        let _d = temp_cfg();
        with_profiles(&[("runner", "code"), ("tester", "review")]);
        let mut s = chat(3);
        s.orch_panel.as_mut().unwrap().agents =
            vec![("claude", "Claude Code"), ("agy", "Antigravity")];
        let list = |s: &ChatState| {
            let data = s.arg_data();
            panel(s)
                .entries(&data, None)
                .into_iter()
                .map(|e| e.text)
                .collect::<Vec<_>>()
                .join("\n")
        };
        // only the main agent never offers one; every worker tab does
        s.orch_panel.as_mut().unwrap().tab = 0;
        assert!(!list(&s).contains("agent:"), "main: {}", list(&s));
        for tab in [1usize, 2, 3, 4, 5, 6, 7] {
            s.orch_panel.as_mut().unwrap().tab = tab;
            assert!(list(&s).contains("agent:claude"), "tab {tab}: {}", list(&s));
        }
        // the code tab: the agents come right after inherit, with what they are
        s.orch_panel.as_mut().unwrap().tab = 3;
        let l = list(&s);
        assert!(
            l.contains("agent:claude  (Claude Code") && l.contains("agent:agy"),
            "{l}"
        );
        s.on_key(key(KeyCode::Down));
        // Enter on an agent opens its model menu; the first row is its own default
        assert!(matches!(s.on_key(key(KeyCode::Enter)), Action::None));
        assert_eq!(panel(&s).agent_menu, Some("claude"));
        assert!(matches!(s.on_key(key(KeyCode::Enter)), Action::OrchSync(_)));
        assert_eq!(panel(&s).agent_menu, None);
        assert_eq!(
            config::load_orchestrator()
                .worker_models
                .get("code")
                .map(String::as_str),
            Some("agent:claude")
        );
        assert!(list(&s).contains("✓ agent:claude"), "{}", list(&s));
        // a code profile: choosing an agent sets `agent`; choosing a model turns it off again
        s.orch_panel.as_mut().unwrap().tab = 6;
        s.orch_panel.as_mut().unwrap().sel = 0;
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Down));
        s.orch_panel
            .as_mut()
            .unwrap()
            .agent_models
            .lock()
            .unwrap()
            .insert("agy", Some(vec![]));
        assert!(matches!(s.on_key(key(KeyCode::Enter)), Action::None));
        assert!(matches!(s.on_key(key(KeyCode::Enter)), Action::OrchSync(_)));
        let saved = config::load_orchestrator();
        assert_eq!(
            saved.worker_profiles["runner"].agent.as_deref(),
            Some("agy")
        );
        let (text, _) = dump(&s, 100, 24);
        assert!(text.contains("code · agent:agy"), "{text}");
        let data = s.arg_data();
        let at = panel(&s)
            .entries(&data, None)
            .iter()
            .position(|e| e.id.as_deref() == Some("model-01"))
            .unwrap();
        s.orch_panel.as_mut().unwrap().sel = at;
        s.on_key(key(KeyCode::Enter));
        let saved = config::load_orchestrator();
        assert_eq!(saved.worker_profiles["runner"].agent, None);
        assert_eq!(
            saved.worker_profiles["runner"].model.as_deref(),
            Some("model-01")
        );
    }

    #[test]
    fn after_choosing_an_agent_its_own_models_can_be_picked() {
        let _d = temp_cfg();
        with_profiles(&[("runner", "code")]);
        let mut s = chat(2);
        {
            let p = s.orch_panel.as_mut().unwrap();
            p.agents = vec![("claude", "Claude Code"), ("agy", "Antigravity")];
            p.agent_models.lock().unwrap().insert(
                "agy",
                Some(vec![
                    "gemini-4-neon-high".into(),
                    "claude-sonnet-5-5-medium".into(),
                ]),
            );
            p.tab = 3;
            p.sel = 2; // inherit, agent:claude, agent:agy
        }
        s.on_key(key(KeyCode::Enter));
        assert_eq!(panel(&s).agent_menu, Some("agy"));
        let (text, _) = dump(&s, 100, 24);
        assert!(
            text.contains("agy's own models") && text.contains("default · agy picks its own model"),
            "{text}"
        );
        assert!(text.contains("claude-sonnet-5-5-medium"), "{text}");
        // typing filters the agent's models; Enter saves agent:agy:<model>
        for c in "sonnet".chars() {
            s.on_key(key(KeyCode::Char(c)));
        }
        assert!(matches!(s.on_key(key(KeyCode::Enter)), Action::OrchSync(_)));
        assert_eq!(
            config::load_orchestrator()
                .worker_models
                .get("code")
                .map(String::as_str),
            Some("agent:agy:claude-sonnet-5-5-medium")
        );
        // back on the tab's list the agent row is ticked and shows the model
        let (text, _) = dump(&s, 140, 24);
        assert!(
            text.contains("✓ agent:agy · claude-sonnet-5-5-medium"),
            "{text}"
        );
        // Esc in a menu goes back to the list, not out of the panel
        s.orch_panel.as_mut().unwrap().sel = 1;
        s.on_key(key(KeyCode::Enter));
        assert_eq!(panel(&s).agent_menu, Some("claude"));
        let data = s.arg_data();
        let rows: Vec<String> = panel(&s)
            .entries(&data, None)
            .into_iter()
            .map(|e| e.text)
            .collect();
        assert!(
            rows.iter().any(|r| r.contains("sonnet")) && rows.iter().any(|r| r.contains("opus")),
            "{rows:?}"
        );
        s.on_key(key(KeyCode::Esc));
        assert!(s.orch_panel.is_some() && panel(&s).agent_menu.is_none());
        // a model typed that is not in the list is taken as that agent's model
        s.orch_panel.as_mut().unwrap().sel = 1;
        s.on_key(key(KeyCode::Enter));
        for c in "claude-opus-5-5".chars() {
            s.on_key(key(KeyCode::Char(c)));
        }
        s.on_key(key(KeyCode::Enter));
        assert_eq!(
            config::load_orchestrator()
                .worker_models
                .get("code")
                .map(String::as_str),
            Some("agent:claude:claude-opus-5-5")
        );
        // a profile keeps the agent in `agent` and its model in `model`
        s.orch_panel.as_mut().unwrap().tab = 6;
        s.orch_panel.as_mut().unwrap().sel = 2;
        s.on_key(key(KeyCode::Enter));
        assert_eq!(panel(&s).agent_menu, Some("agy"));
        s.orch_panel.as_mut().unwrap().sel = 1; // gemini-4-neon-high
        s.on_key(key(KeyCode::Enter));
        let p = &config::load_orchestrator().worker_profiles["runner"];
        assert_eq!(
            (p.agent.as_deref(), p.model.as_deref()),
            (Some("agy"), Some("gemini-4-neon-high"))
        );
    }

    #[test]
    fn panel_review_fixes_subs_errors_typing_while_loading_and_claude_ids() {
        let _d = temp_cfg();
        let mut s = chat(0);
        s.arg_data.models = vec![
            "claude-opus-5-5".into(),
            "anthropic/claude-sonnet-5.5".into(),
            "gpt-5.5".into(),
        ];
        s.orch_panel.as_mut().unwrap().agents =
            vec![("claude", "Claude Code"), ("agy", "Antigravity")];
        // subs: a refused choice is said, not silently dropped
        s.orch_panel.as_mut().unwrap().tab = 1;
        for c in "agent:opencode".chars() {
            s.on_key(key(KeyCode::Char(c)));
        }
        s.on_key(key(KeyCode::Enter));
        assert!(
            panel(&s)
                .status
                .as_deref()
                .unwrap_or("")
                .contains("no verified unattended mode"),
            "{:?}",
            panel(&s).status
        );
        assert_eq!(config::load_orchestrator().default_worker_model, None);
        // agy's list has not arrived yet: a model typed in its menu is still taken
        s.orch_panel.as_mut().unwrap().tab = 3;
        s.orch_panel.as_mut().unwrap().sel = 2; // inherit, agent:claude, agent:agy
        s.on_key(key(KeyCode::Enter));
        assert_eq!(panel(&s).agent_menu, Some("agy"));
        for c in "my-model".chars() {
            s.on_key(key(KeyCode::Char(c)));
        }
        assert!(matches!(s.on_key(key(KeyCode::Enter)), Action::OrchSync(_)));
        assert_eq!(
            config::load_orchestrator()
                .worker_models
                .get("code")
                .map(String::as_str),
            Some("agent:agy:my-model")
        );
        // claude's menu: its aliases and plain claude ids, not a gateway's anthropic/... names
        s.orch_panel.as_mut().unwrap().sel = 1;
        s.on_key(key(KeyCode::Enter));
        assert_eq!(panel(&s).agent_menu, Some("claude"));
        let data = s.arg_data();
        let ids: Vec<String> = panel(&s)
            .entries(&data, None)
            .into_iter()
            .filter_map(|e| e.id)
            .collect();
        assert!(
            ids.contains(&"agent:claude:claude-opus-5-5".to_string()),
            "{ids:?}"
        );
        assert!(ids.contains(&"agent:claude:sonnet".to_string()), "{ids:?}");
        assert!(
            !ids.iter().any(|i| i.contains('/') || i.contains("gpt")),
            "{ids:?}"
        );
    }

    /// The live list can arrive (or be reordered) while a row is highlighted. Enter must apply
    /// that model, not whatever now sits at the old index.
    #[test]
    fn selection_stays_on_the_same_model_when_the_list_reloads() {
        let _d = temp_cfg();
        let mut s = ChatState {
            model: Some("sess".into()),
            ..Default::default()
        };
        s.arg_data.models = vec!["model-b".into(), "model-a".into()];
        s.orch_open();
        s.orch_panel.as_mut().unwrap().agents.clear();
        // inherit, model-b, model-a
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Down));
        let entries = panel(&s).entries(&s.arg_data(), Some("sess"));
        assert_eq!(entries[panel(&s).sel].id.as_deref(), Some("model-a"));
        s.set_models(Ok(vec![
            "model-a".into(),
            "model-b".into(),
            "model-c".into(),
        ]));
        // Index 2 is now model-b. The highlight still names model-a.
        assert_eq!(panel(&s).sel, 2);
        let (text, _) = dump(&s, 80, 24);
        let hi = text.lines().find(|l| l.contains('›')).unwrap_or("");
        assert!(
            hi.contains("model-a"),
            "highlight moved with the old index\nline: {hi:?}\n{text}"
        );
        let a = s.on_key(key(KeyCode::Enter));
        let Action::OrchSync(st) = a else {
            panic!("{a:?}")
        };
        assert_eq!(st.orchestrator_model.as_deref(), Some("model-a"));
    }

    /// An agent's own list fills in the same way: the highlighted model id is what Enter saves.
    #[test]
    fn agent_menu_selection_stays_on_the_same_model_when_its_list_reloads() {
        let _d = temp_cfg();
        let mut s = chat(0);
        {
            let p = s.orch_panel.as_mut().unwrap();
            p.agents = vec![("agy", "Antigravity")];
            p.tab = 1;
            p.sel = 1; // inherit, agent:agy
            p.agent_models
                .lock()
                .unwrap()
                .insert("agy", Some(vec!["m2".into(), "m1".into()]));
        }
        assert_eq!(s.on_key(key(KeyCode::Enter)), Action::None);
        assert_eq!(panel(&s).agent_menu, Some("agy"));
        // default, m2, m1
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Down));
        let entries = panel(&s).entries(&s.arg_data(), Some("sess"));
        assert_eq!(entries[panel(&s).sel].id.as_deref(), Some("agent:agy:m1"));
        s.orch_panel
            .as_ref()
            .unwrap()
            .agent_models
            .lock()
            .unwrap()
            .insert("agy", Some(vec!["m1".into(), "m2".into(), "m3".into()]));
        // Index 2 is now m2.
        assert_eq!(panel(&s).sel, 2);
        let (text, _) = dump(&s, 100, 24);
        let hi = text.lines().find(|l| l.contains('›')).unwrap_or("");
        assert!(
            hi.contains("m1"),
            "highlight moved with the old index\nline: {hi:?}\n{text}"
        );
        let a = s.on_key(key(KeyCode::Enter));
        let Action::OrchSync(st) = a else {
            panic!("{a:?}")
        };
        assert_eq!(st.default_worker_model.as_deref(), Some("agent:agy:m1"));
    }
}
