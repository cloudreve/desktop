use anyhow::Context;
use cloudreve_sync::{ConfigManager, EventBroadcaster, LogConfig, LogGuard};
#[cfg(windows)]
use cloudreve_sync::{DriveManager, shellext::shell_service::ServiceHandle};
#[cfg(target_os = "macos")]
use cloudreve_file_provider::manager::DriveManager;
use std::sync::{Arc, OnceLock};
#[cfg(windows)]
use std::sync::Mutex;
use tauri::{
    async_runtime::spawn,
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    AppHandle, Emitter, Manager, RunEvent,
};
use tauri_plugin_deep_link::DeepLinkExt;
use tokio::sync::OnceCell;

use crate::commands::{show_add_drive_window_impl, show_main_window, show_settings_window_impl};
mod commands;
mod event_handler;
mod popup;

#[macro_use]
extern crate rust_i18n;

i18n!("../locales");

/// Initialize i18n based on config setting or system locale
fn init_i18n() {
    use rust_i18n::set_locale;
    use sys_locale::get_locale;

    // Try to get language from config, fallback to system locale
    let locale = ConfigManager::try_get()
        .and_then(|cm| cm.language())
        .unwrap_or_else(|| get_locale().unwrap_or_else(|| String::from("en-US")));
    set_locale(locale.as_str());
}

/// Get the current effective locale (from config or system)
pub fn get_effective_locale() -> String {
    use sys_locale::get_locale;

    ConfigManager::try_get()
        .and_then(|cm| cm.language())
        .unwrap_or_else(|| get_locale().unwrap_or_else(|| String::from("en-US")))
}

/// Application state containing the drive manager and event broadcaster
pub struct AppState {
    pub drive_manager: Arc<DriveManager>,
    pub event_broadcaster: Arc<EventBroadcaster>,
    // Keep the shell service handle alive for the entire application lifetime
    #[allow(dead_code)]
    #[cfg(windows)]
    shell_service: Mutex<ServiceHandle>,
}

/// Global cell to store the app state once initialization is complete
static APP_STATE: OnceCell<AppState> = OnceCell::const_new();
static SYNC_INIT_ERROR: OnceLock<String> = OnceLock::new();
static LOG_GUARD: OnceLock<LogGuard> = OnceLock::new();

/// Initialize the sync service (DriveManager, shell services, etc.)
async fn init_sync_service(app: AppHandle) -> anyhow::Result<()> {
    // Initialize app root (Windows Package detection)
    cloudreve_sync::init_app_root();

    // Initialize logging system with config from ConfigManager
    let log_guard = cloudreve_sync::logging::init_logging(LogConfig::from_config_manager())
        .context("Failed to initialize logging system")?;
    LOG_GUARD.set(log_guard).map_err(|_| anyhow::anyhow!("Logging already initialized"))?;

    tracing::info!(target: "main", "Starting Cloudreve Sync Service (Tauri)...");

    // Initialize EventBroadcaster
    let event_broadcaster = Arc::new(EventBroadcaster::new(100));
    tracing::info!(target: "main", "Event broadcasting system initialized");

    // Spawn event bridge to forward events to tarui
    spawn_event_bridge(app.clone(), &event_broadcaster);

    // Initialize DriveManager
    tracing::info!(target: "main", "Initializing DriveManager...");
    let drive_manager = Arc::new(
        DriveManager::new(event_broadcaster.clone()).context("Failed to create DriveManager")?,
    );

    // Spawn command processor for DriveManager
    #[cfg(windows)]
    drive_manager.spawn_command_processor().await;
    tracing::info!(target: "main", "DriveManager command processor started");

    // Load drive configurations from disk
    drive_manager
        .load()
        .await
        .context("Failed to load drive configurations")?;
    #[cfg(target_os = "macos")]
    drive_manager.start_notifications();

    // Initialize and start the shell services (context menu handler) in a separate thread
    #[cfg(windows)]
    let mut shell_service =
        cloudreve_sync::shellext::shell_service::init_and_start_service_task(drive_manager.clone());

    // Wait for shell services to initialize
    #[cfg(windows)]
    if let Err(e) = shell_service.wait_for_init() {
        tracing::error!(target: "main", "Warning: Failed to initialize shell services: {:?}", e);
        tracing::info!(target: "main", "Continuing without context menu handler...");
    } else {
        tracing::info!(target: "main", "Shell services initialized successfully!");
    }

    // Broadcast initial connection status
    event_broadcaster.connection_status_changed(true);

    // Store the state in the global cell
    let state = AppState {
        drive_manager,
        event_broadcaster: event_broadcaster.clone(),
        #[cfg(windows)]
        shell_service: Mutex::new(shell_service),
    };

    APP_STATE
        .set(state)
        .map_err(|_| anyhow::anyhow!("App state already initialized"))?;

    tracing::info!(target: "main", "Tauri application setup complete");

    Ok(())
}

/// Marker struct for Tauri state that provides access to APP_STATE
pub struct AppStateHandle;

impl AppStateHandle {
    pub fn require(&self) -> Result<&'static AppState, String> {
        APP_STATE.get().ok_or_else(|| {
            SYNC_INIT_ERROR.get().cloned().unwrap_or_else(|| "App not yet initialized".into())
        })
    }
}

/// Spawn a task that bridges EventBroadcaster to Tauri events
fn spawn_event_bridge(app_handle: AppHandle, event_broadcaster: &EventBroadcaster) {
    let mut receiver = event_broadcaster.subscribe();

    spawn(async move {
        tracing::info!(target: "events", "Event bridge started");

        loop {
            match receiver.recv().await {
                Ok(event) => {
                    event_handler::handle_event(&app_handle, &event);
                    event_handler::emit_event(&app_handle, &event);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(target: "events", skipped = n, "Event receiver lagged, some events were skipped");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    tracing::info!(target: "events", "Event broadcaster closed, stopping bridge");
                    break;
                }
            }
        }
    });
}

/// Perform graceful shutdown
async fn shutdown() {
    tracing::info!(target: "main", "Initiating shutdown...");

    if let Some(state) = APP_STATE.get() {
        // Broadcast disconnection event
        state.event_broadcaster.connection_status_changed(false);

        // Shutdown drive manager
        tracing::info!(target: "main", "Shutting down drive manager...");
        state.drive_manager.shutdown().await;

        // Persist drive state
        tracing::info!(target: "main", "Persisting drive configurations...");
        #[cfg(windows)]
        if let Err(e) = state.drive_manager.persist().await {
            tracing::error!(target: "main", error = %e, "Failed to persist drive configurations");
        } else {
            tracing::info!(target: "main", "Drive configurations saved successfully");
        }
    }

    tracing::info!(target: "main", "Shutdown complete");
}

/// Defer window creation off Tauri plugin/menu callbacks. Calling `WebviewWindowBuilder::build`
/// synchronously inside `on_open_url` (which runs while `PluginStore` is locked on the main
/// thread) self-deadlocks on `app_manager.plugins`.
pub fn defer_to_main<F>(app: &AppHandle, task: F)
where
    F: FnOnce(AppHandle) + Send + 'static,
{
    let handle = app.clone();
    spawn(async move {
        let target = handle.clone();
        if let Err(error) = handle.run_on_main_thread(move || task(target)) {
            tracing::error!(target: "main", %error, "Cannot schedule deferred main-thread action");
        }
    });
}

#[cfg(target_os = "macos")]
const MACOS_TRAY_TEMPLATE_ICON: tauri::image::Image<'static> =
    tauri::include_image!("./icons/tray-macos-template.png");

/// Setup the system tray icon
fn setup_tray(app: &tauri::App) -> anyhow::Result<()> {
    // Create menu items
    let show_i = MenuItem::with_id(app, "show", t!("show").as_ref(), true, None::<&str>)?;
    let add_drive_i = MenuItem::with_id(
        app,
        "add_drive",
        t!("addNewDrive").as_ref(),
        true,
        None::<&str>,
    )?;
    let settings_i = MenuItem::with_id(
        app,
        "settings",
        t!("settings").as_ref(),
        true,
        None::<&str>,
    )?;
    let quit_i = MenuItem::with_id(app, "quit", t!("quit").as_ref(), true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_i, &add_drive_i, &settings_i, &quit_i])?;

    // Build tray icon
    let builder = TrayIconBuilder::with_id(popup::TRAY_ID);
    #[cfg(target_os = "macos")]
    let builder = builder
        .icon(MACOS_TRAY_TEMPLATE_ICON.clone())
        .icon_as_template(true);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.icon(app.default_window_icon().unwrap().clone());

    builder
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => {
                defer_to_main(app, |app| show_main_window(&app));
            }
            "add_drive" => {
                defer_to_main(app, |app| show_add_drive_window_impl(&app));
            }
            "settings" => {
                defer_to_main(app, |app| show_settings_window_impl(&app));
            }
            "quit" => {
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(popup::handle_tray_event)
        .build(app)?;

    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn is_desktop_callback(url: &tauri::Url) -> bool {
    url.scheme() == "cloudreve"
        && match url.host_str() {
            Some("mount") => matches!(url.path(), "" | "/"),
            Some("callback") => url.path() == "/desktop",
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::is_desktop_callback;

    #[test]
    fn desktop_callback_accepts_server_mount_route_and_legacy_route() {
        for value in [
            "cloudreve://mount?code=example&state=example",
            "cloudreve://mount/?code=example&state=reauthorize%3Aexample",
            "cloudreve://mount?error=access_denied&state=example",
            "cloudreve://callback/desktop?code=example&state=example",
        ] {
            assert!(is_desktop_callback(&tauri::Url::parse(value).unwrap()));
        }
    }

    #[test]
    fn desktop_callback_rejects_unrelated_schemes_and_routes() {
        for value in [
            "https://mount?code=example&state=example",
            "cloudreve://other?code=example&state=example",
            "cloudreve://mount/other?code=example&state=example",
            "cloudreve://callback/other?code=example&state=example",
        ] {
            assert!(!is_desktop_callback(&tauri::Url::parse(value).unwrap()));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_tray_icon_is_valid_monochrome_template() {
        let icon = &super::MACOS_TRAY_TEMPLATE_ICON;
        assert_eq!(icon.width(), icon.height());
        assert!(icon.width() >= 36);
        let rgba = icon.rgba();
        assert_eq!(rgba.len(), (icon.width() * icon.height() * 4) as usize);

        let mut opaque = 0usize;
        let mut transparent = 0usize;
        for px in rgba.chunks_exact(4) {
            assert_eq!(px[0], 0, "template icon red channel must be 0");
            assert_eq!(px[1], 0, "template icon green channel must be 0");
            assert_eq!(px[2], 0, "template icon blue channel must be 0");
            if px[3] == 255 {
                opaque += 1;
            } else if px[3] == 0 {
                transparent += 1;
            }
        }
        assert!(opaque > 0 && transparent > 0);
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Initialize config manager first so i18n can read language setting
    if let Err(e) = ConfigManager::init() {
        eprintln!("Failed to initialize config manager: {}", e);
    }

    // Initialize i18n (uses config language setting or falls back to system locale)
    init_i18n();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            tracing::info!("Another app instance was opened");
            if argv.len() > 1 {
                let target_url = argv[1].clone();
                #[cfg(target_os = "macos")]
                if tauri::Url::parse(&target_url).is_ok_and(|url|
                    url.scheme() == "cloudreve" && url.host_str() == Some("conflicts") && matches!(url.path(), "" | "/")) {
                    defer_to_main(app, |app| {
                        if let Err(error) = commands::show_conflicts_window_impl(&app) {
                            tracing::error!(%error, "Cannot open conflict window");
                        }
                    });
                    return;
                }
                defer_to_main(app, move |app| {
                    let _ = app.emit("deeplink", target_url);
                    show_add_drive_window_impl(&app);
                });
            }
            // when defining deep link schemes at runtime, you must also check `argv` here
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_http::init())
        .plugin(tauri_plugin_frame::init())
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_prevent_default::debug())
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            app.manage(AppStateHandle);
            #[cfg(desktop)]
            let _ = app.handle().plugin(tauri_plugin_positioner::init());

            // Setup system tray
            setup_tray(app)?;

            #[cfg(any(windows, target_os = "linux"))]
            app.deep_link().register("cloudreve")?;

            #[cfg(target_os = "macos")]
            {
                let handle = app.handle().clone();
                app.deep_link().on_open_url(move |event| {
                    for url in event.urls() {
                        if url.scheme() == "cloudreve" && url.host_str() == Some("conflicts")
                            && matches!(url.path(), "" | "/") {
                            defer_to_main(&handle, |app| {
                                if let Err(error) = commands::show_conflicts_window_impl(&app) {
                                    tracing::error!(%error, "Cannot open conflict window");
                                }
                            });
                        } else if is_desktop_callback(&url) {
                            tracing::info!(target: "deep_link", "Received desktop authorization callback");
                            let callback_url = url.as_str().to_owned();
                            defer_to_main(&handle, move |app| {
                                show_add_drive_window_impl(&app);
                                if let Err(error) = app.emit("deeplink", callback_url) {
                                    tracing::error!(%error, "Cannot deliver OAuth callback");
                                }
                            });
                        } else {
                            tracing::warn!(target: "deep_link", "Ignored an unsupported deep-link route");
                        }
                    }
                });
            }

            // Spawn async setup task - this runs in the background
            // while the app continues to start
            let app_handle = app.handle().clone();
            spawn(async move {
                if let Err(e) = init_sync_service(app_handle.clone()).await {
                    let _ = SYNC_INIT_ERROR.set(format!("{e:#}"));
                    tracing::error!(target: "main", error = %e, "Failed to initialize sync service");
                    #[cfg(target_os = "macos")]
                    show_settings_window_impl(&app_handle);
                    #[cfg(not(target_os = "macos"))]
                    {
                        use tauri_plugin_dialog::DialogExt;
                        app_handle.dialog().message(format!("Cloudreve could not start: {e:#}"))
                            .title("Cloudreve").show(|_| {});
                    }
                }
            });

            // close default main window
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.destroy();
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::ensure_sync_service_ready,
            commands::check_file_provider_setup,
            commands::open_file_provider_settings,
            commands::list_provider_conflicts,
            commands::resolve_provider_conflict,
            commands::show_conflicts_window,
            commands::open_conflict_backup,
            commands::enable_provider_notifications,
            commands::provider_notification_status,
            commands::open_notification_settings,
            commands::reveal_provider_item,
            commands::is_dir_empty,
            commands::list_drives,
            commands::add_drive,
            commands::remove_drive,
            commands::get_ignore_patterns,
            commands::set_ignore_patterns,
            commands::list_cloud_folders,
            commands::get_excluded_folders,
            commands::set_excluded_folders,
            commands::add_synced_folder,
            commands::set_virtual_files,
            commands::set_max_downloads,
            commands::get_sync_status,
            commands::get_status_summary,
            commands::sync_provider_drive,
            commands::get_drives_info,
            commands::get_file_icon,
            commands::show_file_in_explorer,
            commands::open_drive,
            commands::show_add_drive_window,
            commands::show_reauthorize_window,
            commands::show_settings_window,
            commands::get_auto_start_enabled,
            commands::set_auto_start,
            commands::set_notify_credential_expired,
            commands::set_notify_file_conflict,
            commands::set_fast_popup_launch,
            commands::get_general_settings,
            commands::set_log_to_file,
            commands::set_log_level,
            commands::set_log_max_files,
            commands::set_language,
            commands::open_log_folder,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app_handle, event| {
            match event {
                RunEvent::ExitRequested { api,code,.. } => {
                     if code.is_none() {
                        api.prevent_exit();
                    } else {
                        tracing::info!("exit code: {:?}", code);
                    }
                    tracing::info!(target: "main", "Exit requested");
                }
                RunEvent::Exit => {
                    // Perform shutdown when the app is actually exiting
                    tauri::async_runtime::block_on(shutdown());
                }
                _ => {}
            }
        });
}
