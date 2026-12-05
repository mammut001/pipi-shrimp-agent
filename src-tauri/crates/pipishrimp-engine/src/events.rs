//! Host-agnostic event emission.
//!
//! The desktop app implements [`EventSink`] over a Tauri `Window`; the CLI can
//! implement it over stdout / a protocol channel. Event names and payload shapes
//! are identical to what was previously emitted directly through Tauri.

use std::sync::Arc;

/// Receiver of named JSON events (for example `claude-token`, `tool-start`).
pub trait EventSink: Send + Sync + std::fmt::Debug {
    /// Deliver `payload` under `event`. Delivery is best-effort: implementations
    /// must not panic and should swallow transport errors.
    fn emit_value(&self, event: &str, payload: serde_json::Value);
}

impl dyn EventSink + '_ {
    /// Serialize `payload` and emit it. Serialization failures are ignored,
    /// matching the previous `let _ = window.emit(..)` behaviour.
    pub fn emit<S: serde::Serialize>(&self, event: &str, payload: S) {
        if let Ok(value) = serde_json::to_value(payload) {
            self.emit_value(event, value);
        }
    }
}

/// Cheaply clonable, shareable sink handle.
pub type SharedEventSink = Arc<dyn EventSink>;

/// Sink that discards every event.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullEventSink;

impl EventSink for NullEventSink {
    fn emit_value(&self, _event: &str, _payload: serde_json::Value) {}
}
