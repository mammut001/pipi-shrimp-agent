//! pipishrimp agent core. See docs/design/cli-core-split.md.
//!
//! * [`traits`]: capability traits (`LlmClient`, `ToolExecutor`, `SessionStore`,
//!   `PermissionGate`) the CLI wires to real infrastructure.
//! * [`runtime`]: `SessionRuntime`, the turn loop with events + replay buffer.
//! * [`completion`]: contract / evaluator / stall / acceptance / ledger.
//! * [`server`]: NDJSON JSON-RPC protocol server over any async reader/writer.
//! * [`mock`]: scripted implementations for tests and dry runs.

pub mod agent_stream;
pub mod capability;
pub mod checkpoint;
pub mod compaction;
pub mod completion;
pub mod config;
pub mod confine;
pub mod destructive;
pub mod envinfo;
pub mod external;
pub mod mock;
pub mod orchestrator;
pub mod pathrewrite;
pub mod permission;
pub mod run;
pub mod runtime;
pub mod scope;
pub mod server;
pub mod session_lock;
pub mod traits;

pub use capability::{
    browser_specs, capability_for_tool, CapabilityError, ClientCapabilityToolExecutor, ClientLink,
    ProviderError, ProviderHandle, ProviderOptions, ProviderRegistry,
};
pub use compaction::CompactionConfig;
pub use config::{
    redact_value, CatalogError, ConfigStore, InMemoryConfigStore, ModelCatalog,
    ProviderConfigListener, ServeOptions,
};
pub use orchestrator::{
    ModelPrice, Orchestrator, OrchestratorToolExecutor, PricingProvider, StaticPricing,
};
pub use permission::{InteractiveGate, PolicyGate};
pub use run::run_start;
pub use runtime::{
    strip_round_note, CompactOutcome, RuntimeConfig, RuntimeDeps, RuntimeError, SessionRuntime,
    TurnOptions, WeakRuntime, BASELINE_STATUS, CUT_TOOL_CALL_STATUS, FINISH_CHECK_STATUS,
    INJECTED_STATUS, NOT_INJECTED_PREFIX, REPLY_BLOCKED_STATUS, REPLY_CUT_STATUS, ROUND_NOTE_SEP,
};
pub use scope::{
    clamp_mode, valid_plugin_name, Access, ConnectionRole, PluginLimits, PluginScope, SessionOwners,
};
pub use server::{
    serve, serve_plugin, serve_runtime_with_options, serve_with_options, serve_with_runtime,
};
pub use traits::*;
