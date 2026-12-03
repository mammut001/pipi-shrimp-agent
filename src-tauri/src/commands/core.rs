//! Thin Tauri layer over `core_bridge`.

use crate::core_bridge::{CoreBridge, CoreEmitter};
use serde_json::Value;
use tauri::{Emitter, State};

/// Emits to every window.
pub struct TauriEmitter(pub tauri::AppHandle);

impl CoreEmitter for TauriEmitter {
    fn emit(&self, event: &str, payload: Value) {
        let _ = self.0.emit(event, payload);
    }
}

#[tauri::command]
pub async fn core_start(bridge: State<'_, CoreBridge>) -> Result<(), String> {
    bridge.start().await
}

#[tauri::command]
pub async fn core_request(
    bridge: State<'_, CoreBridge>,
    method: String,
    params: Value,
) -> Result<Value, String> {
    bridge.request(&method, params).await
}

#[tauri::command]
pub async fn core_stop(bridge: State<'_, CoreBridge>) -> Result<(), String> {
    bridge.stop().await
}
