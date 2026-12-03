//! Pure rendering of the onboarding screens.

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;

use super::state::{OnboardState, Step, Validation};

/// Mask a secret: everything hidden, except the last 4 chars once the key is
/// longer than 8 characters.
pub fn mask_key(key: &str) -> String {
    let n = key.chars().count();
    if n == 0 {
        return String::new();
    }
    if n <= 8 {
        return "•".repeat(n);
    }
    let tail: String = key.chars().skip(n - 4).collect();
    format!("{}{}", "•".repeat(n - 4), tail)
}

fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

#[allow(clippy::needless_late_init)]
pub fn draw(f: &mut Frame, s: &OnboardState) {
    let area = f.area();
    let block = Block::default().borders(Borders::ALL).title(" pipishrimp setup ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [body, footer] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(2)]).areas::<2>(inner);

    let mut lines: Vec<Line> = Vec::new();
    let hint: &str;
    match s.step {
        Step::Welcome => {
            lines.push(Line::from("Welcome to pipishrimp."));
            lines.push(Line::from(""));
            lines.push(Line::from("Pick an AI provider and paste an API key to get started."));
            lines.push(Line::from("Your key is stored in the OS keychain, never in a plain config file."));
            hint = "Enter: continue   Esc: skip";
        }
        Step::Provider => {
            lines.push(Line::from(format!("Choose a provider  (filter: {}_)", s.filter)));
            lines.push(Line::from(""));
            let list = s.visible_providers();
            if list.is_empty() {
                lines.push(Line::from(Span::styled("no match", dim())));
            }
            for (i, p) in list.iter().enumerate() {
                let sel = i == s.selected;
                let st = if sel {
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("{} {}", if sel { ">" } else { " " }, p.name), st),
                    Span::styled(format!("  ({})", p.id), dim()),
                ]));
            }
            hint = "Up/Down: select   type: filter   Enter: choose   Esc: back";
        }
        Step::ApiKey => {
            let p = s.provider.expect("provider chosen");
            lines.push(Line::from(format!("{} API key", p.name)));
            lines.push(Line::from(Span::styled(format!("hint: {}", p.key_hint), dim())));
            lines.push(Line::from(""));
            let shown = if s.key_from_env {
                format!("(from ${})", p.env_var)
            } else {
                format!("{}_", mask_key(&s.api_key))
            };
            lines.push(Line::from(vec![Span::raw("Key: "), Span::raw(shown)]));
            hint = "paste or type the key   Enter: continue   Esc: back";
        }
        Step::BaseUrl => {
            let p = s.provider.expect("provider chosen");
            lines.push(Line::from("Base URL"));
            if p.needs_base_url() {
                lines.push(Line::from(Span::styled("required for this provider", dim())));
            } else {
                lines.push(Line::from(Span::styled("default is fine for most users; edit to override", dim())));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(format!("URL: {}_", s.base_url)));
            hint = "Enter: continue   Esc: back";
        }
        Step::Model => {
            let _ = s.provider.expect("provider chosen");
            lines.push(Line::from("Model"));
            lines.push(Line::from(""));
            if s.models_loading {
                lines.push(Line::from(Span::styled("Fetching the latest models...", dim())));
            }
            let choices = s.model_choices();
            let shown = super::validate::MAX_LIVE_MODELS;
            // Keep the selected model visible even when it sits beyond the cap.
            let sel_idx = choices.iter().position(|m| *m == s.model).unwrap_or(0);
            let start = if sel_idx >= shown { sel_idx + 1 - shown } else { 0 };
            for m in choices.iter().skip(start).take(shown) {
                let sel = *m == s.model;
                lines.push(Line::from(format!("{} {}", if sel { ">" } else { " " }, m)));
            }
            if choices.len() > shown {
                lines.push(Line::from(Span::styled(
                    format!("  ({} models; Up/Down scrolls, or type any model name)", choices.len()),
                    dim(),
                )));
            }
            if let Some(note) = &s.models_note {
                lines.push(Line::from(Span::styled(note.clone(), dim())));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(format!("Selected: {}_", s.model)));
            hint = "Up/Down: pick   type: custom name   Enter: continue   Esc: back";
        }
        Step::Validate => {
            lines.push(Line::from("Check the key (optional)"));
            lines.push(Line::from(""));
            let (msg, st) = match &s.validation {
                Validation::Idle => ("Not checked yet.".to_string(), Style::default()),
                Validation::Running => ("Checking...".to_string(), Style::default().fg(Color::Yellow)),
                Validation::Ok => ("Key accepted.".to_string(), Style::default().fg(Color::Green)),
                Validation::Failed(e) => (format!("Check failed: {e}"), Style::default().fg(Color::Red)),
            };
            lines.push(Line::from(Span::styled(msg, st)));
            if let Some(p) = s.provider {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    format!("{} / {} / key {}", p.name, s.model, mask_key(&s.api_key)),
                    dim(),
                )));
            }
            hint = match s.validation {
                Validation::Idle => "Enter: validate   s: save without validating   Esc: back",
                Validation::Running => "please wait",
                Validation::Ok => "Enter: save   Esc: back",
                Validation::Failed(_) => "Enter: save anyway   r: retry   Esc: back",
            };
        }
        Step::Done => {
            lines.push(Line::from(Span::styled("Saved.", Style::default().fg(Color::Green))));
            if let Some(n) = &s.saved_note {
                lines.push(Line::from(n.clone()));
            }
            lines.push(Line::from("Re-run any time with /provider or `pipishrimp login`."));
            hint = "Enter: start chatting";
        }
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);

    let mut foot: Vec<Line> = Vec::new();
    if let Some(e) = &s.error {
        foot.push(Line::from(Span::styled(e.clone(), Style::default().fg(Color::Red))));
    }
    foot.push(Line::from(Span::styled(hint, dim())));
    f.render_widget(Paragraph::new(foot), Rect { ..footer });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;

    fn dump(s: &OnboardState) -> String {
        let mut t = Terminal::new(TestBackend::new(70, 20)).unwrap();
        t.draw(|f| draw(f, s)).unwrap();
        let buf = t.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn mask() {
        assert_eq!(mask_key("abc"), "•••");
        assert_eq!(mask_key("sk-1234567890wxyz"), "•••••••••••••wxyz");
        assert_eq!(mask_key(""), "");
    }

    #[test]
    fn key_screen_never_shows_secret() {
        let mut s = OnboardState::new(Box::new(|_| None));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        s.on_paste("sk-ant-SUPERSECRETVALUE-9f3a");
        let out = dump(&s);
        assert!(out.contains("9f3a"));
        assert!(!out.contains("SUPERSECRET"));
        assert!(out.contains("Anthropic API key"));
    }

    #[test]
    fn welcome_and_provider_screens() {
        let mut s = OnboardState::new(Box::new(|_| None));
        assert!(dump(&s).contains("Welcome to pipishrimp"));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let out = dump(&s);
        assert!(out.contains("OpenAI") && out.contains("DeepSeek"));
    }

    #[test]
    fn env_key_not_displayed() {
        let mut s = OnboardState::new(Box::new(|k| (k == "ANTHROPIC_API_KEY").then(|| "sk-ant-ENVSECRET1234".into())));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let out = dump(&s);
        assert!(out.contains("$ANTHROPIC_API_KEY") && !out.contains("ENVSECRET"));
    }
}
