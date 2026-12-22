//! Onboarding state machine (pure: keys in, state out).

use std::sync::{Arc, Mutex, OnceLock};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::config::Config;
use super::providers::{self, ProviderInfo};
use super::resolve::{pick_key, KeySource};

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

impl Step {
    /// Number of the numbered setup steps (Provider, Endpoint, API key, Model, Check).
    pub const TOTAL: usize = 5;

    /// (position, title) of the numbered steps; the welcome and done screens have none.
    pub fn numbered(self) -> Option<(usize, &'static str)> {
        match self {
            Step::Provider => Some((1, "provider")),
            Step::BaseUrl => Some((2, "endpoint")),
            Step::ApiKey => Some((3, "API key")),
            Step::Model => Some((4, "model")),
            Step::Validate => Some((5, "check")),
            Step::Welcome | Step::Done => None,
        }
    }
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
    /// Caller should persist `outcome()`.
    Save,
    /// Done screen dismissed.
    Finished,
}

pub type EnvFn = Box<dyn Fn(&str) -> Option<String> + Send>;
/// Looks up an already-saved API key by provider id (OS keychain in production).
/// `Err` = the store could not be read (not the same as "no key").
pub type SavedKeyFn = Box<dyn Fn(&str) -> Result<Option<String>, String> + Send>;

pub struct Outcome {
    pub config: Config,
    pub api_key: String,
    pub provider: &'static ProviderInfo,
    /// The key is the one already in the secret store; no need to write it again.
    pub key_unchanged: bool,
}

/// URL schemes are case-insensitive.
pub fn has_http_scheme(url: &str) -> bool {
    let b = url.as_bytes();
    ["http://", "https://"]
        .iter()
        .any(|p| b.len() >= p.len() && b[..p.len()].eq_ignore_ascii_case(p.as_bytes()))
}

fn key_chars(s: &str) -> usize {
    s.chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .count()
}

/// True when `text` has the shape of an API key. Used to keep a key that was pasted on the
/// wrong screen out of config.toml and off the screen.
pub fn looks_like_api_key(text: &str) -> bool {
    let t = text.trim();
    if has_http_scheme(t) {
        // Hosts and path segments may well start with `sk-` (a LiteLLM proxy, say): in a URL
        // only an unmistakable key counts, or a key glued onto a provider's prefilled endpoint.
        let known = ["sk-ant-api", "sk-proj-"].iter().any(|p| {
            t.match_indices(p)
                .any(|(i, _)| key_chars(&t[i + p.len()..]) >= 20)
        });
        return known
            || providers::PROVIDERS.iter().any(|p| {
                std::iter::once(p.base_url)
                    .chain(p.regions.iter().map(|r| r.base_url))
                    .any(|base| key_glued_to(t, base))
            });
    }
    if ["sk-", "gsk_", "xai-", "AIza"]
        .iter()
        .any(|p| t.starts_with(p) && t.len() >= 12)
    {
        return true;
    }
    t.match_indices("sk-").any(|(i, _)| {
        !t[..i].ends_with(|c: char| c.is_ascii_alphabetic()) && key_chars(&t[i + 3..]) >= 12
    })
}

/// `text` is the endpoint `base` with a key typed or pasted after it ("/v1sk-...").
fn key_glued_to(text: &str, base: &str) -> bool {
    let base = base.trim_end_matches('/');
    if base.is_empty() {
        return false;
    }
    text.strip_prefix(base).is_some_and(|rest| {
        let rest = rest.trim_start_matches('/');
        !has_http_scheme(rest) && looks_like_api_key(rest)
    })
}

/// Result slot shared with the background model fetch.
type ModelSlot = Arc<Mutex<Option<Result<Vec<String>, String>>>>;

/// Provider to jump to on the next `OnboardState::from_process_env()`
/// (`pipishrimp login --provider <id>`).
static START_PROVIDER: OnceLock<String> = OnceLock::new();

pub fn set_start_provider(id: &str) {
    let _ = START_PROVIDER.set(id.to_string());
}

pub struct OnboardState {
    pub step: Step,
    pub filter: String,
    pub selected: usize,
    pub provider: Option<&'static ProviderInfo>,
    pub api_key: String,
    pub key_from_env: bool,
    /// A key for the chosen provider is already stored (never exposed in full).
    pub saved_key: Option<String>,
    /// `api_key` currently holds the stored key.
    pub key_from_saved: bool,
    /// Provider id currently in config.toml (marked with a check).
    pub configured: Option<String>,
    /// Base URL saved in config.toml for `configured` (kept when the same provider is chosen again).
    configured_base_url: Option<String>,
    /// Default model saved in config.toml for `configured` (likewise kept).
    configured_model: Option<String>,
    pub base_url: String,
    pub model: String,
    /// `model` is the prefilled or list-picked value, not edited: a paste replaces it.
    model_prefilled: bool,
    pub validation: Validation,
    pub error: Option<String>,
    pub saved_note: Option<String>,
    /// Set while/after the live `/models` request for the chosen provider.
    pub models_loading: bool,
    models_slot: ModelSlot,
    live_models: Option<Vec<String>>,
    fetch_sig: Option<(String, String)>,
    env: EnvFn,
    saved: SavedKeyFn,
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
            saved_key: None,
            key_from_saved: false,
            configured: None,
            configured_base_url: None,
            configured_model: None,
            base_url: String::new(),
            model: String::new(),
            model_prefilled: false,
            validation: Validation::Idle,
            error: None,
            saved_note: None,
            models_loading: false,
            models_slot: Arc::default(),
            live_models: None,
            fetch_sig: None,
            env,
            saved: Box::new(|_| Ok(None)),
        }
    }

    pub fn with_saved_keys(mut self, f: SavedKeyFn) -> Self {
        self.saved = f;
        self
    }

    pub fn with_configured(mut self, id: Option<String>) -> Self {
        self.configured = id;
        self
    }

    pub fn with_configured_base_url(mut self, url: Option<String>) -> Self {
        self.configured_base_url = url;
        self
    }

    pub fn with_configured_model(mut self, model: Option<String>) -> Self {
        self.configured_model = model;
        self
    }

    /// Skip welcome/provider screens and land on the key step for `id`.
    pub fn start_at_provider(&mut self, id: &str) -> bool {
        match providers::find(id) {
            Some(p) => {
                self.choose_provider(p);
                true
            }
            None => false,
        }
    }

    /// Production wiring: env vars, the OS keychain (read only, looked up
    /// lazily per chosen provider) and the saved config.
    pub fn from_process_env() -> Self {
        let saved = super::config::load().ok().flatten();
        let mut s = Self::new(Box::new(|k| std::env::var(k).ok()))
            .with_saved_keys(Box::new(|id| {
                match super::secrets::default_store().get(&super::secrets::account_for(id)) {
                    Err(e) if super::secrets::is_no_keychain(&e) => Ok(None),
                    k => k
                        .map(|k| k.filter(|k| !k.is_empty()))
                        .map_err(|e| e.to_string()),
                }
            }))
            .with_configured(saved.as_ref().and_then(|c| c.provider.clone()))
            .with_configured_base_url(saved.as_ref().and_then(|c| c.base_url.clone()))
            .with_configured_model(saved.and_then(|c| c.model));
        if let Some(id) = START_PROVIDER.get() {
            s.start_at_provider(id);
        }
        s
    }

    pub fn visible_providers(&self) -> Vec<&'static ProviderInfo> {
        providers::filter(&self.filter)
    }

    /// Pull in a finished background `/models` request, if any.
    pub fn poll_models(&mut self) {
        let done = self.models_slot.lock().ok().and_then(|mut g| g.take());
        if let Some(r) = done {
            self.models_loading = false;
            if let Ok(list) = r {
                self.set_live_models(list);
            }
        }
    }

    /// Install a live model list directly (also used by the background fetch).
    pub fn set_live_models(&mut self, list: Vec<String>) {
        self.models_loading = false;
        let mut list = list;
        list.sort();
        list.dedup();
        self.live_models = (!list.is_empty()).then_some(list);
    }

    /// Stable list for the model screen: the live (sorted) list when the fetch
    /// succeeded, else the built-in catalog. A model the user already picked
    /// is always kept, at the front, so the list never loses the selection.
    pub fn model_options(&self) -> Vec<String> {
        let base: Vec<String> = match &self.live_models {
            Some(l) => l.clone(),
            None => self
                .provider
                .map(|p| p.models.iter().map(|m| m.to_string()).collect())
                .unwrap_or_default(),
        };
        let mut out = base;
        if self.live_models.is_some() && !self.model.is_empty() && !out.contains(&self.model) {
            out.insert(0, self.model.clone());
        }
        out
    }

    fn start_model_fetch(&mut self) {
        let Some(p) = self.provider else { return };
        if self.api_key.trim().is_empty() || self.base_url.is_empty() {
            return;
        }
        let sig = (self.base_url.clone(), self.api_key.clone());
        if self.fetch_sig.as_ref() == Some(&sig) {
            return; // same endpoint + key: keep the list (and selection) as is
        }
        self.fetch_sig = Some(sig);
        self.live_models = None;
        self.models_loading = false;
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        self.models_loading = true;
        let slot: ModelSlot = Arc::default();
        self.models_slot = slot.clone();
        let (style, url, key) = (p.style, self.base_url.clone(), self.api_key.clone());
        handle.spawn(async move {
            let r = super::models::fetch_models(style, &url, &key).await;
            if let Ok(mut g) = slot.lock() {
                *g = Some(r);
            }
        });
    }

    pub fn outcome(&self) -> Option<Outcome> {
        let provider = self.provider?;
        let default_url = provider.base_url;
        Some(Outcome {
            config: Config {
                provider: Some(provider.id.into()),
                base_url: (self.base_url != default_url).then(|| self.base_url.clone()),
                model: Some(self.model.clone()),
                effort: None,
                mouse: false,
                orchestrator: None,
                plugins: None,
            },
            api_key: self.api_key.clone(),
            provider,
            // A key that only comes from the variable stays there: the user may be using it
            // so that no key is stored.
            key_unchanged: self.key_from_env
                || (self.key_from_saved
                    && self.saved_key.as_deref() == Some(self.api_key.as_str())),
        })
    }

    /// For the Done screen: the key came from a variable and was not saved.
    pub fn env_key_note(&self) -> Option<String> {
        let p = self.provider.filter(|_| self.key_from_env)?;
        Some(format!(
            "The key stays in ${} and was not saved.\nA desktop app started from Finder or the Dock may not see it and needs a saved key.",
            p.env_var
        ))
    }

    /// For the Done screen: the typed key will lose to an exported variable.
    pub fn env_override_note(&self) -> Option<String> {
        let p = self.provider.filter(|p| !p.needs_base_url())?;
        let env = (self.env)(p.env_var).filter(|k| !k.is_empty())?;
        (env != self.api_key).then(|| {
            format!(
                "${} is set: it is used instead of this key while it is set",
                p.env_var
            )
        })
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
        if matches!(self.step, Step::Provider | Step::BaseUrl) && looks_like_api_key(&clean) {
            self.error = Some(if self.step == Step::Provider {
                "that looks like an API key; pick the provider first, the key comes later".into()
            } else {
                "that looks like an API key; press Enter to keep this endpoint, then paste the key"
                    .into()
            });
            return;
        }
        match self.step {
            Step::ApiKey => {
                self.replace_prefilled_key();
                self.api_key.push_str(clean.trim());
            }
            Step::BaseUrl => {
                // A whole URL takes the place of what is there; a fragment is added to it.
                if has_http_scheme(clean.trim()) {
                    self.base_url.clear();
                }
                self.base_url.push_str(clean.trim());
            }
            Step::Model if !clean.trim().is_empty() => {
                if std::mem::take(&mut self.model_prefilled) {
                    self.model.clear();
                }
                self.model.push_str(clean.trim());
            }
            Step::Provider => {
                self.filter.push_str(&clean);
                self.selected = 0;
            }
            _ => {}
        }
    }

    /// Typing over a prefilled (env / saved) key replaces it.
    fn replace_prefilled_key(&mut self) {
        if self.key_from_env || self.key_from_saved {
            self.api_key.clear();
            self.key_from_env = false;
            self.key_from_saved = false;
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        self.poll_models();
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
                    KeyCode::Esc => self.step = Step::BaseUrl,
                    KeyCode::Enter => {
                        if self.api_key.trim().is_empty() {
                            self.error = Some("API key must not be empty".into());
                        } else {
                            self.step = Step::Model;
                            self.start_model_fetch();
                        }
                    }
                    KeyCode::Backspace => {
                        if self.key_from_env || self.key_from_saved {
                            self.replace_prefilled_key();
                        } else {
                            self.api_key.pop();
                        }
                    }
                    KeyCode::Char(c) if !ctrl => {
                        self.replace_prefilled_key();
                        self.api_key.push(c);
                    }
                    _ => {}
                }
                Action::None
            }
            Step::BaseUrl => {
                match key.code {
                    KeyCode::Esc => self.step = Step::Provider,
                    KeyCode::Enter => {
                        let u = self.base_url.trim().to_string();
                        let glued = self
                            .configured_base_url
                            .as_deref()
                            .is_some_and(|b| key_glued_to(&u, b));
                        // A second URL typed or pasted straight after a prefilled one (a
                        // terminal without bracketed paste). A pass-through proxy path such as
                        // `https://proxy/https://...` has a slash in between.
                        let second = self.provider.and_then(|p| {
                            std::iter::once(p.base_url)
                                .chain(p.regions.iter().map(|r| r.base_url))
                                .chain(self.configured_base_url.as_deref())
                                .filter(|b| !b.is_empty() && !b.ends_with('/'))
                                .find_map(|b| u.strip_prefix(b).filter(|r| has_http_scheme(r)))
                        });
                        if looks_like_api_key(&u) || glued {
                            self.base_url = self
                                .provider
                                .map(|p| p.base_url.to_string())
                                .unwrap_or_default();
                            self.error = Some(
                                "that looked like an API key and was removed; the key goes in the next step"
                                    .into(),
                            );
                        } else if let Some(second) = second {
                            self.base_url = second.to_string();
                            self.error = Some(
                                "two URLs were joined; kept the second: press Enter to use it"
                                    .into(),
                            );
                        } else if !has_http_scheme(&u) {
                            self.error =
                                Some("Base URL must start with https:// (or http://)".into());
                        } else {
                            self.base_url = u.trim_end_matches('/').to_string();
                            self.step = Step::ApiKey;
                        }
                    }
                    KeyCode::Up | KeyCode::Down => self.cycle_region(key.code == KeyCode::Down),
                    KeyCode::Backspace => {
                        self.base_url.pop();
                    }
                    KeyCode::Char(c) if !ctrl => self.base_url.push(c),
                    _ => {}
                }
                Action::None
            }
            Step::Model => {
                let models = self.model_options();
                match key.code {
                    KeyCode::Esc => self.step = Step::ApiKey,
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
                        self.model_prefilled = true;
                    }
                    KeyCode::Backspace => {
                        self.model.pop();
                        self.model_prefilled = false;
                    }
                    KeyCode::Char(c) if !ctrl => {
                        self.model.push(c);
                        self.model_prefilled = false;
                    }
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

    /// Index of the preset endpoint the URL currently equals (None: custom text).
    pub fn region_index(&self) -> Option<usize> {
        let p = self.provider?;
        let url = self.base_url.trim().trim_end_matches('/');
        p.regions.iter().position(|r| r.base_url == url)
    }

    /// Up/Down on the endpoint screen walks the provider's presets.
    fn cycle_region(&mut self, forward: bool) {
        let Some(p) = self.provider else { return };
        let n = p.regions.len();
        if n == 0 {
            return;
        }
        let next = match (self.region_index(), forward) {
            (Some(i), true) => (i + 1) % n,
            (Some(i), false) => (i + n - 1) % n,
            (None, true) => 0,
            (None, false) => n - 1,
        };
        self.base_url = p.regions[next].base_url.to_string();
    }

    fn choose_provider(&mut self, p: &'static ProviderInfo) {
        let changed = self.provider.map(|q| q.id) != Some(p.id);
        self.provider = Some(p);
        if changed {
            // Choosing the provider that is already configured keeps its saved endpoint.
            self.base_url = match (&self.configured, &self.configured_base_url) {
                (Some(id), Some(url)) if id == p.id => url.clone(),
                _ => p.base_url.to_string(),
            };
            self.model = match (&self.configured, &self.configured_model) {
                (Some(id), Some(model)) if id == p.id && !model.is_empty() => model.clone(),
                _ => p.models.first().map(|m| m.to_string()).unwrap_or_default(),
            };
            self.model_prefilled = true;
            self.api_key.clear();
            self.key_from_env = false;
            self.key_from_saved = false;
            self.live_models = None;
            self.fetch_sig = None;
            self.models_loading = false;
            let saved = (self.saved)(p.id);
            self.saved_key = saved.clone().ok().flatten();
            match pick_key(p, (self.env)(p.env_var), || saved) {
                Ok(Some((k, source))) => {
                    self.api_key = k;
                    self.key_from_env = source == KeySource::Env;
                    self.key_from_saved = source == KeySource::Store;
                }
                Ok(None) => {}
                // Short: the footer does not wrap.
                Err(_) => {
                    self.error =
                        Some("could not read the saved key; allow access or type a key".into())
                }
            }
        }
        self.step = Step::BaseUrl;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onboarding::secrets::SecretStore;

    #[test]
    fn an_endpoint_with_an_sk_segment_is_not_a_key() {
        for url in [
            "https://sk-litellm-proxy.example.internal/v1",
            "https://gateway.example.com/sk-team-production/v1",
            "HTTP://sk-ant-gateway-production.internal:4000/v1",
        ] {
            assert!(!looks_like_api_key(url), "{url}");
        }
        assert!(looks_like_api_key(
            "https://my.proxy/v1sk-ant-api03-fake0123456789abcdefghij"
        ));
        let mut s = OnboardState::new(Box::new(|_| None));
        assert!(s.start_at_provider("openai-compatible"));
        s.step = Step::BaseUrl;
        s.base_url = "https://sk-litellm-proxy.example.internal/v1".into();
        s.on_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(s.step, Step::ApiKey);
        assert_eq!(s.base_url, "https://sk-litellm-proxy.example.internal/v1");
    }

    #[test]
    fn a_key_is_kept_out_of_the_endpoint_and_the_filter() {
        let key = "sk-ant-fake123456789";
        for url in [
            "https://api.anthropic.com/v1",
            "https://desk-api.example.com/v1",
            "http://localhost:11434/v1",
            "anthro",
        ] {
            assert!(!looks_like_api_key(url), "{url}");
        }
        assert!(looks_like_api_key(&format!(
            "https://api.anthropic.com/v1{key}"
        )));
        let mut s = OnboardState::new(Box::new(|_| None));
        s.step = Step::Provider;
        s.on_paste(key);
        assert!(s.filter.is_empty() && s.error.is_some());
        assert!(s.start_at_provider("anthropic"));
        s.step = Step::BaseUrl;
        s.on_paste(key);
        assert_eq!(s.base_url, "https://api.anthropic.com/v1");
        assert!(s.error.is_some());
        // typed (or pasted without bracketed paste): caught on Enter
        for c in key.chars() {
            s.on_key(KeyEvent::from(KeyCode::Char(c)));
        }
        s.on_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(s.step, Step::BaseUrl);
        assert_eq!(s.base_url, "https://api.anthropic.com/v1");
        assert!(s.error.is_some());
    }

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
        assert_eq!(s.step, Step::BaseUrl, "the endpoint comes before the key");
        assert_eq!(s.base_url, "https://api.deepseek.com/v1");
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::ApiKey);
        s.on_key(k(KeyCode::Enter));
        assert!(s.error.is_some(), "empty key rejected");
        s.on_paste("sk-secret-1234\n");
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::Model);
        s.on_key(k(KeyCode::Down));
        assert_eq!(s.model, "deepseek-v4-flash");
        assert_eq!(s.on_key(k(KeyCode::Enter)), Action::None);
        assert_eq!(s.step, Step::Validate);
        assert_eq!(s.on_key(k(KeyCode::Enter)), Action::StartValidation);
        assert_eq!(
            s.on_key(k(KeyCode::Enter)),
            Action::None,
            "ignored while running"
        );
        s.set_validation(Err("network error".into()));
        assert_eq!(s.on_key(k(KeyCode::Char('r'))), Action::StartValidation);
        s.set_validation(Err("network error".into()));
        assert_eq!(s.on_key(k(KeyCode::Enter)), Action::Save, "save anyway");
        let o = s.outcome().unwrap();
        assert_eq!(o.config.provider.as_deref(), Some("deepseek"));
        assert_eq!(o.config.base_url, None, "default url not persisted");
        assert_eq!(o.config.model.as_deref(), Some("deepseek-v4-flash"));
        assert_eq!(o.api_key, "sk-secret-1234");
        s.set_saved(Ok(()));
        assert_eq!(s.on_key(k(KeyCode::Enter)), Action::Finished);
    }

    #[test]
    fn skip_validation_and_esc_back() {
        let mut s = state();
        s.on_key(k(KeyCode::Enter));
        s.on_key(k(KeyCode::Enter)); // first provider (anthropic)
        s.on_key(k(KeyCode::Enter)); // endpoint
        s.on_paste("k");
        s.on_key(k(KeyCode::Enter)); // key
        s.on_key(k(KeyCode::Enter)); // model
        assert_eq!(s.step, Step::Validate);
        assert_eq!(s.on_key(k(KeyCode::Char('s'))), Action::Save);
        s.on_key(k(KeyCode::Esc));
        assert_eq!(s.step, Step::Model);
        s.on_key(k(KeyCode::Esc));
        assert_eq!(s.step, Step::ApiKey);
        s.on_key(k(KeyCode::Esc));
        assert_eq!(s.step, Step::BaseUrl);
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
        s.on_key(k(KeyCode::Enter)); // endpoint
        assert_eq!(s.step, Step::ApiKey);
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
        assert_eq!(s.step, Step::BaseUrl);
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::BaseUrl, "empty url rejected");
        assert!(s.error.is_some());
        s.on_paste("https://llm.example.com/v1/");
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::ApiKey);
        s.on_paste("key");
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::Model);
        type_str(&mut s, "my-model");
        s.on_key(k(KeyCode::Enter));
        let o = s.outcome().unwrap();
        assert_eq!(
            o.config.base_url.as_deref(),
            Some("https://llm.example.com/v1")
        );
        assert_eq!(o.config.model.as_deref(), Some("my-model"));
    }

    fn with_saved(provider: &'static str, key: &'static str) -> OnboardState {
        OnboardState::new(Box::new(|_| None)).with_saved_keys(Box::new(move |id| {
            Ok((id == provider).then(|| key.to_string()))
        }))
    }

    #[test]
    fn saved_key_is_offered_and_not_rewritten() {
        let mut s = with_saved("anthropic", "sk-ant-SAVED-1234");
        s.on_key(k(KeyCode::Enter));
        s.on_key(k(KeyCode::Enter)); // anthropic
        assert_eq!(s.step, Step::BaseUrl);
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::ApiKey);
        assert!(s.key_from_saved && !s.key_from_env);
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::Model, "Enter uses the saved key");
        let o = s.outcome().unwrap();
        assert!(o.key_unchanged);
        assert_eq!(o.api_key, "sk-ant-SAVED-1234");
        let store = crate::onboarding::secrets::MemorySecretStore::default();
        let dir = tempfile::tempdir().unwrap();
        crate::onboarding::config::TEST_CONFIG_DIR
            .with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        crate::onboarding::persist(&o, &store).unwrap();
        crate::onboarding::config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = None);
        assert_eq!(
            store.get("provider-api-key:anthropic").unwrap(),
            None,
            "unchanged key is not rewritten"
        );
    }

    #[test]
    fn typing_replaces_saved_key() {
        let mut s = with_saved("anthropic", "sk-ant-SAVED-1234");
        s.on_key(k(KeyCode::Enter));
        s.on_key(k(KeyCode::Enter));
        s.on_key(k(KeyCode::Enter)); // endpoint
        s.on_key(k(KeyCode::Char('n')));
        assert_eq!(s.api_key, "n");
        assert!(!s.key_from_saved);
        s.on_key(k(KeyCode::Enter));
        let o = s.outcome().unwrap();
        assert!(!o.key_unchanged);
        let store = crate::onboarding::secrets::MemorySecretStore::default();
        let dir = tempfile::tempdir().unwrap();
        crate::onboarding::config::TEST_CONFIG_DIR
            .with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        crate::onboarding::persist(&o, &store).unwrap();
        crate::onboarding::config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = None);
        assert_eq!(
            store.get("provider-api-key:anthropic").unwrap().as_deref(),
            Some("n")
        );
    }

    #[test]
    fn env_key_beats_saved_key() {
        let mut s = OnboardState::new(Box::new(|k| {
            (k == "ANTHROPIC_API_KEY").then(|| "env".to_string())
        }))
        .with_saved_keys(Box::new(|_| Ok(Some("saved".into()))));
        s.on_key(k(KeyCode::Enter));
        s.on_key(k(KeyCode::Enter));
        assert!(s.key_from_env && !s.key_from_saved);
        assert_eq!(s.api_key, "env");
    }

    #[test]
    fn a_custom_endpoint_is_not_prefilled_with_the_shared_env_key() {
        let env = || -> EnvFn { Box::new(|_| Some("sk-official".to_string())) };
        let mut s =
            OnboardState::new(env()).with_saved_keys(Box::new(|_| Ok(Some("sk-proxy".into()))));
        assert!(s.start_at_provider("openai-compatible"));
        assert_eq!(s.api_key, "sk-proxy");
        assert!(s.key_from_saved && !s.key_from_env);
        let mut s =
            OnboardState::new(env()).with_saved_keys(Box::new(|_| Err("denied".to_string())));
        assert!(s.start_at_provider("anthropic-compatible"));
        assert!(s.api_key.is_empty() && !s.key_from_env);
        assert!(s.error.is_some());
    }

    #[test]
    fn a_typed_key_that_loses_to_the_env_variable_is_noted() {
        let mut s = OnboardState::new(Box::new(|_| Some("sk-env".to_string())));
        assert!(s.start_at_provider("anthropic"));
        assert_eq!(s.env_override_note(), None);
        s.api_key = "sk-typed".into();
        let note = s.env_override_note().unwrap();
        assert!(note.contains("$ANTHROPIC_API_KEY"), "{note}");
        assert!(!note.contains("sk-"), "{note}");
        assert!(s.start_at_provider("openai-compatible"));
        s.api_key = "sk-typed".into();
        assert_eq!(s.env_override_note(), None);
    }

    #[test]
    fn start_at_provider_jumps_to_the_endpoint_step() {
        let mut s = state();
        assert!(s.start_at_provider("groq"));
        assert_eq!(s.step, Step::BaseUrl);
        assert_eq!(s.provider.unwrap().id, "groq");
        assert!(!s.start_at_provider("nope"));
    }

    #[test]
    fn model_list_is_stable_and_keeps_selection() {
        let mut s = state();
        s.on_key(k(KeyCode::Enter));
        s.on_key(k(KeyCode::Enter)); // anthropic
        let d = providers::find("anthropic").unwrap().models[0];
        assert_eq!(s.model_options()[0], d);
        s.set_live_models(vec!["claude-a".into(), "claude-b".into()]);
        // Catalog default is not in the live list but stays selected, at the front.
        assert_eq!(s.model_options(), [d, "claude-a", "claude-b"]);
        s.model = "claude-b".into();
        assert_eq!(s.model_options(), ["claude-a", "claude-b"]);
        assert_eq!(s.model_options(), s.model_options(), "deterministic");
        s.set_live_models(vec![]);
        assert_eq!(s.model_options()[0], d, "falls back to the catalog");
    }

    #[tokio::test]
    async fn live_models_arrive_without_disturbing_selection() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let srv = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"data":[{"id":"zz"},{"id":"aa"}]})),
            )
            .mount(&srv)
            .await;
        let mut s = state();
        s.on_key(k(KeyCode::Enter));
        type_str(&mut s, "openai-compat");
        s.on_key(k(KeyCode::Enter));
        s.on_paste(&format!("{}/v1", srv.uri()));
        s.on_key(k(KeyCode::Enter));
        s.on_paste("key");
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::Model);
        assert!(s.models_loading);
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            s.poll_models();
            if !s.models_loading {
                break;
            }
        }
        assert_eq!(s.model_options(), ["aa", "zz"]);
        s.on_key(k(KeyCode::Down));
        assert_eq!(s.model, "aa");
        // Going back and forth with the same endpoint + key does not refetch or reshuffle.
        s.on_key(k(KeyCode::Esc));
        s.on_key(k(KeyCode::Enter));
        assert!(!s.models_loading);
        assert_eq!(s.model_options(), ["aa", "zz"]);
        assert_eq!(s.model, "aa");
    }

    #[test]
    fn up_down_on_the_endpoint_step_walks_the_regions() {
        let mut s = state();
        assert!(s.start_at_provider("moonshot"));
        assert_eq!(s.base_url, "https://api.moonshot.cn/v1");
        assert_eq!(s.region_index(), Some(0));
        s.on_key(k(KeyCode::Down));
        assert_eq!(s.base_url, "https://api.moonshot.ai/v1");
        assert_eq!(s.region_index(), Some(1));
        s.on_key(k(KeyCode::Down));
        assert_eq!(s.region_index(), Some(0), "wraps around");
        s.on_key(k(KeyCode::Up));
        assert_eq!(s.region_index(), Some(1));
        // a custom URL matches no preset; Down then starts from the first
        s.on_paste("/x");
        assert_eq!(s.region_index(), None);
        s.on_key(k(KeyCode::Down));
        assert_eq!(s.region_index(), Some(0));
        // the chosen region is what gets saved
        s.on_key(k(KeyCode::Down));
        s.on_key(k(KeyCode::Enter));
        s.on_paste("sk-x");
        s.on_key(k(KeyCode::Enter));
        assert_eq!(
            s.outcome().unwrap().config.base_url.as_deref(),
            Some("https://api.moonshot.ai/v1")
        );
        // providers with one endpoint ignore Up/Down
        let mut d = state();
        assert!(d.start_at_provider("deepseek"));
        d.on_key(k(KeyCode::Down));
        assert_eq!(d.base_url, "https://api.deepseek.com/v1");
    }

    #[test]
    fn choosing_the_configured_provider_again_keeps_its_saved_endpoint() {
        let mut s = state()
            .with_configured(Some("minimax".into()))
            .with_configured_base_url(Some("https://api.minimax.io/v1".into()));
        assert!(s.start_at_provider("minimax"));
        assert_eq!(s.base_url, "https://api.minimax.io/v1");
        // another provider is not affected
        let mut t = state()
            .with_configured(Some("minimax".into()))
            .with_configured_base_url(Some("https://api.minimax.io/v1".into()));
        assert!(t.start_at_provider("moonshot"));
        assert_eq!(t.base_url, "https://api.moonshot.cn/v1");
    }

    #[test]
    fn choosing_the_configured_provider_again_keeps_its_saved_model() {
        let saved = || {
            state()
                .with_configured(Some("minimax".into()))
                .with_configured_model(Some("my-model".into()))
        };
        let mut s = saved();
        assert!(s.start_at_provider("minimax"));
        assert_eq!(s.model, "my-model");
        let mut t = saved();
        assert!(t.start_at_provider("moonshot"));
        assert_ne!(t.model, "my-model");
    }

    #[test]
    fn a_pasted_url_replaces_the_prefilled_endpoint() {
        let mut s = state();
        assert!(s.start_at_provider("openai"));
        s.on_paste("https://gw.example.com/v1\n");
        assert_eq!(s.base_url, "https://gw.example.com/v1");
        s.on_paste("/extra");
        assert_eq!(s.base_url, "https://gw.example.com/v1/extra");
    }

    #[test]
    fn a_url_typed_onto_the_prefilled_endpoint_is_refused() {
        let mut s = state();
        assert!(s.start_at_provider("openai"));
        type_str(&mut s, "https://gw.example.com/v1");
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::BaseUrl);
        assert!(s.error.is_some());
        assert_eq!(s.base_url, "https://gw.example.com/v1");
        // a pass-through proxy is a valid endpoint
        s.base_url = "https://proxy.example/https://api.openai.com/v1".into();
        s.on_key(k(KeyCode::Enter));
        assert_eq!(s.step, Step::ApiKey);
    }

    #[test]
    fn a_pasted_model_replaces_the_prefilled_or_picked_one() {
        let mut s = state();
        assert!(s.start_at_provider("anthropic"));
        s.step = Step::Model;
        s.on_paste("my-model");
        assert_eq!(s.model, "my-model");
        s.on_paste("-v2");
        assert_eq!(s.model, "my-model-v2");
        s.on_key(k(KeyCode::Down));
        s.on_paste("other");
        assert_eq!(s.model, "other");
    }

    #[test]
    fn a_key_from_the_variable_is_not_saved() {
        let mut s = OnboardState::new(Box::new(|_| Some("sk-env".to_string())));
        assert!(s.start_at_provider("anthropic"));
        let o = s.outcome().unwrap();
        assert!(o.key_unchanged);
        let note = s.env_key_note().unwrap();
        assert!(note.contains("$ANTHROPIC_API_KEY"), "{note}");
        assert!(!note.contains("sk-"), "{note}");
        let store = crate::onboarding::secrets::MemorySecretStore::default();
        let dir = tempfile::tempdir().unwrap();
        crate::onboarding::config::TEST_CONFIG_DIR
            .with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        crate::onboarding::persist(&o, &store).unwrap();
        crate::onboarding::config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = None);
        assert_eq!(store.get("provider-api-key:anthropic").unwrap(), None);
        // a typed key is saved as before
        s.step = Step::ApiKey;
        s.on_key(k(KeyCode::Char('n')));
        assert!(!s.outcome().unwrap().key_unchanged);
        assert_eq!(s.env_key_note(), None);
    }

    #[test]
    fn the_numbered_steps_count_to_five() {
        let order = [
            Step::Provider,
            Step::BaseUrl,
            Step::ApiKey,
            Step::Model,
            Step::Validate,
        ];
        for (i, st) in order.iter().enumerate() {
            assert_eq!(st.numbered().unwrap().0, i + 1);
        }
        assert_eq!(Step::TOTAL, order.len());
        assert!(Step::Welcome.numbered().is_none() && Step::Done.numbered().is_none());
    }
}
