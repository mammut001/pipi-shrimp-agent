//! Engine-backed implementations of the `pipishrimp-core` capability traits.
//!
//! * [`EngineToolExecutor`]: `ToolExecutor` over the engine tool registry.
//! * [`PluginMcpToolExecutor`]: adds the tools of MCP servers shipped by enabled plugins.
//! * [`PluginProviderHost`]: starts tool-provider plugins and serves the core protocol over their stdio.
//! * [`SqliteSessionStore`]: `SessionStore` over the engine SQLite database.
//! * [`EngineLlmClient`]: `LlmClient` over the engine streaming HTTP client.

pub mod context_files;
pub mod cut_replies;
pub mod llm;
pub mod models;
pub mod plugin_mcp;
pub mod plugin_provider;
pub mod plugin_skills;
pub mod pricing;
pub mod provider;
pub mod serve;
pub mod store;
pub mod tool_image;
pub mod tools;

pub use llm::EngineLlmClient;
pub use plugin_mcp::PluginMcpToolExecutor;
pub use plugin_provider::PluginProviderHost;
pub use pricing::EnginePricing;
pub use provider::{ProviderConfig, ProviderStyle, SharedProvider};
pub use serve::{engine_deps, serve_engine, serve_engine_with_config, serve_with_deps};
pub use store::SqliteSessionStore;
pub use tools::EngineToolExecutor;
