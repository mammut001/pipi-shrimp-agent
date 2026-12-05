//! Tauri implementation of the engine's `EventSink`.

use pipishrimp_engine::events::{EventSink, SharedEventSink};
use std::sync::Arc;
use tauri::Emitter;

/// Forwards engine events to a Tauri window (same event names and payloads as before).
#[derive(Debug, Clone)]
pub struct WindowEventSink(pub tauri::Window);

impl EventSink for WindowEventSink {
    fn emit_value(&self, event: &str, payload: serde_json::Value) {
        let _ = self.0.emit(event, payload);
    }
}

/// Wrap a Tauri window as a shareable engine event sink.
pub fn window_sink(window: tauri::Window) -> SharedEventSink {
    Arc::new(WindowEventSink(window))
}
