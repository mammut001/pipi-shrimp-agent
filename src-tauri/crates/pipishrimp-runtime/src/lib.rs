//! Engine-backed implementations of the `pipishrimp-core` capability traits.
//!
//! * [`EngineToolExecutor`]: `ToolExecutor` over the engine tool registry.
//! * [`PluginMcpToolExecutor`]: adds the tools of MCP servers shipped by enabled plugins.
//! * [`SqliteSessionStore`]: `SessionStore` over the engine SQLite database.
//! * [`EngineLlmClient`]: `LlmClient` over the engine streaming HTTP client.

pub mod context_files;
pub mod llm;
pub mod plugin_mcp;
pub mod plugin_skills;
pub mod pricing;
pub mod provider;
pub mod serve;
pub mod store;
pub mod tools;

pub use llm::EngineLlmClient;
pub use pricing::EnginePricing;
pub use provider::{ProviderConfig, ProviderStyle, SharedProvider};
pub use serve::{engine_deps, serve_engine, serve_with_deps};
pub use store::SqliteSessionStore;
pub use plugin_mcp::PluginMcpToolExecutor;
pub use tools::EngineToolExecutor;
