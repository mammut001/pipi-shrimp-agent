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

/// Fixed-width mask that only ever reveals the last 4 characters (and only
/// for keys longer than 8), used for keys that are already stored.
pub fn mask_tail(key: &str) -> String {
    let n = key.chars().count();
    if n <= 8 {
        return "\u{2022}".repeat(8);
    }
    let tail: String = key.chars().skip(n - 4).collect();
    format!("{}{}", "\u{2022}".repeat(8), tail)
}

fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// "  (China)" when the URL is one of the provider's presets, else empty.
fn region_tag(s: &OnboardState) -> String {
    match (s.provider, s.region_index()) {
        (Some(p), Some(i)) if p.regions.len() > 1 => format!("  ({})", p.regions[i].label),
        _ => String::new(),
    }
}

#[allow(clippy::needless_late_init)]
pub fn draw(f: &mut Frame, s: &OnboardState) {
    let area = f.area();
    let title = match s.step.numbered() {
        Some((n, name)) => format!(
            " pipishrimp setup \u{b7} step {n} of {} \u{b7} {name} ",
            Step::TOTAL
        ),
        None => " pipishrimp setup ".to_string(),
    };
    let block = Block::default().borders(Borders::ALL).title(title);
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
            lines.push(Line::from(
                "Pick an AI provider and paste an API key to get started.",
            ));
            lines.push(Line::from(
                "Your key is stored in the OS keychain (a private secrets.toml if there is none).",
            ));
            hint = "Enter: continue   Esc: skip";
        }
        Step::Provider => {
            lines.push(Line::from(format!(
                "Choose a provider  (filter: {}_)",
                if super::state::looks_like_api_key(&s.filter) {
                    "\u{2022}".repeat(s.filter.chars().count().min(24))
                } else {
                    s.filter.clone()
                }
            )));
            lines.push(Line::from(""));
            let list = s.visible_providers();
            if list.is_empty() {
                lines.push(Line::from(Span::styled("no match", dim())));
            }
            // The catalog is longer than a small terminal: show a window that follows the selection.
            let rows = (body.height as usize).saturating_sub(2);
            let (start, vis) = if list.len() <= rows {
                (0, list.len())
            } else {
                let vis = rows.saturating_sub(2).max(1);
                let start = s.selected.saturating_sub(vis - 1).min(list.len() - vis);
                (start, vis)
            };
            if start > 0 {
                lines.push(Line::from(Span::styled(
                    format!("  ... {start} more above"),
                    dim(),
                )));
            }
            for (i, p) in list.iter().enumerate().skip(start).take(vis) {
                let sel = i == s.selected;
                let st = if sel {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                let mut spans = vec![Span::styled(
                    format!("{} {}", if sel { ">" } else { " " }, p.name),
                    st,
                )];
                if !p.note.is_empty() {
                    spans.push(Span::styled(format!("  {}", p.note), dim()));
                }
                if s.configured.as_deref() == Some(p.id) {
                    spans.push(Span::styled(" \u{2713}", Style::default().fg(Color::Green)));
                }
                lines.push(Line::from(spans));
            }
            if start + vis < list.len() {
                lines.push(Line::from(Span::styled(
                    format!("  ... {} more below", list.len() - start - vis),
                    dim(),
                )));
            }
            hint = "Up/Down: select   type: filter   Enter: choose   Esc: back";
        }
        Step::ApiKey => {
            let p = s.provider.expect("provider chosen");
            lines.push(Line::from(format!("{} API key", p.name)));
            lines.push(Line::from(Span::styled(
                format!("hint: {}", p.key_hint),
                dim(),
            )));
            lines.push(Line::from(vec![
                Span::styled("endpoint: ", dim()),
                Span::raw(s.base_url.clone()),
                Span::styled(region_tag(s), dim()),
            ]));
            lines.push(Line::from(""));
            let shown = if s.key_from_env {
                format!("(from ${})", p.env_var)
            } else if s.key_from_saved {
                format!(
                    "{} (saved in keychain; Enter to use it, or type/paste a new key)",
                    mask_tail(&s.api_key)
                )
            } else {
                format!("{}_", mask_key(&s.api_key))
            };
            lines.push(Line::from(vec![Span::raw("Key: "), Span::raw(shown)]));
            hint = "paste or type the key   Enter: continue   Esc: back";
        }
        Step::BaseUrl => {
            let p = s.provider.expect("provider chosen");
            lines.push(Line::from(format!("{} endpoint", p.name)));
            if p.needs_base_url() {
                lines.push(Line::from(Span::styled(
                    "required for this provider",
                    dim(),
                )));
            } else if p.regions.len() > 1 {
                lines.push(Line::from(Span::styled(
                    "separate accounts: a key from one region is rejected by the other",
                    dim(),
                )));
            } else {
                lines.push(Line::from(Span::styled(
                    "default is fine for most users; edit to override",
                    dim(),
                )));
            }
            lines.push(Line::from(""));
            let cur = s.region_index();
            for (i, r) in p.regions.iter().enumerate() {
                let sel = cur == Some(i);
                let st = if sel {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                lines.push(Line::from(Span::styled(
                    format!(
                        "{} {:<16} {}",
                        if sel { ">" } else { " " },
                        r.label,
                        r.base_url
                    ),
                    st,
                )));
            }
            if !p.regions.is_empty() {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(format!("URL: {}_", s.base_url)));
            hint = if p.regions.len() > 1 {
                "Up/Down: region   type: edit the URL   Enter: continue   Esc: back"
            } else {
                "type: edit the URL   Enter: continue   Esc: back"
            };
        }
        Step::Model => {
            lines.push(Line::from("Model"));
            lines.push(Line::from(""));
            let opts = s.model_options();
            // Window of at most 8 rows that follows the selection, so long live lists stay readable.
            const ROWS: usize = 8;
            let cur = opts.iter().position(|m| *m == s.model).unwrap_or(0);
            let start = cur
                .saturating_sub(ROWS - 1)
                .min(opts.len().saturating_sub(ROWS));
            if start > 0 {
                lines.push(Line::from(Span::styled(
                    format!("  ... {} more above", start),
                    dim(),
                )));
            }
            for m in opts.iter().skip(start).take(ROWS) {
                let sel = *m == s.model;
                lines.push(Line::from(format!("{} {}", if sel { ">" } else { " " }, m)));
            }
            if opts.len() > start + ROWS {
                lines.push(Line::from(Span::styled(
                    format!("  ... {} more below", opts.len() - start - ROWS),
                    dim(),
                )));
            }
            if s.models_loading {
                lines.push(Line::from(Span::styled(
                    "  fetching available models...",
                    dim(),
                )));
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
                Validation::Running => (
                    "Checking...".to_string(),
                    Style::default().fg(Color::Yellow),
                ),
                Validation::Ok => (
                    "Key accepted.".to_string(),
                    Style::default().fg(Color::Green),
                ),
                Validation::Failed(e) => (
                    format!("Check failed: {e}"),
                    Style::default().fg(Color::Red),
                ),
            };
            lines.push(Line::from(Span::styled(msg, st)));
            if let Some(p) = s.provider {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    format!("{} / {} / key {}", p.name, s.model, mask_key(&s.api_key)),
                    dim(),
                )));
                lines.push(Line::from(Span::styled(
                    format!("endpoint: {}{}", s.base_url, region_tag(s)),
                    dim(),
                )));
                if p.regions.len() > 1 && matches!(s.validation, Validation::Failed(_)) {
                    lines.push(Line::from(Span::styled(
                        "Keys from the China and Global platforms are not interchangeable: Esc three times to change the endpoint.",
                        dim(),
                    )));
                }
            }
            hint = match s.validation {
                Validation::Idle => "Enter: validate   s: save without validating   Esc: back",
                Validation::Running => "please wait",
                Validation::Ok => "Enter: save   Esc: back",
                Validation::Failed(_) => "Enter: save anyway   r: retry   Esc: back",
            };
        }
        Step::Done => {
            lines.push(Line::from(Span::styled(
                "Saved.",
                Style::default().fg(Color::Green),
            )));
            if let Some(n) = &s.saved_note {
                lines.extend(n.lines().map(|l| Line::from(l.to_string())));
            }
            lines.push(Line::from(
                "Re-run any time with /provider or `pipishrimp login`.",
            ));
            hint = "Enter: start chatting";
        }
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);

    let mut foot: Vec<Line> = Vec::new();
    if let Some(e) = &s.error {
        foot.push(Line::from(Span::styled(
            e.clone(),
            Style::default().fg(Color::Red),
        )));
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
        dump_sized(s, 70, 20)
    }

    fn dump_sized(s: &OnboardState, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, s)).unwrap();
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
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)); // endpoint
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
        let mut s = OnboardState::new(Box::new(|k| {
            (k == "ANTHROPIC_API_KEY").then(|| "sk-ant-ENVSECRET1234".into())
        }));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)); // endpoint
        let out = dump(&s);
        assert!(out.contains("$ANTHROPIC_API_KEY") && !out.contains("ENVSECRET"));
    }

    #[test]
    fn provider_list_is_clean() {
        let mut s = OnboardState::new(Box::new(|_| None)).with_configured(Some("groq".into()));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let out = dump_sized(&s, 70, 34);
        assert!(
            !out.contains("(groq)") && !out.contains("(zhipu)") && !out.contains("(anthropic)"),
            "{out}"
        );
        assert!(out.contains("Zhipu GLM"));
        assert!(
            out.contains("Anthropic-compatible  custom base URL"),
            "{out}"
        );
        let groq = out.lines().find(|l| l.contains("Groq")).unwrap();
        assert!(groq.contains('\u{2713}'), "{groq}");
        assert_eq!(out.matches('\u{2713}').count(), 1);
        let first = out.lines().find(|l| l.contains("Anthropic")).unwrap();
        assert!(
            first.contains("> Anthropic"),
            "Anthropic stays first/selected: {first}"
        );
    }

    #[test]
    fn saved_key_screen_masks() {
        let mut s = OnboardState::new(Box::new(|_| None))
            .with_saved_keys(Box::new(|_| Ok(Some("sk-ant-SECRETSECRET-wxyz".into()))));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)); // endpoint
        let out = dump(&s);
        assert!(
            out.contains("wxyz") && out.contains("saved in keychain"),
            "{out}"
        );
        assert!(!out.contains("SECRET"));
    }

    #[test]
    fn model_screen_windows_long_lists() {
        let mut s = OnboardState::new(Box::new(|_| None));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)); // endpoint
        s.on_paste("k");
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)); // key
        s.set_live_models((0..40).map(|i| format!("model-{i:02}")).collect());
        s.model = "model-30".into();
        let out = dump(&s);
        assert!(
            out.contains("> model-30") && out.contains("more above") && out.contains("more below"),
            "{out}"
        );
    }

    fn enter() -> KeyEvent {
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
    }

    #[test]
    fn every_numbered_screen_says_which_step_of_five_it_is() {
        let mut s = OnboardState::new(Box::new(|_| None));
        assert!(
            !dump(&s).contains("step "),
            "the welcome screen has no number"
        );
        s.on_key(enter());
        assert!(dump(&s).contains("step 1 of 5"));
        s.on_key(enter());
        assert!(dump(&s).contains("step 2 of 5"));
        s.on_key(enter());
        assert!(dump(&s).contains("step 3 of 5"));
        s.on_paste("k");
        s.on_key(enter());
        assert!(dump(&s).contains("step 4 of 5"));
        s.on_key(enter());
        assert!(dump(&s).contains("step 5 of 5"));
    }

    #[test]
    fn the_endpoint_is_shown_before_and_next_to_the_key() {
        let mut s = OnboardState::new(Box::new(|_| None));
        assert!(s.start_at_provider("moonshot"));
        let out = dump(&s);
        assert!(
            out.contains("China") && out.contains("Global") && out.contains("api.moonshot.ai"),
            "{out}"
        );
        assert!(out.contains("> China"), "default region is selected: {out}");
        s.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        s.on_key(enter());
        let out = dump(&s);
        assert!(
            out.contains("endpoint: https://api.moonshot.ai/v1  (Global)"),
            "the key screen names the endpoint and region: {out}"
        );
    }

    #[test]
    fn a_failed_check_on_a_two_region_provider_points_at_the_endpoint() {
        let mut s = OnboardState::new(Box::new(|_| None));
        assert!(s.start_at_provider("zhipu"));
        s.on_key(enter());
        s.on_paste("id.secret");
        s.on_key(enter());
        s.on_key(enter());
        s.set_validation(Err("401".into()));
        let out = dump(&s);
        assert!(out.contains("not interchangeable"), "{out}");
        assert!(out.contains("open.bigmodel.cn"), "{out}");
    }

    #[test]
    fn a_short_terminal_scrolls_the_provider_list_with_the_selection() {
        let mut s = OnboardState::new(Box::new(|_| None));
        s.on_key(enter());
        let n = s.visible_providers().len();
        assert!(n > 12);
        let top = dump_sized(&s, 70, 14);
        assert!(
            top.contains("> Anthropic") && top.contains("more below"),
            "{top}"
        );
        assert!(!top.contains("more above"), "{top}");
        for _ in 0..n - 1 {
            s.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        let last = s.visible_providers()[n - 1].name;
        let bottom = dump_sized(&s, 70, 14);
        assert!(
            bottom.contains(&format!("> {last}")),
            "the selection stays visible: {bottom}"
        );
        assert!(
            bottom.contains("more above") && !bottom.contains("more below"),
            "{bottom}"
        );
    }

    #[test]
    fn a_failed_check_says_how_many_times_to_press_esc() {
        let mut s = OnboardState::new(Box::new(|_| None));
        assert!(s.start_at_provider("moonshot"));
        s.step = Step::Validate;
        s.set_validation(Err("401".into()));
        let mut t = Terminal::new(TestBackend::new(200, 30)).unwrap();
        t.draw(|f| draw(f, &s)).unwrap();
        let out: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(out.contains("Esc three times"), "{out}");
    }
}
