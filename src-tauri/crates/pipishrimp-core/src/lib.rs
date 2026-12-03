//! pipishrimp agent core. See docs/design/cli-core-split.md.
//!
//! * [`traits`]: capability traits (`LlmClient`, `ToolExecutor`, `SessionStore`,
//!   `PermissionGate`) the CLI wires to real infrastructure.
//! * [`runtime`]: `SessionRuntime`, the turn loop with events + replay buffer.
//! * [`completion`]: contract / evaluator / stall / acceptance / ledger.
//! * [`server`]: NDJSON JSON-RPC protocol server over any async reader/writer.
//! * [`mock`]: scripted implementations for tests and dry runs.

pub mod completion;
pub mod mock;
pub mod permission;
pub mod runtime;
pub mod server;
pub mod traits;

pub use permission::{InteractiveGate, PolicyGate};
pub use runtime::{RuntimeConfig, RuntimeDeps, RuntimeError, SessionRuntime, TurnOptions};
pub use server::{serve, serve_with_runtime};
pub use traits::*;
