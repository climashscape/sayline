mod asr;
mod audio;
mod capture;
mod commands;
mod events;
mod file_job;
mod history;
mod hotkey;
mod instance;
mod mcp_status;
mod paste;
mod recording;
mod state;
mod tray;

pub mod asr_core;
pub mod credentials;
pub mod file_decode;
pub mod mcp;
pub mod settings;

use tauri::Manager;

/// `--tray`（别名 `--hidden`）由自启动条目传入：只驻留托盘，不弹主窗口。
fn start_hidden() -> bool {
    std::env::args()
        .skip(1)
        .any(|arg| arg == "--tray" || arg == "--hidden")
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("sayline=info")),
        )
        .try_init();

    // One process per session: a second launch wakes the running instance
    // instead of adding a second tray icon and a second hotkey owner. The lock
    // must outlive the whole run, so it is kept alive until the builder returns.
    let _primary_lock = match instance::acquire() {
        instance::Instance::Primary(lock) => lock,
        instance::Instance::AlreadyRunning => {
            tracing::info!("another Sayline instance is running; asked it to show its window");
            return;
        }
        instance::Instance::Unreachable => {
            tracing::error!("another Sayline instance holds the lock but cannot be reached");
            eprintln!(
                "沿用中的 Sayline 进程无响应：请先在托盘退出它，或删除 {} 后重试。",
                instance::socket_path_hint()
            );
            std::process::exit(1);
        }
    };

    let settings = settings::load();
    let history = history::History::open().expect("failed to open Sayline history database");
    let app_state = state::AppState::new(settings, history);

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(app_state)
        .setup(|app| {
            let handle = app.handle().clone();
            let sender = hotkey::spawn(handle.clone());
            {
                let state = handle.state::<state::AppState>();
                if let Ok(mut guard) = state.hotkey_tx.lock() {
                    *guard = Some(sender.clone());
                }
                let hotkey = state
                    .settings
                    .lock()
                    .map(|guard| guard.hotkey.clone())
                    .unwrap_or_else(|_| settings::Settings::default().hotkey);
                let _ = sender.send(hotkey::HotkeyCommand::Set(hotkey));
            }
            if let Err(error) = tray::setup(&handle) {
                tracing::warn!("tray setup failed, continuing without tray: {error}");
            }

            // Wake requests from later launches only ever ask for the window.
            {
                let wake_handle = handle.clone();
                instance::serve(move || {
                    let app = wake_handle.clone();
                    let _ = app.clone().run_on_main_thread(move || tray::show_main(&app));
                });
            }

            // 托盘模式启动时保持隐藏；没有托盘可回退时仍然显示窗口，
            // 否则进程会变成一个无法唤出的隐形应用。
            if !start_hidden() || !tray::available() {
                tray::show_main(&handle);
            }

            if let Some(window) = handle.get_webview_window("main") {
                let close_target = window.clone();
                window.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        // Without a tray there is no way back to the window, so let
                        // the close request terminate the process instead of hiding it.
                        if !tray::available() {
                            return;
                        }
                        api.prevent_close();
                        let _ = close_target.hide();
                    }
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::start_recording,
            commands::stop_recording,
            commands::cancel_recording,
            commands::recording_active,
            commands::zcode_status,
            commands::get_settings,
            commands::save_settings,
            commands::mcp_status,
            commands::list_history,
            commands::delete_history,
            commands::clear_history,
            commands::export_history,
            commands::copy_text,
            commands::transcribe_file,
            commands::cancel_file,
            commands::show_main_window,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Sayline");
}
