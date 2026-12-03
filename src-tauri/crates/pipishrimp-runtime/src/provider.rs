//! Provider configuration handed over by the client via `config.set`.

use serde::Deserialize;
use std::sync::{Arc, RwLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum ProviderStyle {
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "openai")]
    OpenAi,
}

impl ProviderStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    pub id: String,
    pub style: ProviderStyle,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
}

// Deliberately redacts the key.
impl std::fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ProviderConfig({} {} {})",
            self.id, self.base_url, self.model
        )
    }
}

/// Shared cell the serve layer fills on `config.set provider` and the LLM
/// client reads for every request.
pub type SharedProvider = Arc<RwLock<Option<ProviderConfig>>>;

pub fn new_shared() -> SharedProvider {
    Arc::new(RwLock::new(None))
}
