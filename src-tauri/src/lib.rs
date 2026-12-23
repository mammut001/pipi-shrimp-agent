//! The desktop shell: one window showing the `pipishrimp` CLI core (`pipishrimp serve`, spawned as
//! a sidecar). Everything the agent does happens in the core; this crate only bridges it to the
//! webview (see docs/desktop-on-cli.md).

mod commands;
pub mod core_bridge;
mod open_url;

use std::sync::Arc;
use tauri::Manager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            core_bridge::login_path::warm_up();
            let emitter = Arc::new(commands::TauriEmitter(app.handle().clone()));
            app.manage(core_bridge::CoreBridge::new(emitter));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::core_start,
            commands::core_request,
            commands::core_respond,
            commands::core_stop,
            commands::cli_run,
            commands::plugin_install,
            open_url::open_url,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            // Never leave the core sidecar behind when the app quits.
            if let tauri::RunEvent::Exit = event {
                if let Some(bridge) = app.try_state::<core_bridge::CoreBridge>() {
                    let bridge = bridge.inner().clone();
                    tauri::async_runtime::block_on(async move {
                        let _ = bridge.stop().await;
                    });
                }
            }
        });
}
