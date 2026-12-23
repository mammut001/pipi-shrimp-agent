//! Slash-command autocomplete: menu model, key handling and popup rendering.
//!
//! The menu is derived from the input text on every frame (`compute`); only the
//! selection lives in `MenuUi`. No I/O.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;

use super::commands::{
    arg_candidates, clip, common_prefix, model_candidates, rank, role_candidates, ArgData, ArgKind,
    CommandCatalog,
};
use super::state::{Action, ChatState};

/// Most rows the popup lists at once.
pub const MAX_ROWS: usize = 8;

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// Text that replaces the token (`/name` or the argument value).
    pub insert: String,
    /// Text shown in the first column.
    pub label: String,
    pub hint: String,
    pub desc: String,
    /// Char positions in `label` to emphasise.
    pub positions: Vec<usize>,
    pub prefix: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Commands,
    /// Argument of the named command; `needs` says which data it reads.
    Args {
        cmd: String,
        arg: ArgKind,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Menu {
    pub kind: Kind,
    pub items: Vec<Item>,
    /// Byte range of the text the selection replaces.
    pub range: (usize, usize),
    /// Single dim line shown instead of a list (argument hint).
    pub hint: Option<String>,
}

/// Menu selection state; the list itself is derived from the input.
#[derive(Debug, Default, Clone)]
pub struct MenuUi {
    pub sel: usize,
    /// The user moved the selection with the keyboard.
    pub touched: bool,
    /// Input text the selection belongs to (a change resets it).
    pub text: String,
    /// Esc closed the popup at exactly this text.
    pub dismissed: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Fetch {
    #[default]
    Idle,
    Wanted,
    Pending,
    Done,
}

/// Connection details for the lazy model-list fetch. No `Debug`: holds the key.
#[derive(Clone)]
pub struct ModelSource {
    pub style: crate::onboarding::providers::Style,
    pub base_url: String,
    pub api_key: String,
}

pub struct MenuView {
    pub menu: Menu,
    pub sel: usize,
    /// Dim suffix to show after the cursor.
    pub ghost: Option<String>,
}

fn first_token_end(text: &str) -> usize {
    text.find(char::is_whitespace).unwrap_or(text.len())
}

/// What the word being typed in `/orchestrate profile ...` completes from: the byte offset of
/// that word within `argtext` (which starts with `profile`), the kind, the candidates and, when
/// there are none, a hint naming the expected argument.
type ProfileStage = (usize, ArgKind, Vec<(String, String)>, Option<String>);

fn profile_stage(argtext: &str, data: &ArgData) -> Option<ProfileStage> {
    // step past the whole whitespace char: a multi-byte one (e.g. U+3000) would split otherwise
    let start = argtext.rfind(char::is_whitespace).map_or(0, |i| {
        i + argtext[i..].chars().next().map_or(1, |c| c.len_utf8())
    });
    let done: Vec<&str> = argtext[..start].split_whitespace().collect();
    let fixed = |v: Vec<(String, String)>| (start, ArgKind::Fixed(v.clone()), v, None);
    let free = |hint: &str| (start, ArgKind::Free, vec![], Some(hint.to_string()));
    let names = || -> Vec<(String, String)> { data.profiles.clone() };
    let models = |none: bool| {
        let mut v = model_candidates(data);
        if none {
            v.push(("none".into(), "use the role's model".into()));
        }
        (start, ArgKind::Models, v, None)
    };
    let pick_name = || {
        if data.profiles.is_empty() {
            free("(no profiles yet: add <name> <role> [model])")
        } else {
            fixed(names())
        }
    };
    Some(match done.as_slice() {
        ["profile"] => fixed(
            [
                ("list", "show the profiles"),
                ("add", "add <name> <role> [model]"),
                ("rm", "remove a profile"),
                ("model", "set a profile's model"),
                ("prompt", "set a profile's instructions"),
            ]
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .to_vec(),
        ),
        ["profile", "add"] => free("add <name> <role> [model]  (name: a-z, 0-9, _ -)"),
        ["profile", "add", _] => fixed(
            crate::orchestrator::ROLES
                .iter()
                .map(|r| (r.to_string(), String::new()))
                .collect(),
        ),
        ["profile", "add", _, _] => models(false),
        ["profile", "rm" | "model" | "prompt"] => pick_name(),
        ["profile", "model", _] => models(true),
        ["profile", "prompt", _] => free("prompt <name> <instructions|none>"),
        _ => return None,
    })
}

/// Whether the last word of `text` (`typed`) is a value the command takes although the list
/// does not show it (`/mode ro`): Enter must keep it, not swap in a subsequence match.
fn accepted_alias(text: &str, typed: &str) -> bool {
    let words: Vec<&str> = text.split_whitespace().collect();
    let command = words
        .first()
        .and_then(|w| super::commands::canonical_builtin(w.trim_start_matches('/')));
    let switch = || matches!(typed, "true" | "enable" | "false" | "disable");
    match (command, words.as_slice()) {
        (Some("mode"), _) => super::state::ChatMode::parse(typed).is_some(),
        (Some("mouse" | "orchestrate"), [_, _]) => switch(),
        (Some("orchestrate"), [_, "profile", _]) => matches!(typed, "ls" | "remove" | "delete"),
        (Some("agents"), _) => typed == "ls",
        _ => false,
    }
}

/// Derive the menu for `text` with the cursor at byte `cursor`.
pub fn compute(text: &str, cursor: usize, cat: &CommandCatalog, data: &ArgData) -> Option<Menu> {
    if !text.starts_with('/') || text.contains('\n') {
        return None;
    }
    let tok_end = first_token_end(text);
    if cursor <= tok_end {
        let query = &text[1..tok_end];
        let items: Vec<Item> = cat
            .matches(query)
            .into_iter()
            .map(|m| {
                let e = &cat.entries()[m.index];
                Item {
                    insert: format!("/{}", e.name),
                    label: format!("/{}", e.name),
                    hint: e.argument_hint.clone().unwrap_or_default(),
                    desc: e.description.clone(),
                    positions: m
                        .positions
                        .iter()
                        .map(|p| p + 1)
                        .chain(std::iter::once(0))
                        .collect(),
                    prefix: m.prefix,
                }
            })
            .collect();
        if items.is_empty() {
            return None;
        }
        return Some(Menu {
            kind: Kind::Commands,
            items,
            range: (0, tok_end),
            hint: None,
        });
    }
    // Argument position: only with the cursor at the very end, still in the first argument.
    if cursor != text.len() {
        return None;
    }
    let entry = cat.resolve(&text[1..tok_end])?;
    let arg_start = tok_end + (text.len() - tok_end - text[tok_end..].trim_start().len());
    let mut arg_start = arg_start;
    let mut argtext = &text[arg_start..];
    // `/orchestrate main|worker <model>` and `/orchestrate profile ...`: later words complete too.
    let mut role_worker = None;
    let mut profile = None;
    if let Some(ws) = argtext.find(char::is_whitespace) {
        if entry.name != "orchestrate" {
            return None;
        }
        match &argtext[..ws] {
            "main" | "worker" => {
                role_worker = Some(&argtext[..ws] == "worker");
                arg_start += ws + (argtext[ws..].len() - argtext[ws..].trim_start().len());
                argtext = &text[arg_start..];
                if argtext.contains(char::is_whitespace) {
                    return None;
                }
            }
            "profile" => {
                let st = profile_stage(argtext, data)?;
                arg_start += st.0;
                argtext = &text[arg_start..];
                profile = Some(st);
            }
            _ => return None,
        }
    }
    let (arg_kind, cands, stage_hint) = match (&profile, role_worker) {
        (Some((_, k, c, h)), _) => (k.clone(), c.clone(), h.clone()),
        (None, Some(w)) => (ArgKind::Models, role_candidates(data, w), None),
        (None, None) => (entry.arg_kind.clone(), arg_candidates(entry, data), None),
    };
    let kind = Kind::Args {
        cmd: entry.name.clone(),
        arg: arg_kind.clone(),
    };
    let ranked = rank(argtext, &cands);
    if !ranked.is_empty() {
        let items = ranked
            .into_iter()
            .map(|(i, pos)| {
                let prefix = cands[i]
                    .0
                    .to_lowercase()
                    .starts_with(&argtext.to_lowercase());
                Item {
                    insert: cands[i].0.clone(),
                    label: cands[i].0.clone(),
                    hint: String::new(),
                    desc: cands[i].1.clone(),
                    positions: pos,
                    prefix,
                }
            })
            .collect();
        return Some(Menu {
            kind,
            items,
            range: (arg_start, text.len()),
            hint: None,
        });
    }
    if argtext.is_empty() {
        if let Some(h) = stage_hint {
            return Some(Menu {
                kind,
                items: vec![],
                range: (arg_start, text.len()),
                hint: Some(format!("/orchestrate profile {h}")),
            });
        }
        if let (Some(h), None) = (&entry.argument_hint, &profile) {
            let extra = match entry.arg_kind {
                ArgKind::Sessions => " (run /sessions to list them)",
                _ => "",
            };
            return Some(Menu {
                kind,
                items: vec![],
                range: (arg_start, text.len()),
                hint: Some(format!("/{} {h}  {}{extra}", entry.name, entry.description)),
            });
        }
    }
    None
}

impl ChatState {
    /// The popup to show for the current input, if any.
    pub fn menu_view(&self) -> Option<MenuView> {
        if self.pending.is_some()
            || self.orch_panel.is_some()
            || self.agents.view.is_some()
            || self.agents.focused
            || self.history.browsing()
        {
            return None;
        }
        let text = self.input.text();
        if self.menu_ui.dismissed.as_deref() == Some(text) {
            return None;
        }
        let menu = compute(text, self.input.cursor(), &self.catalog, &self.arg_data())?;
        let sel = self.menu_ui.sel.min(menu.items.len().saturating_sub(1));
        let ghost = (self.input.at_end() && !menu.items.is_empty())
            .then(|| {
                let it = &menu.items[sel];
                let typed = &text[menu.range.0..];
                (it.prefix && it.insert.len() > typed.len() && it.insert.starts_with(typed))
                    .then(|| it.insert[typed.len()..].to_string())
            })
            .flatten();
        Some(MenuView { menu, sel, ghost })
    }

    pub fn arg_data(&self) -> ArgData {
        ArgData {
            current_model: self.model.clone(),
            ..self.arg_data.clone()
        }
    }

    /// Keep the selection in step with the input and request lazy argument data.
    pub fn sync_menu(&mut self) {
        if self.menu_ui.text != self.input.text() {
            self.menu_ui.sel = 0;
            self.menu_ui.touched = false;
            self.menu_ui.text = self.input.text().to_string();
        }
        if let Some(v) = self.menu_view() {
            if let Kind::Args { arg, .. } = &v.menu.kind {
                match arg {
                    ArgKind::Models if self.models_fetch == Fetch::Idle => {
                        self.models_fetch = Fetch::Wanted
                    }
                    ArgKind::Sessions if self.sessions_fetch == Fetch::Idle => {
                        self.sessions_fetch = Fetch::Wanted
                    }
                    _ => {}
                }
            }
        }
    }

    /// Replace the menu range with `s`; commands get a trailing space.
    fn apply_completion(&mut self, range: (usize, usize), s: &str, space: bool) {
        let text = self.input.text().to_string();
        let rest = &text[range.1..];
        let add_space = space && !rest.starts_with(char::is_whitespace);
        let out = format!(
            "{}{}{}{}",
            &text[..range.0],
            s,
            if add_space { " " } else { "" },
            rest
        );
        let cur = range.0 + s.len() + usize::from(space);
        self.input.set_with_cursor(&out, cur);
    }

    /// Menu-specific keys. `Some(action)` = handled; `None` = fall through to the
    /// normal editor (possibly after rewriting the input, as `Enter` does).
    pub fn menu_key(&mut self, key: KeyEvent) -> Option<Action> {
        let v = self.menu_view()?;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let n = v.menu.items.len();
        if n == 0 {
            // Hint line only: Esc just hides it.
            if key.code == KeyCode::Esc {
                self.menu_ui.dismissed = Some(self.input.text().to_string());
                return Some(Action::None);
            }
            return None;
        }
        let is_cmd = v.menu.kind == Kind::Commands;
        match key.code {
            KeyCode::Up | KeyCode::Char('p') if ctrl || key.code == KeyCode::Up => {
                self.menu_ui.sel = (v.sel + n - 1) % n;
                self.menu_ui.touched = true;
                Some(Action::None)
            }
            KeyCode::Down | KeyCode::Char('n') if ctrl || key.code == KeyCode::Down => {
                self.menu_ui.sel = (v.sel + 1) % n;
                self.menu_ui.touched = true;
                Some(Action::None)
            }
            KeyCode::Esc => {
                self.menu_ui.dismissed = Some(self.input.text().to_string());
                Some(Action::None)
            }
            KeyCode::Tab => {
                let typed = self.input.text()[v.menu.range.0..v.menu.range.1].to_string();
                let chosen = if self.menu_ui.touched {
                    v.sel
                } else {
                    let pre: Vec<usize> = (0..n).filter(|i| v.menu.items[*i].prefix).collect();
                    let pool: Vec<usize> = if pre.is_empty() {
                        (0..n).collect()
                    } else {
                        pre
                    };
                    if pool.len() > 1 {
                        let ins: Vec<&str> = pool
                            .iter()
                            .map(|i| v.menu.items[*i].insert.as_str())
                            .collect();
                        let lcp = common_prefix(&ins);
                        if lcp.chars().count() > typed.chars().count()
                            && lcp.to_lowercase().starts_with(&typed.to_lowercase())
                        {
                            self.apply_completion(v.menu.range, &lcp, false);
                            return Some(Action::None);
                        }
                        v.sel
                    } else {
                        pool[0]
                    }
                };
                let ins = v.menu.items[chosen].insert.clone();
                self.apply_completion(v.menu.range, &ins, is_cmd);
                Some(Action::None)
            }
            KeyCode::Enter
                if !key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                let text = self.input.text().to_string();
                let item = &v.menu.items[v.sel];
                if is_cmd {
                    if v.menu.range.1 != text.len() {
                        return None;
                    }
                    let typed = &text[1..];
                    if self.catalog.resolve(typed).is_some() {
                        return None; // exactly a command: just run it
                    }
                    // Enter takes the highlighted entry when what was typed is the start of its name or
                    // of an alias (`/cle` -> /new), or when the user moved the highlight; a mere
                    // subsequence match must not run: `/ndo` + Enter is not `/undo`.
                    // An alias counts only when it is unambiguous (`/c` also starts the alias `clear`
                    // of /new, ahead of /cd, /context and /compact: it must not run /new).
                    let name_prefix = item
                        .insert
                        .trim_start_matches('/')
                        .to_ascii_lowercase()
                        .starts_with(&typed.to_ascii_lowercase());
                    let unique = v.menu.items.iter().filter(|i| i.prefix).count() == 1;
                    if !self.menu_ui.touched && !(item.prefix && (name_prefix || unique)) {
                        return None;
                    }
                    let name = item.insert.trim_start_matches('/');
                    let needs_arg = self.catalog.resolve(name).is_some_and(|e| e.arg_required);
                    if needs_arg {
                        let ins = item.insert.clone();
                        self.apply_completion(v.menu.range, &ins, true);
                        return Some(Action::None);
                    }
                    let run = item.insert.clone();
                    self.input.set(&run);
                    None
                } else {
                    let argtext = &text[v.menu.range.0..];
                    // Closed sets (on/off, list) always take the selection; open ones
                    // (model ids, session ids, and free-text /goal and /cd) keep what was
                    // typed unless the user navigated.
                    // A model list with nothing typed yet is a picker: Enter takes the highlighted entry.
                    let closed = matches!(
                        &v.menu.kind,
                        Kind::Args {
                            cmd,
                            arg: ArgKind::Fixed(_),
                        } if !matches!(cmd.as_str(), "goal" | "cd")
                    ) || (argtext.is_empty()
                        && matches!(
                            &v.menu.kind,
                            Kind::Args {
                                arg: ArgKind::Models,
                                ..
                            }
                        ));
                    if (self.menu_ui.touched || (closed && !accepted_alias(&text, argtext)))
                        && !argtext.eq_ignore_ascii_case(&item.insert)
                    {
                        let ins = item.insert.clone();
                        self.apply_completion(v.menu.range, &ins, false);
                    }
                    None
                }
            }
            _ => None,
        }
    }

    /// A pending request for the model list; marks it in flight.
    pub fn take_models_request(&mut self) -> Option<ModelSource> {
        if self.models_fetch != Fetch::Wanted {
            return None;
        }
        match &self.model_source {
            Some(s) => {
                self.models_fetch = Fetch::Pending;
                Some(s.clone())
            }
            None => {
                self.models_fetch = Fetch::Done;
                None
            }
        }
    }

    pub fn take_sessions_request(&mut self) -> bool {
        let want = self.sessions_fetch == Fetch::Wanted;
        if want {
            self.sessions_fetch = Fetch::Pending;
        }
        want
    }

    pub fn set_models(&mut self, list: Result<Vec<String>, String>) {
        self.models_fetch = Fetch::Done;
        match list {
            Ok(l) => self.arg_data.models = l,
            Err(e) => {
                let why: String = e.chars().filter(|c| !c.is_control()).take(120).collect();
                if let Some(p) = &mut self.orch_panel {
                    p.status = Some(format!(
                        "model list unavailable ({why}): built-in suggestions"
                    ));
                } else {
                    self.notice(format!(
                        "could not fetch the model list ({why}); showing built-in suggestions"
                    ));
                }
            }
        }
    }

    pub fn set_sessions(&mut self, list: Vec<(String, String)>) {
        self.sessions_fetch = Fetch::Done;
        self.arg_data.sessions = list;
    }
}

fn cw(s: &str) -> usize {
    super::width::width(s)
}

fn pad(s: &str, w: usize) -> String {
    let c = cw(s);
    format!("{s}{}", " ".repeat(w.saturating_sub(c)))
}

/// Styled spans for `text` with the `positions` chars emphasised.
fn emphasised(text: &str, positions: &[usize], base: Style, hi: Style) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_hi = false;
    for (i, c) in text.chars().enumerate() {
        let h = positions.contains(&i);
        if h != run_hi && !run.is_empty() {
            out.push(Span::styled(
                std::mem::take(&mut run),
                if run_hi { hi } else { base },
            ));
        }
        run_hi = h;
        run.push(c);
    }
    if !run.is_empty() {
        out.push(Span::styled(run, if run_hi { hi } else { base }));
    }
    out
}

/// Rows the popup would use for `avail` free rows above the input.
pub fn popup_height(v: &MenuView, avail: usize) -> usize {
    if avail == 0 {
        return 0;
    }
    if v.menu.items.is_empty() {
        return 1;
    }
    let footer = usize::from(avail >= 4 && v.menu.items.len() > 1);
    let vis = MAX_ROWS.min(avail - footer).max(1).min(v.menu.items.len());
    vis + footer
}

/// Popup lines, each padded to exactly `width` columns.
pub fn popup_lines(v: &MenuView, width: usize, avail: usize) -> Vec<Line<'static>> {
    let dim = Style::default().add_modifier(Modifier::DIM);
    let h = popup_height(v, avail);
    if h == 0 || width == 0 {
        return vec![];
    }
    if let Some(hint) = &v.menu.hint {
        let t = clip(&format!(" {hint}"), width);
        return vec![Line::from(Span::styled(
            pad(&t, width),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::DIM),
        ))];
    }
    let items = &v.menu.items;
    let footer = avail >= 4 && items.len() > 1;
    let vis = h - usize::from(footer);
    let start = v
        .sel
        .saturating_sub(vis / 2)
        .min(items.len().saturating_sub(vis));
    let name_w = items
        .iter()
        .map(|i| cw(&i.label))
        .max()
        .unwrap_or(0)
        .min((width / 2).max(6));
    let hint_w = items.iter().map(|i| cw(&i.hint)).max().unwrap_or(0).min(14);
    // Narrow terminals drop the hint, then the description.
    let show_hint = hint_w > 0 && width >= 56;
    let show_desc = width >= 30;
    let mut lines = Vec::new();
    for (row, it) in items.iter().enumerate().skip(start).take(vis) {
        let selected = row == v.sel;
        let more_up = row == start && start > 0;
        let more_down = row + 1 == start + vis && start + vis < items.len();
        let base = if selected {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default().fg(Color::Cyan)
        };
        let hi = if selected {
            base.add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        };
        let sub = if selected { base } else { dim };
        let mut spans = vec![Span::styled(" ", sub)];
        let mut used = 1;
        let label = clip(&it.label, name_w);
        used += name_w;
        spans.extend(emphasised(&label, &it.positions, base, hi));
        spans.push(Span::styled(
            " ".repeat(name_w.saturating_sub(cw(&label))),
            base,
        ));
        if show_hint {
            let t = clip(&it.hint, hint_w);
            spans.push(Span::styled(format!("  {}", pad(&t, hint_w)), sub));
            used += 2 + hint_w;
        }
        if show_desc && width > used + 4 {
            let room = width - used - 2 - 2; // gap before, marker column after
            spans.push(Span::styled(format!("  {}", clip(&it.desc, room)), sub));
        }
        let cur: usize = spans.iter().map(|s| cw(&s.content)).sum();
        let marker = if more_up {
            "▲"
        } else if more_down {
            "▼"
        } else {
            " "
        };
        let fill = width.saturating_sub(cur + 1);
        spans.push(Span::styled(" ".repeat(fill), sub));
        spans.push(Span::styled(marker, sub));
        lines.push(Line::from(spans));
    }
    if footer {
        let total = items.len();
        let t = format!(
            " ↑↓ select  Tab complete  Esc close   {}/{}",
            v.sel + 1,
            total
        );
        lines.push(Line::from(Span::styled(pad(&clip(&t, width), width), dim)));
    }
    lines
}

/// The popup rect: directly above `input_area`, inside `bounds`, never touching it.
pub fn popup_rect(bounds: Rect, input_area: Rect, h: usize) -> Rect {
    let avail = input_area.y.saturating_sub(bounds.y);
    let h = (h as u16).min(avail);
    Rect::new(input_area.x, input_area.y - h, input_area.width, h)
}

pub fn draw_popup(f: &mut Frame, bounds: Rect, input_area: Rect, v: &MenuView) {
    let avail = input_area.y.saturating_sub(bounds.y) as usize;
    let lines = popup_lines(v, input_area.width as usize, avail);
    if lines.is_empty() {
        return;
    }
    let r = popup_rect(bounds, input_area, lines.len());
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(lines), r);
}

/// Display width helper for the ghost suffix clip.
pub fn ghost_span(ghost: &str, used_cols: usize, inner_w: usize) -> Option<Span<'static>> {
    let room = inner_w.saturating_sub(used_cols);
    let out = super::width::prefix(ghost, room).0.to_string();
    (!out.is_empty()).then(|| Span::styled(out, Style::default().add_modifier(Modifier::DIM)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }
    fn st() -> ChatState {
        ChatState {
            session_id: Some("s1".into()),
            ..Default::default()
        }
    }
    fn press(s: &mut ChatState, k: KeyEvent) -> Action {
        s.on_key(k)
    }
    fn type_str(s: &mut ChatState, t: &str) {
        for c in t.chars() {
            s.on_key(key(KeyCode::Char(c)));
        }
    }
    fn names(s: &ChatState) -> Vec<String> {
        s.menu_view()
            .map(|v| v.menu.items.iter().map(|i| i.label.clone()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn enter_on_a_mistyped_command_does_not_run_a_fuzzy_match() {
        use crate::tui::state::Command;
        let mut s = st();
        type_str(&mut s, "/ndo");
        // the menu may offer /undo for the letters n-d-o, but the user typed no such command
        let a = press(&mut s, key(KeyCode::Enter));
        assert!(!matches!(a, Action::Command(Command::Undo)), "{a:?}");
        assert!(!matches!(a, Action::Command(Command::Quit)));
        // an ambiguous prefix whose first hit is only an ALIAS (`/c`: new has the alias clear) runs nothing
        let mut s = st();
        type_str(&mut s, "/c");
        let a = press(&mut s, key(KeyCode::Enter));
        assert!(!matches!(a, Action::Command(Command::New)), "{a:?}");
        // an unambiguous alias prefix completes
        let mut s = st();
        type_str(&mut s, "/cle");
        let a = press(&mut s, key(KeyCode::Enter));
        assert!(matches!(a, Action::Command(Command::New)), "{a:?}");
        // a prefix still completes and runs
        let mut s = st();
        type_str(&mut s, "/und");
        let a = press(&mut s, key(KeyCode::Enter));
        assert!(matches!(a, Action::Command(Command::Undo)), "{a:?}");
    }

    #[test]
    fn slash_alone_lists_everything_and_plain_text_has_no_menu() {
        let mut s = st();
        type_str(&mut s, "hello");
        assert!(s.menu_view().is_none());
        s.input.clear();
        s.on_key(key(KeyCode::Esc));
        type_str(&mut s, "/");
        assert_eq!(names(&s).len(), s.catalog.entries().len());
        assert_eq!(names(&s)[0], "/help");
    }

    #[test]
    fn typing_filters_live_and_hides_without_match() {
        let mut s = st();
        type_str(&mut s, "/re");
        let mut head: Vec<String> = names(&s)[..4].to_vec();
        head.sort();
        assert_eq!(head, ["/rename", "/research", "/resume", "/retry"]);
        type_str(&mut s, "s");
        assert!(
            ["/resume", "/research"].contains(&names(&s)[0].as_str()),
            "{:?}",
            names(&s)
        );
        type_str(&mut s, "zz");
        assert!(s.menu_view().is_none());
        // Multi-line input never opens it.
        s.input.set("/re\nx");
        s.sync_menu();
        assert!(s.menu_view().is_none());
    }

    #[test]
    fn menu_hidden_when_cursor_leaves_first_token_without_args() {
        let mut s = st();
        type_str(&mut s, "/new ");
        assert!(s.menu_view().is_none()); // no hint, no candidates
        type_str(&mut s, "/model ");
        s.input.set("/model gpt more");
        assert!(s.menu_view().is_none());
    }

    #[test]
    fn tab_single_match_completes_with_space() {
        let mut s = st();
        type_str(&mut s, "/orch");
        press(&mut s, key(KeyCode::Tab));
        assert_eq!(s.input.text(), "/orchestrate ");
        assert_eq!(s.input.cursor(), 13);
    }

    #[test]
    fn tab_common_prefix_then_selected() {
        let mut s = st();
        s.catalog.extend([
            super::super::commands::CommandEntry::plugin("p", "reload", "reload plugins"),
            super::super::commands::CommandEntry::plugin("p", "reloaded", "x"),
        ]);
        type_str(&mut s, "/rel");
        // prefix pool: reload, reloaded -> lcp "/reload" > "/rel"
        press(&mut s, key(KeyCode::Tab));
        assert_eq!(s.input.text(), "/reload");
        // lcp no longer extends: complete the selected one with a space.
        press(&mut s, key(KeyCode::Tab));
        assert_eq!(s.input.text(), "/reload ");
    }

    #[test]
    fn tab_with_ambiguous_prefix_completes_selected() {
        let mut s = st();
        type_str(&mut s, "/re");
        let first = names(&s)[0].clone();
        let second = names(&s)[1].clone();
        press(&mut s, key(KeyCode::Tab));
        assert_eq!(s.input.text(), format!("{first} "));
        let mut s = st();
        type_str(&mut s, "/re");
        press(&mut s, key(KeyCode::Down));
        press(&mut s, key(KeyCode::Tab));
        assert_eq!(s.input.text(), format!("{second} "));
    }

    #[test]
    fn selection_wraps_and_ctrl_pn_work() {
        let mut s = st();
        type_str(&mut s, "/");
        let n = s.catalog.entries().len();
        press(&mut s, key(KeyCode::Up));
        assert_eq!(s.menu_view().unwrap().sel, n - 1);
        press(&mut s, key(KeyCode::Down));
        assert_eq!(s.menu_view().unwrap().sel, 0);
        press(&mut s, ctrl('n'));
        assert_eq!(s.menu_view().unwrap().sel, 1);
        press(&mut s, ctrl('p'));
        press(&mut s, ctrl('p'));
        assert_eq!(s.menu_view().unwrap().sel, n - 1);
        // Typing resets the selection.
        type_str(&mut s, "r");
        assert_eq!(s.menu_view().unwrap().sel, 0);
    }

    #[test]
    fn up_down_recall_history_when_no_popup() {
        let mut s = st();
        s.history.push("earlier");
        press(&mut s, key(KeyCode::Up));
        assert_eq!(s.input.text(), "earlier");
        press(&mut s, key(KeyCode::Down));
        assert_eq!(s.input.text(), "");
        // Popup open: Up moves the selection, history untouched.
        type_str(&mut s, "/");
        press(&mut s, key(KeyCode::Up));
        assert_eq!(s.input.text(), "/");
    }

    #[test]
    fn enter_runs_argless_selection_or_waits_for_required_arg() {
        let mut s = st();
        type_str(&mut s, "/ne");
        assert_eq!(
            press(&mut s, key(KeyCode::Enter)),
            Action::Command(super::super::state::Command::New)
        );
        assert!(s.input.is_empty());
        // Required argument: inserts and waits.
        type_str(&mut s, "/res");
        assert_eq!(press(&mut s, key(KeyCode::Enter)), Action::None);
        assert_eq!(s.input.text(), "/resume ");
        // Exactly a command: just runs it. Bare `/model` with nothing to pick from (no provider,
        // no model) runs too, so the app can say why; with a model it opens the picker.
        let mut s = st();
        type_str(&mut s, "/model");
        assert_eq!(
            press(&mut s, key(KeyCode::Enter)),
            Action::Command(super::super::state::Command::Model(None))
        );
        let mut s = st();
        s.model = Some("m-cur".into());
        type_str(&mut s, "/model");
        assert_eq!(press(&mut s, key(KeyCode::Enter)), Action::None);
        assert_eq!(s.input.text(), "/model ");
        assert!(matches!(
            s.menu_view(),
            Some(v) if matches!(&v.menu.kind, Kind::Args { arg: ArgKind::Models, .. })
        ));
        // Alias exactly typed runs as typed.
        let mut s = st();
        type_str(&mut s, "/exit");
        assert_eq!(
            press(&mut s, key(KeyCode::Enter)),
            Action::Command(super::super::state::Command::Quit)
        );
    }

    #[test]
    fn model_enter_without_arg_opens_picker() {
        let mut s = st();
        s.arg_data.models = vec!["m-a".into(), "m-b".into()];
        s.model = Some("m-cur".into());
        type_str(&mut s, "/model");
        assert_eq!(press(&mut s, key(KeyCode::Enter)), Action::None);
        assert_eq!(s.input.text(), "/model ");
        assert!(s.menu_ui.dismissed.is_none());
        // Opening it asks for the live list, as typing `/model ` does.
        assert_eq!(s.models_fetch, Fetch::Wanted);
        assert_eq!(names(&s), ["m-cur", "m-a", "m-b"]);
        press(&mut s, key(KeyCode::Down));
        assert_eq!(
            press(&mut s, key(KeyCode::Enter)),
            Action::Command(super::super::state::Command::Model(Some("m-a".into())))
        );
        // Esc closes an open picker.
        let mut s = st();
        s.arg_data.models = vec!["m-a".into(), "m-b".into()];
        type_str(&mut s, "/model");
        press(&mut s, key(KeyCode::Enter));
        assert!(s.menu_view().is_some());
        assert_eq!(press(&mut s, key(KeyCode::Esc)), Action::None);
        assert!(s.menu_view().is_none());
    }

    #[test]
    fn enter_with_selection_moved_runs_that_command() {
        let mut s = st();
        type_str(&mut s, "/");
        press(&mut s, key(KeyCode::Down)); // help -> sessions
        assert_eq!(
            press(&mut s, key(KeyCode::Enter)),
            Action::Command(super::super::state::Command::Sessions)
        );
    }

    #[test]
    fn esc_layers() {
        let mut s = st();
        type_str(&mut s, "/mo");
        assert!(s.menu_view().is_some());
        press(&mut s, key(KeyCode::Esc));
        assert!(s.menu_view().is_none());
        assert_eq!(s.input.text(), "/mo");
        type_str(&mut s, "d");
        assert!(s.menu_view().is_some()); // typing reopens
        press(&mut s, key(KeyCode::Esc));
        press(&mut s, key(KeyCode::Esc));
        assert!(s.input.is_empty());
    }

    #[test]
    fn ghost_suffix() {
        let mut s = st();
        type_str(&mut s, "/mo");
        assert_eq!(s.menu_view().unwrap().ghost.as_deref(), Some("del"));
        type_str(&mut s, "del");
        assert_eq!(s.menu_view().unwrap().ghost, None);
        // Fuzzy top hit has no ghost.
        let mut s = st();
        type_str(&mut s, "/mdl");
        assert_eq!(s.menu_view().unwrap().ghost, None);
    }

    #[test]
    fn model_args_complete_and_enter_keeps_typed_custom_ids() {
        let mut s = st();
        s.arg_data.models = vec!["gpt-4o".into(), "gpt-4o-mini".into(), "o3".into()];
        type_str(&mut s, "/model gp");
        assert_eq!(names(&s), ["gpt-4o", "gpt-4o-mini"]);
        press(&mut s, key(KeyCode::Tab)); // common prefix of both = gpt-4o
        assert_eq!(s.input.text(), "/model gpt-4o");
        press(&mut s, key(KeyCode::Tab));
        assert_eq!(s.input.text(), "/model gpt-4o"); // completes the selected (same) one
                                                     // Custom id not in the list: Enter runs what was typed.
        let mut s = st();
        s.arg_data.models = vec!["gpt-4o".into()];
        type_str(&mut s, "/model gpt-");
        assert_eq!(
            press(&mut s, key(KeyCode::Enter)),
            Action::Command(super::super::state::Command::Model(Some("gpt-".into())))
        );
        // Moved selection: Enter picks it.
        let mut s = st();
        s.arg_data.models = vec!["aaa".into(), "abb".into()];
        type_str(&mut s, "/model a");
        press(&mut s, key(KeyCode::Down));
        assert_eq!(
            press(&mut s, key(KeyCode::Enter)),
            Action::Command(super::super::state::Command::Model(Some("abb".into())))
        );
    }

    #[test]
    fn orchestrate_agents_compact_and_resume_args() {
        let mut s = st();
        type_str(&mut s, "/orchestrate ");
        assert_eq!(
            names(&s),
            ["worker", "main", "profile", "off", "status", "on"]
        );
        type_str(&mut s, "of");
        assert_eq!(names(&s), ["off", "profile"], "prefix first, then fuzzy");
        assert_eq!(
            s.clone_input_run(),
            Action::Command(super::super::state::Command::Orchestrate(Some(false)))
        );
        let mut s = st();
        type_str(&mut s, "/orchestrate of");
        press(&mut s, key(KeyCode::Tab));
        assert_eq!(s.input.text(), "/orchestrate off");
        let mut s = st();
        type_str(&mut s, "/agents ");
        assert_eq!(names(&s), ["list"]);
        let mut s = st();
        type_str(&mut s, "/compact ");
        let v = s.menu_view().unwrap();
        assert!(v.menu.items.is_empty() && v.menu.hint.as_deref().unwrap().contains("[focus]"));
        // Free text after the hint hides it.
        type_str(&mut s, "keep");
        assert!(s.menu_view().is_none());
        let mut s = st();
        s.arg_data.sessions = vec![
            ("abc-1".into(), "first chat".into()),
            ("xyz-2".into(), "second".into()),
        ];
        type_str(&mut s, "/resume ");
        assert_eq!(names(&s), ["abc-1", "xyz-2"]);
        assert_eq!(s.menu_view().unwrap().menu.items[0].desc, "first chat");
        type_str(&mut s, "x");
        press(&mut s, key(KeyCode::Enter));
        // not touched: runs the typed text
        let mut s = st();
        s.arg_data.sessions = vec![("abc-1".into(), "t".into())];
        type_str(&mut s, "/resume ");
        press(&mut s, key(KeyCode::Down));
        assert_eq!(
            press(&mut s, key(KeyCode::Enter)),
            Action::Command(super::super::state::Command::Resume("abc-1".into()))
        );
    }

    #[test]
    fn orchestrate_role_picker_lists_models_and_enter_applies() {
        use super::super::state::{Block, Command};
        let cmd = |worker, model: Option<&str>| {
            Action::Command(Command::OrchestrateModel {
                worker,
                model: model.map(Into::into),
            })
        };
        let mut s = st();
        s.arg_data.models = vec!["m-new".into(), "m-old".into()];
        s.model = Some("m-cur".into());
        type_str(&mut s, "/orchestrate worker ");
        assert_eq!(
            names(&s),
            ["m-new", "m-old"],
            "the session model is not the worker's"
        );
        // Nothing typed: Enter takes the highlighted entry, after moving too.
        press(&mut s, key(KeyCode::Down));
        assert_eq!(press(&mut s, key(KeyCode::Enter)), cmd(true, Some("m-old")));
        let mut s = st();
        s.arg_data.models = vec!["m-new".into(), "m-old".into()];
        type_str(&mut s, "/orchestrate main m-o");
        assert_eq!(names(&s), ["m-old"]);
        assert_eq!(press(&mut s, key(KeyCode::Enter)), cmd(false, Some("m-o")));
        // Esc closes the popup and changes nothing.
        let mut s = st();
        s.arg_data.models = vec!["m-new".into()];
        type_str(&mut s, "/orchestrate worker ");
        press(&mut s, key(KeyCode::Esc));
        assert!(s.menu_view().is_none());
        assert_eq!(s.input.text(), "/orchestrate worker ");
        // Other commands / extra words never open a model list.
        let mut s = st();
        type_str(&mut s, "/orchestrate on m");
        assert!(s.menu_view().is_none());
        type_str(&mut s, "x y");
        assert!(s.menu_view().is_none());
        // The model fetch is requested for the role picker (live list, like /model).
        let mut s = st();
        s.model_source = Some(ModelSource {
            style: crate::onboarding::providers::Style::Anthropic,
            base_url: "http://x".into(),
            api_key: "k".into(),
        });
        type_str(&mut s, "/orchestrate main ");
        s.sync_menu();
        assert!(s.take_models_request().is_some());
        // A failed fetch keeps the built-in suggestions and says so.
        s.arg_data.model_fallback = vec!["builtin-1".into()];
        s.set_models(Err("network error".into()));
        assert_eq!(names(&s), ["builtin-1"]);
        assert!(matches!(
            s.blocks.last(),
            Some(Block::Notice(n)) if n.contains("network error") && n.contains("built-in suggestions")
        ));
    }

    #[test]
    fn esc_hides_hint_line_before_clearing() {
        let mut s = st();
        type_str(&mut s, "/resume ");
        press(&mut s, key(KeyCode::Esc));
        assert_eq!(s.input.text(), "/resume ");
        assert!(s.menu_view().is_none());
        press(&mut s, key(KeyCode::Esc));
        assert!(s.input.is_empty());
    }

    #[test]
    fn lazy_fetch_requests_are_made_once() {
        let mut s = st();
        type_str(&mut s, "/model ");
        assert!(s.take_models_request().is_none()); // no source -> Done with fallback
        assert_eq!(s.models_fetch, Fetch::Done);
        let mut s = st();
        s.model_source = Some(ModelSource {
            style: crate::onboarding::providers::Style::OpenAi,
            base_url: "http://x".into(),
            api_key: "k".into(),
        });
        type_str(&mut s, "/model ");
        assert!(s.take_models_request().is_some());
        assert!(s.take_models_request().is_none());
        s.set_models(Ok(vec!["m1".into()]));
        assert_eq!(s.arg_data().models, vec!["m1".to_string()]);
        let mut s = st();
        type_str(&mut s, "/resume ");
        assert!(s.take_sessions_request());
        assert!(!s.take_sessions_request());
    }

    impl ChatState {
        /// Press Enter on a copy of the input (test helper).
        fn clone_input_run(&mut self) -> Action {
            let saved = self.input.clone();
            let a = self.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            self.input = saved;
            a
        }
    }

    fn view(s: &ChatState) -> MenuView {
        s.menu_view().unwrap()
    }

    #[test]
    fn popup_height_degrades() {
        let mut s = st();
        type_str(&mut s, "/");
        let v = view(&s);
        assert_eq!(popup_height(&v, 0), 0);
        assert_eq!(popup_height(&v, 1), 1);
        assert_eq!(popup_height(&v, 3), 3); // 3 rows, no footer
        assert_eq!(popup_height(&v, 4), 4); // 3 rows + footer
        assert_eq!(popup_height(&v, 30), MAX_ROWS + 1);
    }

    fn render(s: &ChatState, w: u16, h: u16) -> Vec<String> {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| crate::tui::render::draw(f, s)).unwrap();
        let b = t.backend().buffer().clone();
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| b[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn popup_renders_above_input_at_80_and_120() {
        for w in [80u16, 120] {
            let mut s = st();
            for i in 0..30 {
                s.notice(format!("transcript line {i}"));
            }
            type_str(&mut s, "/m");
            let rows = render(&s, w, 24);
            let input_top = rows
                .iter()
                .position(|r| r.contains("message (/help"))
                .unwrap();
            let pop = rows.iter().position(|r| r.contains("/model")).unwrap();
            assert!(
                pop < input_top,
                "popup must sit above the input box:\n{}",
                rows.join("\n")
            );
            assert!(rows[pop].contains("[id]") && rows[pop].contains("pick or switch the model"));
            // Input box intact: typed text visible inside it.
            assert!(rows[input_top + 1].contains("/m"));
            // Ghost suffix next to the typed text.
            assert!(rows[input_top + 1].contains("/model") || rows[input_top + 1].contains("odel"));
            for r in &rows {
                assert_eq!(
                    unicode_width::UnicodeWidthStr::width(r.as_str()),
                    w as usize
                );
            }
        }
    }

    #[test]
    fn popup_handles_cjk_and_never_overflows() {
        let mut s = st();
        s.catalog
            .extend([super::super::commands::CommandEntry::plugin(
                "p",
                "部署",
                "把当前项目部署到测试环境并且发送通知给所有人，这是一段很长的中文描述",
            )]);
        type_str(&mut s, "/");
        for w in [24u16, 30, 40, 80, 120] {
            let rows = render(&s, w, 20);
            for r in &rows {
                assert_eq!(
                    unicode_width::UnicodeWidthStr::width(r.as_str()),
                    w as usize,
                    "{r:?}"
                );
            }
        }
        let v = view(&s);
        for l in popup_lines(&v, 40, 12) {
            let total: usize = l.spans.iter().map(|s| cw(&s.content)).sum();
            assert_eq!(total, 40);
        }
    }

    #[test]
    fn single_row_popup_and_short_terminals() {
        let mut s = st();
        type_str(&mut s, "/");
        // Terminal so short that only 1 row is free above the input.
        let mut t = Terminal::new(TestBackend::new(60, 5)).unwrap();
        t.draw(|f| crate::tui::render::draw(f, &s)).unwrap();
        let b = t.backend().buffer().clone();
        let rows: Vec<String> = (0..5)
            .map(|y| (0..60).map(|x| b[(x, y)].symbol().to_string()).collect())
            .collect();
        let input_top = rows
            .iter()
            .position(|r| r.contains("message (/help"))
            .unwrap();
        assert!(rows[input_top - 1].contains("/help"), "{}", rows.join("\n"));
        assert_eq!(input_top, 1, "exactly one popup row");
        // Too short for any popup row: must not panic.
        for h in 1..8u16 {
            let _ = render(&s, 40, h);
        }
    }

    #[test]
    fn popup_rect_never_overlaps_input() {
        let bounds = Rect::new(0, 0, 80, 20);
        for y in 0..=20u16 {
            for h in 0..12usize {
                let input = Rect::new(0, y.min(17), 80, 3);
                let r = popup_rect(bounds, input, h);
                assert!(r.y + r.height <= input.y);
                assert!(r.y >= bounds.y);
            }
        }
    }

    #[test]
    fn scroll_markers_and_window_follow_selection() {
        let mut s = st();
        type_str(&mut s, "/");
        let n = s.catalog.entries().len();
        assert!(n > MAX_ROWS);
        let text = |v: &MenuView| {
            popup_lines(v, 80, 30)
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
        };
        let t = text(&view(&s));
        assert!(t[MAX_ROWS - 1].trim_end().ends_with('▼') && !t[0].trim_end().ends_with('▲'));
        for _ in 0..n - 1 {
            press(&mut s, key(KeyCode::Down));
        }
        let v = view(&s);
        let t = text(&v);
        assert!(t[0].trim_end().ends_with('▲'));
        assert!(t.iter().any(|r| r.contains("/quit")));
        assert!(t.last().unwrap().contains(&format!("{n}/{n}")));
    }

    #[test]
    fn hint_line_shown_after_complete_command() {
        let mut s = st();
        type_str(&mut s, "/resume ");
        let rows = render(&s, 80, 20);
        let input_top = rows
            .iter()
            .position(|r| r.contains("message (/help"))
            .unwrap();
        assert!(
            rows[input_top - 1].contains("/resume <id>"),
            "{}",
            rows.join("\n")
        );
    }

    /// Random keystrokes (including multi-byte characters around `/`, Tab, Enter, arrows, kills):
    /// the menu, the completion splice and the editor never panic or split a character.
    #[test]
    fn random_keystrokes_never_panic_in_the_command_menu() {
        const CHARS: &[char] = &[
            '/', '/', '/', ' ', 'm', 'o', 'd', 'e', 'l', 'r', 's', 'é', '中', '😀', '\u{200d}',
            '-', 'a',
        ];
        let mut seed: u64 = 0xdead_beef_cafe_f00d;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..150 {
            let mut s = st();
            for step in 0..80 {
                let k = match next() % 22 {
                    0..=8 => key(KeyCode::Char(CHARS[(next() % CHARS.len() as u64) as usize])),
                    9 => key(KeyCode::Tab),
                    10 => key(KeyCode::Enter),
                    11 => key(KeyCode::Up),
                    12 => key(KeyCode::Down),
                    13 => key(KeyCode::Left),
                    14 => key(KeyCode::Right),
                    15 => key(KeyCode::Backspace),
                    16 => key(KeyCode::Delete),
                    17 => key(KeyCode::Home),
                    18 => key(KeyCode::End),
                    19 => key(KeyCode::Esc),
                    20 => ctrl(['a', 'e', 'w', 'u', 'k'][(next() % 5) as usize]),
                    _ => ctrl(['p', 'n'][(next() % 2) as usize]),
                };
                let _ = s.on_key(k);
                s.sync_menu();
                let ctx = format!(
                    "round {round} step {step} text {:?} cursor {}",
                    s.input.text(),
                    s.input.cursor()
                );
                assert!(s.input.text().is_char_boundary(s.input.cursor()), "{ctx}");
                if let Some(v) = s.menu_view() {
                    let (a, b) = v.menu.range;
                    let t = s.input.text();
                    assert!(a <= b && b <= t.len(), "{ctx}: range {a}..{b}");
                    assert!(
                        t.is_char_boundary(a) && t.is_char_boundary(b),
                        "{ctx}: range {a}..{b}"
                    );
                    assert!(v.sel < v.menu.items.len().max(1), "{ctx}: sel {}", v.sel);
                }
            }
        }
    }

    #[test]
    fn orchestrate_profile_completion_by_word() {
        let mut s = st();
        s.arg_data.profiles = vec![
            ("tester".into(), "review".into()),
            ("runner".into(), "code".into()),
        ];
        s.arg_data.models = vec!["m-1".into(), "m-2".into()];
        type_str(&mut s, "/orchestrate profile ");
        assert_eq!(names(&s), ["list", "add", "rm", "model", "prompt"]);
        type_str(&mut s, "ad");
        press(&mut s, key(KeyCode::Tab));
        assert_eq!(s.input.text(), "/orchestrate profile add");
        // the name is free text: a hint, no candidates
        type_str(&mut s, " ");
        let v = s.menu_view().unwrap();
        assert!(v.menu.items.is_empty());
        assert!(
            v.menu.hint.as_deref().unwrap().contains("<name> <role>"),
            "{:?}",
            v.menu.hint
        );
        type_str(&mut s, "scout ");
        assert_eq!(names(&s), ["explore", "code", "review", "general"]);
        type_str(&mut s, "re");
        assert_eq!(names(&s), ["review", "explore"], "prefix first, then fuzzy");
        press(&mut s, key(KeyCode::Tab));
        assert_eq!(s.input.text(), "/orchestrate profile add scout review");
        type_str(&mut s, " ");
        assert_eq!(names(&s), ["m-1", "m-2"], "live models after the role");
        // profile names after rm / model / prompt, live models (plus none) after model <name>
        for sub in ["rm", "model", "prompt"] {
            s.input.set(&format!("/orchestrate profile {sub} "));
            assert_eq!(names(&s), ["tester", "runner"], "{sub}");
        }
        s.input.set("/orchestrate profile model tester ");
        assert_eq!(names(&s), ["m-1", "m-2", "none"]);
        s.input.set("/orchestrate profile model tester m-2 ");
        assert!(names(&s).is_empty());
        s.input.set("/orchestrate profile rm tester ");
        assert!(names(&s).is_empty(), "nothing after the name");
        s.input.set("/orchestrate profile prompt tester ");
        assert!(
            s.menu_view().unwrap().menu.hint.is_some(),
            "free text: hint only"
        );
        s.input
            .set("/orchestrate profile prompt tester be careful ");
        assert!(s.menu_view().is_none());
        // no profiles yet: a hint instead of an empty list
        s.arg_data.profiles.clear();
        s.input.set("/orchestrate profile rm ");
        let v = s.menu_view().unwrap();
        assert!(v.menu.items.is_empty() && v.menu.hint.as_deref().unwrap().contains("no profiles"));
        // existing second words are untouched
        s.input.set("/orchestrate bogus ");
        assert!(s.menu_view().is_none());
    }

    #[test]
    fn goal_and_cd_keep_free_text_on_enter_but_complete_on_tab_or_arrow() {
        use crate::tui::cwd::CdRequest;
        use crate::tui::state::Command;

        // `/goal car` is a subsequence of "clear" but must set the goal, not clear it.
        let mut s = st();
        type_str(&mut s, "/goal car");
        let a = press(&mut s, key(KeyCode::Enter));
        assert_eq!(a, Action::Command(Command::Goal(Some("car".into()))));

        // Empty `/goal ` + Enter shows the goal instead of clearing it.
        let mut s = st();
        type_str(&mut s, "/goal ");
        let a = press(&mut s, key(KeyCode::Enter));
        assert_eq!(a, Action::Command(Command::Goal(None)));

        // Tab and Down+Enter still complete `clear`.
        let mut s = st();
        type_str(&mut s, "/goal cl");
        press(&mut s, key(KeyCode::Tab));
        assert_eq!(s.input.text(), "/goal clear");

        let mut s = st();
        type_str(&mut s, "/goal cl");
        press(&mut s, key(KeyCode::Down));
        let a = press(&mut s, key(KeyCode::Enter));
        assert_eq!(a, Action::Command(Command::GoalClear));

        let mut s = st();
        type_str(&mut s, "/goal clear");
        let a = press(&mut s, key(KeyCode::Enter));
        assert_eq!(a, Action::Command(Command::GoalClear));

        // `/cd new` is a subsequence of "--new" but must enter the folder named `new`.
        let mut s = st();
        type_str(&mut s, "/cd new");
        let a = press(&mut s, key(KeyCode::Enter));
        assert_eq!(
            a,
            Action::Command(Command::Cd(CdRequest {
                path: "new".into(),
                create: false,
            }))
        );

        // Tab and Down+Enter still complete `--new`.
        let mut s = st();
        type_str(&mut s, "/cd n");
        press(&mut s, key(KeyCode::Tab));
        assert_eq!(s.input.text(), "/cd --new");

        let mut s = st();
        type_str(&mut s, "/cd n");
        press(&mut s, key(KeyCode::Down));
        let a = press(&mut s, key(KeyCode::Enter));
        assert_eq!(a, Action::Command(Command::Unknown("/cd --new".into())));
    }

    #[test]
    fn orchestrate_profile_completion_ideographic_space() {
        let mut s = st();
        s.arg_data.profiles = vec![("tester".into(), "review".into())];
        // a multi-byte space (U+3000) must not panic and must match the ASCII-space candidates
        for (typed, expected) in [
            (
                "/orchestrate profile\u{3000}",
                vec!["list", "add", "rm", "model", "prompt"],
            ),
            ("/orchestrate profile\u{3000}rm\u{3000}", vec!["tester"]),
        ] {
            let ascii = typed.replace('\u{3000}', " ");
            s.input.set(&ascii);
            let want = names(&s);
            s.input.set(typed);
            assert_eq!(names(&s), want, "{typed:?} vs {ascii:?}");
            assert_eq!(want, expected, "{typed:?}");
        }
    }

    #[test]
    fn enter_keeps_an_accepted_value_the_list_only_matches_loosely() {
        for line in ["/mode ro", "/permissions ro", "/mode RO"] {
            let mut s = st();
            type_str(&mut s, line);
            press(&mut s, key(KeyCode::Enter));
            assert_eq!(s.mode, crate::tui::state::ChatMode::ReadOnly, "{line}");
        }
    }
}
