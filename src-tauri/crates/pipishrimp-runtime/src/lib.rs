//! Engine-backed implementations of the `pipishrimp-core` capability traits.
//!
//! * [`EngineToolExecutor`]: `ToolExecutor` over the engine tool registry.
//! * [`SqliteSessionStore`]: `SessionStore` over the engine SQLite database.
//! * [`EngineLlmClient`]: `LlmClient` over the engine streaming HTTP client.

pub mod llm;
pub mod provider;
pub mod store;
pub mod tools;

pub use llm::EngineLlmClient;
pub use provider::{ProviderConfig, ProviderStyle, SharedProvider};
pub use store::SqliteSessionStore;
pub use tools::EngineToolExecutor;
