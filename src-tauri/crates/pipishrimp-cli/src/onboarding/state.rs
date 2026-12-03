//! Onboarding state machine (pure: keys in, state out).

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::config::Config;
use super::providers::{self, ProviderInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Welcome,
    Provider,
    ApiKey,
    BaseUrl,
    Model,
    Validate,
    Done,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Validation {
    Idle,
    Running,
    Ok,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    /// Esc on the welcome screen.
    Cancel,
    /// Caller should run `validate_key` and call `set_validation`.
    StartValidation,
    /// Caller should run `fetch_models` and call `set_models`.
    FetchModels,
    /// Caller should persist `outcome()`.
    Save,
    /// Done screen dismissed.
    Finished,
}

pub type EnvFn = Box<dyn Fn(&str) -> Option<String> + Send>;

pub struct Outcome {
    pub config: Config,
    pub api_key: String,
    pub provider: &'static ProviderInfo,
}

pub struct OnboardState {
    pub step: Step,
    pub filter: String,
    pub selected: usize,
    pub provider: Option<&'static ProviderInfo>,
    pub api_key: String,
    pub key_from_env: bool,
    pub base_url: String,
    pub model: String,
    /// Live model list from the provider (None until fetched or when the fetch failed).
    pub live_models: Option<Vec<String>>,
    pub models_loading: bool,
    pub models_note: Option<String>,
    pub validation: Validation,
    pub error: Option<String>,
    pub saved_note: Option<String>,
    env: EnvFn,
}

impl OnboardState {
    pub fn new(env: EnvFn) -> Self {
        Self {
            step: Step::Welcome,
            filter: String::new(),
            selected: 0,
            provider: None,
            api_key: String::new(),
            key_from_env: false,
            base_url: String::new(),
            model: String::new(),
            live_models: None,
            models_loading: false,
            models_note: None,
            validation: Validation::Idle,
            error: None,
            saved_note: None,
            env,
        }
    }

    pub fn from_process_env() -> Self {
        Self::new(Box::new(|k| std::env::var(k).ok()))
    }

    pub fn visible_providers(&self) -> Vec<&'static ProviderInfo> {
        providers::filter(&self.filter)
    }

    pub fn outcome(&self) -> Option<Outcome> {
        let provider = self.provider?;
        let default_url = provider.base_url;
        Some(Outcome {
            config: Config {
                provider: Some(provider.id.into()),
                base_url: (self.base_url != default_url).then(|| self.base_url.clone()),
                model: Some(self.model.clone()),
            },
            api_key: self.api_key.clone(),
            provider,
        })
    }

    /// Models offered in the picker: the live list when we have it, else the built-in suggestions.
    pub fn model_choices(&self) -> Vec<String> {
        match &self.live_models {
            Some(m) if !m.is_empty() => m.clone(),
            _ => self
                .provider
                .map(|p| p.models.iter().map(|m| m.to_string()).collect())
                .unwrap_or_default(),
        }
    }

    pub fn set_models(&mut self, r: Result<Vec<String>, String>) {
        self.models_loading = false;
        match r {
            Ok(list) if !list.is_empty() => {
                let static_models: Vec<&str> =
                    self.provider.map(|p| p.models.to_vec()).unwrap_or_default();
                // Replace the untouched built-in default with the newest live model.
                if self.model.is_empty() || static_models.contains(&self.model.as_str()) {
                    self.model = list[0].clone();
                }
                self.live_models = Some(list);
                self.models_note = None;
            }
            Ok(_) | Err(_) => {
                self.live_models = None;
                self.models_note = Some(
                    "Could not fetch the live model list; showing built-in suggestions.".into(),
                );
            }
        }
    }

    pub fn set_validation(&mut self, r: Result<(), String>) {
        self.validation = match r {
            Ok(()) => Validation::Ok,
            Err(e) => Validation::Failed(e),
        };
    }

    pub fn set_saved(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => {
                self.step = Step::Done;
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
    }

    pub fn on_paste(&mut self, text: &str) {
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        match self.step {
            Step::ApiKey => {
                if self.key_from_env {
                    self.api_key.clear();
                    self.key_from_env = false;
                }
                self.api_key.push_str(clean.trim());
            }
            Step::BaseUrl => self.base_url.push_str(clean.trim()),
            Step::Model => self.model.push_str(clean.trim()),
            Step::Provider => {
                self.filter.push_str(&clean);
                self.selected = 0;
            }
            _ => {}
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        self.error = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match self.step {
            Step::Welcome => match key.code {
                KeyCode::Enter => {
                    self.step = Step::Provider;
                    Action::None
                }
                KeyCode::Esc => Action::Cancel,
                _ => Action::None,
            },
            Step::Provider => self.provider_key(key),
            Step::ApiKey => {
                match key.code {
                    KeyCode::Esc => self.step = Step::Provider,
                    KeyCode::Enter => {
                        if self.api_key.trim().is_empty() {
                            self.error = Some("API key must not be empty".into());
                        } else {
                            self.step = Step::BaseUrl;
                        }
                    }
                    KeyCode::Backspace => {
                        if self.key_from_env {
                            self.api_key.clear();
                            self.key_from_env = false;
                        } else {
                            self.api_key.pop();
                        }
                    }
                    KeyCode::Char(c) if !ctrl => {
                        if self.key_from_env {
                            self.api_key.clear();
                            self.key_from_env = false;
                        }
                        self.api_key.push(c);
                    }
                    _ => {}
                }
                Action::None
            }
            Step::BaseUrl => {
                let mut action = Action::None;
                match key.code {
                    KeyCode::Esc => self.step = Step::ApiKey,
                    KeyCode::Enter => {
                        let u = self.base_url.trim().to_string();
                        if !(u.starts_with("https://") || u.starts_with("http://")) {
                            self.error = Some("Base URL must start with https:// (or http://)".into());
                        } else {
                            self.base_url = u.trim_end_matches('/').to_string();
                            self.step = Step::Model;
                            self.live_models = None;
                            self.models_note = None;
                            self.models_loading = true;
                            action = Action::FetchModels;
                        }
                    }
                    KeyCode::Backspace => {
                        self.base_url.pop();
                    }
                    KeyCode::Char(c) if !ctrl => self.base_url.push(c),
                    _ => {}
                }
                action
            }
            Step::Model => {
                let models = self.model_choices();
                match key.code {
                    KeyCode::Esc => self.step = Step::BaseUrl,
                    KeyCode::Enter => {
                        if self.model.trim().is_empty() {
                            self.error = Some("Model must not be empty".into());
                        } else {
                            self.model = self.model.trim().to_string();
                            self.validation = Validation::Idle;
                            self.step = Step::Validate;
                        }
                    }
                    KeyCode::Up | KeyCode::Down if !models.is_empty() => {
                        let cur = models.iter().position(|m| *m == self.model);
                        let n = models.len();
                        let next = match (key.code, cur) {
                            (KeyCode::Down, Some(i)) => (i + 1) % n,
                            (KeyCode::Up, Some(i)) => (i + n - 1) % n,
                            (KeyCode::Down, None) => 0,
                            _ => n - 1,
                        };
                        self.model = models[next].clone();
                    }
                    KeyCode::Backspace => {
                        self.model.pop();
                    }
                    KeyCode::Char(c) if !ctrl => self.model.push(c),
                    _ => {}
                }
                Action::None
            }
            Step::Validate => match (key.code, &self.validation) {
                (KeyCode::Esc, Validation::Running) => Action::None,
                (KeyCode::Esc, _) => {
                    self.step = Step::Model;
                    Action::None
                }
                (_, Validation::Running) => Action::None,
                (KeyCode::Char('s'), _) => Action::Save,
                (KeyCode::Char('r'), Validation::Failed(_))
                | (KeyCode::Enter | KeyCode::Char('v'), Validation::Idle) => {
                    self.validation = Validation::Running;
                    Action::StartValidation
                }
                (KeyCode::Enter, Validation::Ok | Validation::Failed(_)) => Action::Save,
                _ => Action::None,
            },
            Step::Done => match key.code {
                KeyCode::Enter | KeyCode::Esc => Action::Finished,
                _ => Action::None,
            },
        }
    }

    fn provider_key(&mut self, key: KeyEvent) -> Action {
        let list = self.visible_providers();
        match key.code {
            KeyCode::Esc => self.step = Step::Welcome,
            KeyCode::Up => {
                if !list.is_empty() {
                    self.selected = (self.selected + list.len() - 1) % list.len();
                }
            }
            KeyCode::Down => {
                if !list.is_empty() {
                    self.selected = (self.selected + 1) % list.len();
                }
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.selected = 0;
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.filter.push(c);
                self.selected = 0;
            }
            KeyCode::Enter => {
                if let Some(p) = list.get(self.selected).copied() {
                    self.choose_provider(p);
                }
            }
            _ => {}
        }
        Action::None
    }

    fn choose_provider(&mut self, p: &'static ProviderInfo) {
        let changed = self.provider.map(|q| q.id) != Some(p.id);
        self.provider = Some(p);
        if changed {
            self.base_url = p.base_url.to_string();
            self.model = p.models.first().map(|m| m.to_string()).unwrap_or_default();
            self.api_key.clear();
            self.key_from_env = false;
            if let Some(k) = (self.env)(p.env_var).filter(|k| !k.is_empty()) {
                self.api_key = k;
                self.key_from_env = true;
            }
        }
        self.step = Step::ApiKey;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }
    fn type_str(s: &mut OnboardState, t: &str) {
        for c in t.chars() {
            s.on_key(k(KeyCode::Char(c)));
        }
    }
    fn state() -> OnboardState {
        OnboardState::new(Box::new(|_| None))
    }

    #[test]
    fn happy_path() {
        let mut s = state();
        assert_eq!(s.step, Step::Welcome);
        s.on_key(k(KeyCode::Enter));
        type_str(&mut s, "deep");
        assert_eq!(s.visible_providers().len(), 1);
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::ApiKey);
        s.on_key(k(KeyCode::Enter));
        assert!(s.error.is_some(), "empty key rejected");
        s.on_paste("sk-secret-1234\n");
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::BaseUrl);
        assert_eq!(s.base_url, "https://api.deepseek.com/v1");
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::Model);
        s.on_key(k(KeyCode::Down));
        assert_eq!(s.model, "deepseek-reasoner");
        assert_eq!(s.on_key(k(KeyCode::Enter)), Action::None);
        assert_eq!(s.step, Step::Validate);
        assert_eq!(s.on_key(k(KeyCode::Enter)), Action::StartValidation);
        assert_eq!(s.on_key(k(KeyCode::Enter)), Action::None, "ignored while running");
        s.set_validation(Err("network error".into()));
        assert_eq!(s.on_key(k(KeyCode::Char('r'))), Action::StartValidation);
        s.set_validation(Err("network error".into()));
        assert_eq!(s.on_key(k(KeyCode::Enter)), Action::Save, "save anyway");
        let o = s.outcome().unwrap();
        assert_eq!(o.config.provider.as_deref(), Some("deepseek"));
        assert_eq!(o.config.base_url, None, "default url not persisted");
        assert_eq!(o.config.model.as_deref(), Some("deepseek-reasoner"));
        assert_eq!(o.api_key, "sk-secret-1234");
        s.set_saved(Ok(()));
        assert_eq!(s.on_key(k(KeyCode::Enter)), Action::Finished);
    }

    #[test]
    fn skip_validation_and_esc_back() {
        let mut s = state();
        s.on_key(k(KeyCode::Enter));
        s.on_key(k(KeyCode::Enter)); // first provider (anthropic)
        s.on_paste("k");
        s.on_key(k(KeyCode::Enter));
        s.on_key(k(KeyCode::Enter));
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::Validate);
        assert_eq!(s.on_key(k(KeyCode::Char('s'))), Action::Save);
        s.on_key(k(KeyCode::Esc));
        assert_eq!(s.step, Step::Model);
        s.on_key(k(KeyCode::Esc));
        assert_eq!(s.step, Step::BaseUrl);
        s.on_key(k(KeyCode::Esc));
        assert_eq!(s.step, Step::ApiKey);
        s.on_key(k(KeyCode::Esc));
        assert_eq!(s.step, Step::Provider);
        s.on_key(k(KeyCode::Esc));
        assert_eq!(s.step, Step::Welcome);
        assert_eq!(s.on_key(k(KeyCode::Esc)), Action::Cancel);
    }

    #[test]
    fn env_prefill_and_replace_on_type() {
        let mut s = OnboardState::new(Box::new(|k| {
            (k == "ANTHROPIC_API_KEY").then(|| "sk-ant-env".to_string())
        }));
        s.on_key(k(KeyCode::Enter));
        s.on_key(k(KeyCode::Enter));
        assert!(s.key_from_env);
        assert_eq!(s.api_key, "sk-ant-env");
        s.on_key(k(KeyCode::Char('x')));
        assert_eq!(s.api_key, "x");
        assert!(!s.key_from_env);
    }

    #[test]
    fn compat_needs_valid_base_url_and_custom_model() {
        let mut s = state();
        s.on_key(k(KeyCode::Enter));
        type_str(&mut s, "openai-compat");
        s.on_key(k(KeyCode::Enter));
        s.on_paste("key");
        s.on_key(k(KeyCode::Enter));
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::BaseUrl, "empty url rejected");
        assert!(s.error.is_some());
        s.on_paste("https://llm.example.com/v1/");
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::Model);
        type_str(&mut s, "my-model");
        s.on_key(k(KeyCode::Enter));
        let o = s.outcome().unwrap();
        assert_eq!(o.config.base_url.as_deref(), Some("https://llm.example.com/v1"));
        assert_eq!(o.config.model.as_deref(), Some("my-model"));
    }
}
