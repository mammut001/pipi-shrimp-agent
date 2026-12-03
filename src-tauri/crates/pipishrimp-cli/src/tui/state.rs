//! Chat TUI state: events and keys in, state out. No I/O.

use pipishrimp_protocol::{
    CompletionState, Event, EventEnvelope, PermissionDecision, RiskLevel, TokenUsage, ToolCall,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    User(String),
    Assistant(String),
    Reasoning(String),
    Tool { id: String, name: String, args: String, result: Option<(String, bool)>, collapsed: bool },
    Notice(String),
    Error(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingPermission {
    pub request_id: String,
    pub tool: ToolCall,
    pub risk: RiskLevel,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Sessions,
    Resume(String),
    New,
    Provider,
    Quit,
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    None,
    Submit(String),
    Command(Command),
    Cancel,
    Quit,
    Permission(String, PermissionDecision),
}

#[derive(Default)]
pub struct ChatState {
    pub blocks: Vec<Block>,
    pub input: String,
    pub pending: Option<PendingPermission>,
    pub busy: bool,
    pub cancel_requested: bool,
    pub completion: Option<CompletionState>,
    pub model: Option<String>,
    pub usage: TokenUsage,
    pub status: Option<String>,
    pub session_id: Option<String>,
    /// Lines scrolled up from the bottom.
    pub scroll: usize,
    pub turn_id: Option<String>,
}

pub fn parse_command(text: &str) -> Option<Command> {
    let t = text.trim();
    let rest = t.strip_prefix('/')?;
    let mut it = rest.split_whitespace();
    Some(match (it.next()?, it.next()) {
        ("sessions", _) => Command::Sessions,
        ("resume", Some(id)) => Command::Resume(id.to_string()),
        ("new", _) => Command::New,
        ("provider", _) => Command::Provider,
        ("quit" | "exit", _) => Command::Quit,
        _ => Command::Unknown(t.to_string()),
    })
}

impl ChatState {
    pub fn notice(&mut self, s: impl Into<String>) {
        self.blocks.push(Block::Notice(s.into()));
    }

    pub fn begin_turn(&mut self, text: &str) {
        self.blocks.push(Block::User(text.to_string()));
        self.busy = true;
        self.cancel_requested = false;
        self.completion = None;
        self.scroll = 0;
    }

    pub fn reset_session(&mut self, id: String) {
        self.blocks.clear();
        self.session_id = Some(id);
        self.busy = false;
        self.pending = None;
        self.usage = TokenUsage::default();
        self.completion = None;
        self.scroll = 0;
    }

    pub fn apply_event(&mut self, env: EventEnvelope) {
        if self.session_id.as_deref().is_some_and(|s| s != env.session_id) {
            return;
        }
        if env.turn_id.is_some() {
            self.turn_id = env.turn_id.clone();
        }
        match env.event {
            Event::TextDelta { content } => match self.blocks.last_mut() {
                Some(Block::Assistant(s)) => s.push_str(&content),
                _ => self.blocks.push(Block::Assistant(content)),
            },
            Event::ReasoningDelta { content } => match self.blocks.last_mut() {
                Some(Block::Reasoning(s)) => s.push_str(&content),
                _ => self.blocks.push(Block::Reasoning(content)),
            },
            Event::ToolCall { tool } => self.blocks.push(Block::Tool {
                id: tool.id,
                name: tool.name,
                args: tool.arguments,
                result: None,
                collapsed: true,
            }),
            Event::ToolResult { id, content, is_error } => {
                let slot = self.blocks.iter_mut().rev().find_map(|b| match b {
                    Block::Tool { id: i, result, .. } if *i == id => Some(result),
                    _ => None,
                });
                match slot {
                    Some(r) => *r = Some((content, is_error)),
                    None => self.notice(format!("tool result {id}: {content}")),
                }
            }
            Event::ToolsCancelled { tools, .. } => {
                let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
                self.notice(format!("tools cancelled: {}", names.join(", ")));
            }
            Event::StatusUpdate { message } => self.status = Some(message),
            Event::PermissionRequest { request_id, tool, risk, .. } => {
                self.pending = Some(PendingPermission { request_id, tool, risk });
            }
            Event::CompletionUpdate { state, detail } => {
                self.completion = Some(state);
                if let Some(d) = detail {
                    self.status = Some(d);
                }
            }
            Event::TurnComplete { token_usage } => {
                self.busy = false;
                self.cancel_requested = false;
                self.pending = None;
                if let Some(u) = token_usage {
                    self.usage.input_tokens += u.input_tokens;
                    self.usage.output_tokens += u.output_tokens;
                    if u.model.is_some() {
                        self.usage.model = u.model;
                    }
                }
            }
            Event::Error { error } => {
                self.blocks.push(Block::Error(error));
                self.busy = false;
                self.cancel_requested = false;
            }
        }
    }

    pub fn toggle_tools(&mut self) {
        let any_collapsed = self
            .blocks
            .iter()
            .any(|b| matches!(b, Block::Tool { collapsed: true, .. }));
        for b in &mut self.blocks {
            if let Block::Tool { collapsed, .. } = b {
                *collapsed = !any_collapsed;
            }
        }
    }

    pub fn on_paste(&mut self, text: &str) {
        if self.pending.is_none() {
            self.input.push_str(&text.replace('\r', "\n"));
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            if self.busy && !self.cancel_requested {
                self.cancel_requested = true;
                return Action::Cancel;
            }
            return Action::Quit;
        }
        if let Some(p) = &self.pending {
            let d = match key.code {
                KeyCode::Char('y') => Some(PermissionDecision::AllowOnce),
                KeyCode::Char('a') => Some(PermissionDecision::AllowSession),
                KeyCode::Char('n') | KeyCode::Esc => Some(PermissionDecision::Deny),
                _ => None,
            };
            return match d {
                Some(d) => {
                    let id = p.request_id.clone();
                    self.pending = None;
                    Action::Permission(id, d)
                }
                None => Action::None,
            };
        }
        match key.code {
            KeyCode::Char('d') if ctrl && self.input.is_empty() => Action::Quit,
            KeyCode::Char('t') if ctrl => {
                self.toggle_tools();
                Action::None
            }
            KeyCode::Char('j') if ctrl => {
                self.input.push('\n');
                Action::None
            }
            KeyCode::Enter => {
                if key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) {
                    self.input.push('\n');
                    return Action::None;
                }
                if self.input.ends_with('\\') {
                    self.input.pop();
                    self.input.push('\n');
                    return Action::None;
                }
                let text = self.input.trim().to_string();
                if text.is_empty() {
                    return Action::None;
                }
                if let Some(cmd) = parse_command(&text) {
                    self.input.clear();
                    return Action::Command(cmd);
                }
                if self.busy {
                    self.notice("a turn is in progress (Ctrl-C to cancel)");
                    return Action::None;
                }
                self.input.clear();
                Action::Submit(text)
            }
            KeyCode::Backspace => {
                self.input.pop();
                Action::None
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_add(10);
                Action::None
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_sub(10);
                Action::None
            }
            KeyCode::Char(c) if !ctrl => {
                self.input.push(c);
                Action::None
            }
            _ => Action::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(e: Event) -> EventEnvelope {
        EventEnvelope { session_id: "s1".into(), turn_id: Some("t1".into()), seq: 1, event: e }
    }
    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }
    fn st() -> ChatState {
        ChatState { session_id: Some("s1".into()), ..Default::default() }
    }

    #[test]
    fn deltas_coalesce() {
        let mut s = st();
        for t in ["he", "llo"] {
            s.apply_event(env(Event::TextDelta { content: t.into() }));
        }
        s.apply_event(env(Event::ReasoningDelta { content: "hmm".into() }));
        s.apply_event(env(Event::TextDelta { content: "!".into() }));
        assert_eq!(
            s.blocks,
            vec![
                Block::Assistant("hello".into()),
                Block::Reasoning("hmm".into()),
                Block::Assistant("!".into())
            ]
        );
    }

    #[test]
    fn tool_result_pairs_and_toggle() {
        let mut s = st();
        s.apply_event(env(Event::ToolCall {
            tool: ToolCall { id: "c1".into(), name: "bash".into(), arguments: "{}".into() },
        }));
        s.apply_event(env(Event::ToolResult { id: "c1".into(), content: "ok".into(), is_error: false }));
        assert!(matches!(&s.blocks[0], Block::Tool { result: Some((r, false)), collapsed: true, .. } if r == "ok"));
        s.toggle_tools();
        assert!(matches!(&s.blocks[0], Block::Tool { collapsed: false, .. }));
        s.toggle_tools();
        assert!(matches!(&s.blocks[0], Block::Tool { collapsed: true, .. }));
    }

    #[test]
    fn ctrl_c_cancels_then_quits() {
        let mut s = st();
        s.begin_turn("hi");
        assert_eq!(s.on_key(ctrl('c')), Action::Cancel);
        assert_eq!(s.on_key(ctrl('c')), Action::Quit);
        let mut idle = st();
        assert_eq!(idle.on_key(ctrl('c')), Action::Quit);
    }

    #[test]
    fn permission_keys() {
        for (c, d) in [
            ('y', PermissionDecision::AllowOnce),
            ('a', PermissionDecision::AllowSession),
            ('n', PermissionDecision::Deny),
        ] {
            let mut s = st();
            s.apply_event(env(Event::PermissionRequest {
                request_id: "p1".into(),
                tool: ToolCall { id: "c".into(), name: "bash".into(), arguments: "{}".into() },
                risk: RiskLevel::High,
                suggested_scope: None,
            }));
            assert_eq!(s.on_key(key(KeyCode::Char('x'))), Action::None);
            assert!(s.pending.is_some());
            assert_eq!(s.on_key(key(KeyCode::Char(c))), Action::Permission("p1".into(), d));
            assert!(s.pending.is_none());
        }
    }

    #[test]
    fn input_submit_and_multiline() {
        let mut s = st();
        for c in "a\\".chars() {
            s.on_key(key(KeyCode::Char(c)));
        }
        s.on_key(key(KeyCode::Enter));
        s.on_key(key(KeyCode::Char('b')));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        s.on_key(key(KeyCode::Char('c')));
        assert_eq!(s.input, "a\nb\nc");
        assert_eq!(s.on_key(key(KeyCode::Enter)), Action::Submit("a\nb\nc".into()));
        assert!(s.input.is_empty());
    }

    #[test]
    fn commands() {
        assert_eq!(parse_command("/sessions"), Some(Command::Sessions));
        assert_eq!(parse_command("/resume abc"), Some(Command::Resume("abc".into())));
        assert_eq!(parse_command("/new"), Some(Command::New));
        assert_eq!(parse_command("/provider"), Some(Command::Provider));
        assert_eq!(parse_command("/quit"), Some(Command::Quit));
        assert!(matches!(parse_command("/resume"), Some(Command::Unknown(_))));
        assert_eq!(parse_command("hello"), None);
        let mut s = st();
        for c in "/new".chars() {
            s.on_key(key(KeyCode::Char(c)));
        }
        assert_eq!(s.on_key(key(KeyCode::Enter)), Action::Command(Command::New));
    }

    #[test]
    fn usage_and_completion() {
        let mut s = st();
        s.begin_turn("x");
        s.apply_event(env(Event::CompletionUpdate { state: CompletionState::Verifying, detail: None }));
        s.apply_event(env(Event::TurnComplete {
            token_usage: Some(TokenUsage { input_tokens: 10, output_tokens: 5, model: Some("m".into()) }),
        }));
        assert!(!s.busy);
        assert_eq!((s.usage.input_tokens, s.usage.output_tokens), (10, 5));
        assert_eq!(s.completion, Some(CompletionState::Verifying));
    }

    #[test]
    fn other_session_events_ignored() {
        let mut s = st();
        let mut e = env(Event::TextDelta { content: "x".into() });
        e.session_id = "other".into();
        s.apply_event(e);
        assert!(s.blocks.is_empty());
    }
}
