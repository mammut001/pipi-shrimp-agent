//! Bare `/orchestrate`: turns the mode on and walks the user through the worker and main model
//! pickers (the `/orchestrate worker|main ` argument menu, opened by prefilling the input).
//! The chain state is `ChatState::orch_setup`; Esc, Ctrl-C, `/new`, editing the input away or an
//! error clears it. Everything here is synchronous and never touches the API key.

use super::state::{Action, ChatState, Command};
use crate::orchestrator;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrchSetup {
    Worker,
    Main,
}

impl OrchSetup {
    pub fn prefix(self) -> &'static str {
        match self {
            OrchSetup::Worker => "/orchestrate worker ",
            OrchSetup::Main => "/orchestrate main ",
        }
    }
}

impl ChatState {
    /// Refresh the `(current)` / `(suggested)` marks of the role pickers from the saved config.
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
            "orchestrator mode {}\n{}\n  change: /orchestrate main, /orchestrate worker (opens your model list)",
            if self.agents.enabled() { "on" } else { "off" },
            orchestrator::choices_text(&orchestrator::saved(), self.model.as_deref())
        )
    }

    /// Put `step`'s picker in the input (the popup opens with it) and say what to do.
    pub fn orch_open_picker(&mut self, step: OrchSetup) {
        self.orch_refresh_marks();
        self.orch_setup = Some(step);
        self.input.set(step.prefix());
        let list = if self.model_source.is_some() {
            "your key's models load in the background"
        } else {
            "no key to list models with: built-in suggestions, or type any id"
        };
        let line = match step {
            OrchSetup::Worker => {
                format!("worker (sub-agent) model: pick one, Enter applies, Esc skips ({list})")
            }
            OrchSetup::Main => format!(
                "main agent: pick a model, Esc keeps {} ({list})",
                self.model.as_deref().unwrap_or("the session model")
            ),
        };
        self.notice(line);
    }

    /// The bare-command entry point once the mode is on: open the first picker that is still
    /// needed, or (everything chosen) show the status and the small chooser.
    pub fn orch_start_setup(&mut self) {
        let s = orchestrator::saved();
        if !s.worker_chosen() {
            self.orch_open_picker(OrchSetup::Worker);
        } else if s.orchestrator_model.is_none() {
            self.orch_open_picker(OrchSetup::Main);
        } else {
            self.orch_setup = None;
            let t = self.orch_status_text();
            self.notice(t);
            self.input.set("/orchestrate ");
        }
    }

    /// End of the chain: close the popup and print the summary.
    fn orch_finish(&mut self) {
        self.orch_setup = None;
        self.input.clear();
        let t = self.orch_status_text();
        self.notice(t);
    }

    fn orch_after_worker(&mut self) {
        if orchestrator::saved().orchestrator_model.is_none() {
            self.orch_open_picker(OrchSetup::Main);
        } else {
            self.orch_finish();
        }
    }

    /// A model was applied from the picker: go on to the next step of the chain.
    pub fn orch_after_choice(&mut self, applied_worker: bool) {
        match (self.orch_setup, applied_worker) {
            (Some(OrchSetup::Worker), true) => self.orch_after_worker(),
            (Some(OrchSetup::Main), false) => self.orch_finish(),
            _ => self.orch_setup = None,
        }
    }

    /// Esc in a chain picker: keep the fallback, say so, go on.
    pub fn orch_skip(&mut self) {
        match self.orch_setup {
            Some(OrchSetup::Worker) => {
                let s = orchestrator::saved();
                let m = s
                    .default_worker_model
                    .as_deref()
                    .unwrap_or("the main model");
                self.notice(format!(
                    "worker model skipped: workers will use {m}; choose later with /orchestrate worker"
                ));
                self.orch_after_worker();
            }
            Some(OrchSetup::Main) => {
                let m = self
                    .model
                    .clone()
                    .unwrap_or_else(|| "the session model".into());
                self.notice(format!(
                    "main agent keeps {m}; choose later with /orchestrate main"
                ));
                self.orch_finish();
            }
            None => {}
        }
    }

    /// Is the chain's popup the thing on screen (Esc then means "skip")?
    pub fn orch_picker_open(&self) -> bool {
        self.orch_setup
            .is_some_and(|s| self.input.text().starts_with(s.prefix()))
    }

    /// After every key: the chain only survives while its picker text is in the input (or the
    /// picked model is being applied); anything else (other command, edit, Ctrl-C) ends it.
    pub fn orch_validate(&mut self, a: &Action) {
        let Some(step) = self.orch_setup else { return };
        let applying = matches!(a, Action::Command(Command::OrchestrateModel { .. }));
        let typing = self.input.text().starts_with(step.prefix())
            && !matches!(a, Action::Cancel | Action::Quit);
        if !(applying || typing) {
            self.orch_setup = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onboarding::config;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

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
    fn names(s: &ChatState) -> Vec<String> {
        s.menu_view()
            .map(|v| v.menu.items.iter().map(|i| i.label.clone()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn fresh_config_opens_the_worker_picker_with_live_models_then_main() {
        let _d = temp_cfg();
        let mut s = ChatState {
            model: Some("sess".into()),
            model_source: Some(super::super::menu::ModelSource {
                style: crate::onboarding::providers::Style::Anthropic,
                base_url: "http://x".into(),
                api_key: "k".into(),
            }),
            ..Default::default()
        };
        s.orch_start_setup();
        assert_eq!(s.orch_setup, Some(OrchSetup::Worker));
        assert_eq!(s.input.text(), "/orchestrate worker ");
        assert!(s.menu_view().is_some(), "popup open without a keypress");
        s.sync_menu();
        assert!(s.take_models_request().is_some());
        s.arg_data.worker_suggested = Some("claude-haiku-9".into());
        s.set_models(Ok(vec!["claude-opus-9".into(), "claude-haiku-9".into()]));
        let v = s.menu_view().unwrap();
        assert_eq!(names(&s), ["claude-haiku-9", "claude-opus-9"]);
        assert!(v.menu.items[0].desc.contains("(suggested)"));
        // Enter applies the highlighted entry as a worker choice...
        let a = s.on_key(key(KeyCode::Enter));
        let Action::Command(Command::OrchestrateModel {
            worker: true,
            model: Some(m),
        }) = a
        else {
            panic!("{a:?}")
        };
        assert_eq!(m, "claude-haiku-9");
        assert_eq!(
            s.orch_setup,
            Some(OrchSetup::Worker),
            "kept while it is applied"
        );
        let mut o = orchestrator::saved();
        orchestrator::choose_model(&mut o, true, &m).unwrap();
        assert!(config::save_orchestrator(o));
        // ... and the chain goes straight to the main picker, marked with the session model.
        s.orch_after_choice(true);
        assert_eq!(s.orch_setup, Some(OrchSetup::Main));
        assert_eq!(s.input.text(), "/orchestrate main ");
        assert_eq!(names(&s)[0], "sess");
        assert!(s.menu_view().unwrap().menu.items[0]
            .desc
            .contains("(current)"));
        // Esc keeps the session model, ends the chain and prints the summary.
        s.on_key(key(KeyCode::Esc));
        assert_eq!(s.orch_setup, None);
        assert!(s.input.text().is_empty());
        let t = format!("{:?}", s.blocks);
        assert!(
            t.contains("keeps sess") && t.contains("claude-haiku-9 (your choice)"),
            "{t}"
        );
    }

    #[test]
    fn esc_at_each_step_keeps_the_fallbacks() {
        let _d = temp_cfg();
        let mut s = ChatState::default();
        s.orch_start_setup();
        s.on_key(key(KeyCode::Esc)); // skip the worker model
        let t = format!("{:?}", s.blocks);
        assert!(
            t.contains("worker model skipped") && t.contains("/orchestrate worker"),
            "{t}"
        );
        assert_eq!(s.orch_setup, Some(OrchSetup::Main));
        assert_eq!(s.input.text(), "/orchestrate main ");
        s.on_key(key(KeyCode::Esc)); // keep the session model
        assert_eq!(s.orch_setup, None);
        assert!(s.input.text().is_empty());
        assert!(orchestrator::saved().default_worker_model.is_none());
        assert!(orchestrator::saved().orchestrator_model.is_none());
    }

    #[test]
    fn everything_chosen_shows_status_and_the_small_chooser() {
        let _d = temp_cfg();
        let mut o = orchestrator::saved();
        orchestrator::choose_model(&mut o, true, "w").unwrap();
        orchestrator::choose_model(&mut o, false, "m").unwrap();
        assert!(config::save_orchestrator(o));
        let mut s = ChatState::default();
        s.orch_start_setup();
        assert_eq!(s.orch_setup, None);
        assert_eq!(s.input.text(), "/orchestrate ");
        assert_eq!(names(&s), ["worker", "main", "off", "status", "on"]);
        assert!(format!("{:?}", s.blocks).contains("w (your choice)"));
        // Enter on an entry runs it immediately.
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            Action::Command(Command::OrchestrateModel {
                worker: true,
                model: None
            })
        );
    }

    #[test]
    fn the_chain_is_cleared_by_ctrl_c_other_commands_and_edits() {
        let _d = temp_cfg();
        let mut s = ChatState::default();
        s.orch_start_setup();
        s.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(s.orch_setup, None);
        s.orch_start_setup();
        for _ in 0..s.input.text().chars().count() {
            s.on_key(key(KeyCode::Backspace));
        }
        assert_eq!(s.orch_setup, None, "editing the picker away ends it");
        s.orch_start_setup();
        s.input.set("/new");
        s.on_key(key(KeyCode::Enter));
        assert_eq!(s.orch_setup, None);
        s.orch_start_setup();
        s.reset_session("s2".into());
        assert_eq!(s.orch_setup, None);
        // Typing a model prefix keeps it.
        s.orch_start_setup();
        s.on_key(key(KeyCode::Char('m')));
        assert_eq!(s.orch_setup, Some(OrchSetup::Worker));
    }
}
