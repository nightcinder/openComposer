//! openComposer: a desktop app (Tauri) over the `c4` Director client, with an MCP
//! server and an in-app agent. One process; the only children are the user's own
//! agent CLIs, bound to it (see `proc`).

pub mod actions;
pub mod agent;
pub mod agent_views;
pub mod approvals;
pub mod backups;
pub mod bridge;
pub mod certs;
pub mod commands;
pub mod config;
pub mod library;
pub mod mcp;
pub mod oauth;
pub mod proc;
pub mod state;
pub mod takeover;
pub mod updates;
pub mod views;
pub mod webui;

mod headless;
pub use headless::run_headless;

use tauri::{Emitter, Manager};
use tauri_plugin_notification::NotificationExt;
use tracing_subscriber::prelude::*;

/// Send logs to stderr (for a terminal launch) and to a rolling daily file under the data
/// dir, so a packaged build still keeps a log the UI can hand back for support. Returns the
/// writer guard, which must stay alive for the file to keep flushing.
fn init_logging(paths: &config::Paths) -> tracing_appender::non_blocking::WorkerGuard {
    let filter = tracing_subscriber::EnvFilter::try_from_env("OPENCOMPOSER_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let (file_writer, guard) =
        tracing_appender::non_blocking(tracing_appender::rolling::daily(paths.logs(), "openComposer.log"));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(tracing_subscriber::fmt::layer().with_ansi(false).with_writer(file_writer))
        .init();
    guard
}

pub fn run() {
    let paths = config::Paths::resolve().expect("app data directory");
    let _log_guard = init_logging(&paths);
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "openComposer starting");
    let app = state::App::new(paths);

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|handle, _args, _cwd| {
            // A second launch just brings the existing window forward: one app owns the MCP port.
            if let Some(w) = handle.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(app.clone())
        .setup(move |tauri_app| {
            let handle = tauri_app.handle().clone();
            app.set_emitter(Box::new(move |event, payload| {
                if event == "attention" {
                    let focused = handle.get_webview_window("main").and_then(|w| w.is_focused().ok()).unwrap_or(false);
                    if !focused {
                        let title = payload["title"].as_str().unwrap_or("A change needs your approval").to_string();
                        let _ = handle.notification().builder().title("openComposer: approval needed").body(title).show();
                    }
                }
                let _ = handle.emit(event, payload);
            }));
            tauri::async_runtime::spawn(mcp::restart(app.clone()));
            app.unlock_identity();
            tauri_app.manage(updates::Updates::new(tauri_app.handle()));
            updates::spawn_auto_check(tauri_app.handle().clone(), app.clone());
            updates::note_version(tauri_app.handle(), &app);
            // Windows' WebView2 doesn't reliably report the OS dark mode to the page's
            // `prefers-color-scheme`, so an app that themes from CSS alone stays light with
            // Windows in dark mode. Force the webview to the window's OS theme and keep it in
            // sync when the OS theme changes. Windows-only — macOS/Linux webviews already follow
            // the OS, and forcing a theme there would just pin what's already correct.
            if cfg!(target_os = "windows") {
                if let Some(win) = tauri_app.get_webview_window("main") {
                    if let Ok(theme) = win.theme() {
                        let _ = win.set_theme(Some(theme));
                    }
                    let follow = win.clone();
                    win.on_window_event(move |event| {
                        if let tauri::WindowEvent::ThemeChanged(theme) = event {
                            let _ = follow.set_theme(Some(*theme));
                        }
                    });
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::app_status,
            commands::import_identity_pem,
            commands::import_identity_p12,
            commands::import_identity_files,
            commands::discover_certs,
            commands::add_director,
            commands::update_director,
            commands::remove_director,
            commands::set_active_director,
            commands::forget_fingerprint,
            commands::connect_director,
            commands::disconnect_director,
            commands::discover_controllers,
            commands::action,
            commands::set_ui_context,
            commands::mcp_auth_pending,
            commands::mcp_auth_decide,
            commands::mcp_grants,
            commands::mcp_revoke,
            commands::approvals,
            commands::decide_approval,
            commands::activity,
            commands::update_mcp,
            commands::update_agent,
            commands::agent_providers,
            commands::agent_list,
            commands::agent_new,
            commands::agent_send,
            commands::agent_configure,
            commands::agent_stop,
            commands::agent_delete,
            commands::takeover_status,
            commands::mac_for_host,
            commands::adopt_gary_ca,
            commands::take_over_controller,
            commands::revert_takeover,
            commands::update_status,
            commands::check_for_update,
            commands::install_update,
            commands::set_auto_update,
            commands::get_logs,
            commands::open_logs_dir,
        ])
        .build(tauri::generate_context!())
        .expect("error while building openComposer")
        .run(|handle, event| {
            if let tauri::RunEvent::Exit = event {
                let app = handle.state::<std::sync::Arc<state::App>>().inner().clone();
                tauri::async_runtime::block_on(app.agents.stop_all());
            }
        });
}
