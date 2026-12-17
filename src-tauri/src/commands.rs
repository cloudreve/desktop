use crate::AppStateHandle;
#[cfg(not(target_os = "macos"))]
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use chrono::{Duration, Utc};
use cloudreve_sync::{
    config::LogLevel, ConfigManager, Credentials, DriveConfig, DriveInfo, StatusSummary,
};
#[cfg(target_os = "macos")]
use tauri::TitleBarStyle;
use tauri::{
    webview::WebviewWindowBuilder,
    AppHandle, Manager, State, WebviewUrl,
};
use tauri::utils::{config::WindowEffectsConfig, WindowEffect};
#[cfg(windows)]
use tauri_plugin_frame::WebviewWindowExt;
use tauri_plugin_positioner::{Position, WindowExt};
use uuid::Uuid;
#[cfg(windows)]
use windows::ApplicationModel::{StartupTask, StartupTaskState};

/// Result type for Tauri commands
type CommandResult<T> = Result<T, String>;

#[tauri::command]
pub async fn sync_provider_drive(state: State<'_, AppStateHandle>, drive_id: String) -> CommandResult<()> {
    #[cfg(target_os = "macos")]
    { state.require()?.drive_manager.sync_drive(&drive_id).await.map_err(|error| format!("{error:#}")) }
    #[cfg(not(target_os = "macos"))]
    { let _ = (state, drive_id); Err("File Provider is only available on macOS".into()) }
}

#[tauri::command]
pub async fn list_provider_conflicts(state: State<'_, AppStateHandle>) -> CommandResult<serde_json::Value> {
    #[cfg(target_os = "macos")]
    { serde_json::to_value(state.require()?.drive_manager.conflicts().map_err(|e| e.to_string())?).map_err(|e| e.to_string()) }
    #[cfg(not(target_os = "macos"))]
    { let _ = state; Err("File Provider is only available on macOS".into()) }
}

#[tauri::command]
pub async fn resolve_provider_conflict(state: State<'_, AppStateHandle>, drive_id: String, item_id: String, conflict_id: String, choice: String) -> CommandResult<()> {
    #[cfg(target_os = "macos")]
    {
        let choice = serde_json::from_value(serde_json::json!(choice)).map_err(|e| e.to_string())?;
        state.require()?.drive_manager.resolve_conflict(&drive_id, item_id, conflict_id, choice).await.map_err(|e| format!("{e:#}"))
    }
    #[cfg(not(target_os = "macos"))]
    { let _ = (state, drive_id, item_id, conflict_id, choice); Err("File Provider is only available on macOS".into()) }
}

#[tauri::command]
pub async fn enable_provider_notifications() -> CommandResult<bool> {
    #[cfg(target_os = "macos")]
    { cloudreve_file_provider::native::call_async(serde_json::json!({ "kind": "notification_permission" })).await.map_err(|e| e.to_string()) }
    #[cfg(not(target_os = "macos"))]
    { Err("File Provider is only available on macOS".into()) }
}

#[tauri::command]
pub async fn provider_notification_status() -> CommandResult<String> {
    #[cfg(target_os = "macos")]
    { cloudreve_file_provider::native::call_async(serde_json::json!({ "kind": "notification_status" })).await.map_err(|e| e.to_string()) }
    #[cfg(not(target_os = "macos"))]
    { Err("File Provider is only available on macOS".into()) }
}

#[tauri::command]
pub async fn open_notification_settings() -> CommandResult<()> {
    #[cfg(target_os = "macos")]
    {
        cloudreve_file_provider::native::call_async::<bool>(serde_json::json!({ "kind": "notification_settings" })).await.map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    { Err("File Provider is only available on macOS".into()) }
}

#[tauri::command]
pub async fn open_conflict_backup(state: State<'_, AppStateHandle>, drive_id: String, item_id: String, conflict_id: String) -> CommandResult<()> {
    #[cfg(target_os = "macos")]
    {
        let path = state.require()?.drive_manager.conflict_backup(&drive_id, &item_id, &conflict_id).map_err(|e| e.to_string())?;
        showfile::show_path_in_file_manager(path);
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    { let _ = (state, drive_id, item_id, conflict_id); Err("File Provider is only available on macOS".into()) }
}

#[tauri::command]
pub async fn reveal_provider_item(state: State<'_, AppStateHandle>, drive_id: String, item_id: String) -> CommandResult<()> {
    #[cfg(target_os = "macos")]
    {
        if !state.require()?.drive_manager.list_drives().await.map_err(|e| e.to_string())?.iter().any(|drive| drive.id == drive_id) {
            return Err("Unknown drive".into());
        }
        cloudreve_file_provider::native::call_async::<bool>(serde_json::json!({
            "kind": "reveal_item", "id": drive_id, "item": item_id,
        })).await.map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    { let _ = (state, drive_id, item_id); Err("File Provider is only available on macOS".into()) }
}

#[tauri::command]
pub async fn show_conflicts_window(app: AppHandle) -> CommandResult<()> {
    show_conflicts_window_impl(&app).map_err(|error| error.to_string())
}

pub fn show_conflicts_window_impl(app: &AppHandle) -> tauri::Result<()> {
    if let Some(window) = app.get_webview_window("conflicts") {
        window.show()?;
        window.unminimize()?;
        return window.set_focus();
    }
    let builder = WebviewWindowBuilder::new(app, "conflicts", WebviewUrl::App(get_url_with_lang("index.html/#/conflicts").into()))
        .title("Cloudreve").inner_size(640.0, 560.0).min_inner_size(500.0, 400.0).visible(false);
    let window = builder.build()?;
    window.center()?;
    window.show()?;
    window.set_focus()
}

#[tauri::command]
pub fn ensure_sync_service_ready(state: State<'_, AppStateHandle>) -> CommandResult<()> {
    state.require().map(|_| ())
}

#[tauri::command]
pub async fn check_file_provider_setup(
    state: State<'_, AppStateHandle>,
    drive_id: String,
) -> CommandResult<serde_json::Value> {
    #[cfg(target_os = "macos")]
    {
        let status = state.require()?.drive_manager.check_provider_setup(&drive_id)
            .await.map_err(|e| format!("{e:#}"))?;
        Ok(serde_json::json!(status))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (state, drive_id);
        Err("File Provider is only available on macOS".into())
    }
}

#[tauri::command]
pub async fn open_file_provider_settings() -> CommandResult<()> {
    #[cfg(target_os = "macos")]
    {
        cloudreve_file_provider::native::call_async::<bool>(
            serde_json::json!({ "kind": "provider_settings" }),
        ).await.map_err(|e| format!("{e:#}"))?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("File Provider is only available on macOS".into())
    }
}

/// Check if a path is a root drive (e.g., "C:\", "D:\", "E:\")
fn is_root_drive(path: &str) -> bool {
    let path = path.trim();
    let chars: Vec<char> = path.chars().collect();

    // Must start with a single ASCII letter followed by ':'
    if chars.len() < 2 || !chars[0].is_ascii_alphabetic() || chars[1] != ':' {
        return false;
    }

    // "C:" or "C:\" or "C:/" (with optional trailing slashes)
    let rest: String = chars[2..].iter().collect();
    let rest = rest.trim_end_matches(|c| c == '\\' || c == '/');
    rest.is_empty()
}

/// Get the URL with language query parameter appended
pub(crate) fn get_url_with_lang(base_path: &str) -> String {
    let locale = crate::get_effective_locale();
    if base_path.contains('?') {
        format!("{}&lng={}", base_path, locale)
    } else {
        format!("{}?lng={}", base_path, locale)
    }
}

/// Check if a directory is empty (has no files or subdirectories)
#[tauri::command]
pub async fn is_dir_empty(path: String) -> CommandResult<bool> {
    let p = std::path::Path::new(&path);
    if !p.exists() || !p.is_dir() {
        return Ok(true);
    }
    match std::fs::read_dir(p) {
        Ok(mut entries) => Ok(entries.next().is_none()),
        Err(_) => Ok(true),
    }
}

/// List all configured drives
#[tauri::command]
pub async fn list_drives(state: State<'_, AppStateHandle>) -> CommandResult<Vec<DriveConfig>> {
    let app_state = state.require()?;
    #[cfg(windows)]
    { Ok(app_state.drive_manager.list_drives().await) }
    #[cfg(target_os = "macos")]
    { app_state.drive_manager.list_drives().await.map_err(|e| e.to_string()) }
}

#[derive(serde::Deserialize)]
pub struct AddDriveArgs {
    pub site_url: String,
    pub access_token: String,
    pub refresh_token: String,
    pub access_token_expires: u64,
    pub refresh_token_expires: u64,
    pub drive_name: String,
    pub remote_path: String,
    pub local_path: String,
    pub user_id: String,
    pub drive_id: Option<String>,
}

/// Add a new drive configuration
#[tauri::command]
pub async fn add_drive(
    state: State<'_, AppStateHandle>,
    config: AddDriveArgs,
) -> CommandResult<String> {
    let app_state = state.require()?;

    // Validate local_path for new drives (not for reauthorization)
    if config.drive_id.is_none() && is_root_drive(&config.local_path) {
        return Err(t!("localPathCannotBeRootDrive").to_string());
    }
    #[cfg(windows)]
    if config.drive_id.is_none() {
        app_state
            .drive_manager
            .check_new_folder(config.local_path.as_ref())
            .await
            .map_err(|e| format!("{e:#}"))?;
    }

    // Convert relative expiry times (seconds) to absolute RFC3339 timestamps
    let now = Utc::now();
    let access_expires = (now + Duration::seconds(config.access_token_expires as i64)).to_rfc3339();
    let refresh_expires =
        (now + Duration::seconds(config.refresh_token_expires as i64)).to_rfc3339();

    let credentials = Credentials {
        access_token: Some(config.access_token),
        refresh_token: config.refresh_token,
        access_expires: Some(access_expires),
        refresh_expires,
    };

    // If drive_id is provided, update existing drive instead of creating a new one
    if let Some(drive_id) = config.drive_id {
        app_state
            .drive_manager
            .update_drive_credentials(
                &drive_id,
                config.drive_name,
                config.site_url,
                credentials,
                &config.user_id,
            )
            .await
            .map_err(|e| e.to_string())?;

        // Persist drive configurations
        #[cfg(windows)]
        app_state
            .drive_manager
            .persist()
            .await
            .map_err(|e| e.to_string())?;

        return Ok(drive_id);
    }

    // Generate a new UUID for a new drive
    let drive_id = Uuid::new_v4().to_string();

    let drive_config = DriveConfig {
        id: drive_id,
        name: config.drive_name,
        instance_url: config.site_url,
        remote_path: config.remote_path,
        credentials,
        sync_path: config.local_path.into(),
        icon_path: None,
        raw_icon_path: None,
        enabled: true,
        user_id: config.user_id,
        sync_root_id: None,
        ignore_patterns: Vec::new(),
        excluded_folders: Vec::new(),
        disable_virtual_files: false,
        max_downloads: None,
        extra: Default::default(),
    };

    // Add drive to manager
    let id = app_state
        .drive_manager
        .add_drive(drive_config)
        .await
        .map_err(|e| format!("{e:#}"))?;

    // Persist drive configurations
    #[cfg(windows)]
    app_state
        .drive_manager
        .persist()
        .await
        .map_err(|e| e.to_string())?;

    Ok(id)
}

/// Remove a drive by ID
#[tauri::command]
pub async fn remove_drive(
    state: State<'_, AppStateHandle>,
    drive_id: String,
) -> CommandResult<Option<DriveConfig>> {
    let app_state = state.require()?;

    let result = app_state
        .drive_manager
        .remove_drive(&drive_id)
        .await
        .map_err(|e| e.to_string())?;

    // Persist drive configurations after removal
    #[cfg(windows)]
    app_state
        .drive_manager
        .persist()
        .await
        .map_err(|e| e.to_string())?;

    Ok(result)
}

/// Get ignore patterns for a drive
#[tauri::command]
pub async fn get_ignore_patterns(
    state: State<'_, AppStateHandle>,
    drive_id: String,
) -> CommandResult<Vec<String>> {
    let app_state = state.require()?;
    app_state
        .drive_manager
        .get_ignore_patterns(&drive_id)
        .await
        .map_err(|e| e.to_string())
}

/// Set ignore patterns for a drive
#[tauri::command]
pub async fn set_ignore_patterns(
    state: State<'_, AppStateHandle>,
    drive_id: String,
    patterns: Vec<String>,
) -> CommandResult<()> {
    let app_state = state.require()?;

    app_state
        .drive_manager
        .update_ignore_patterns(&drive_id, patterns)
        .await
        .map_err(|e| e.to_string())?;

    #[cfg(windows)]
    app_state
        .drive_manager
        .persist()
        .await
        .map_err(|e| e.to_string())?;

    Ok(())
}

/// Error for the folder commands on other platforms
#[cfg(not(windows))]
const WINDOWS_ONLY: &str = "Choosing folders is only available on Windows";

/// Names of the folders in a cloud folder of a drive, or of its whole account
#[tauri::command]
pub async fn list_cloud_folders(
    state: State<'_, AppStateHandle>,
    drive_id: String,
    path: String,
    whole_account: bool,
) -> CommandResult<Vec<String>> {
    #[cfg(windows)]
    { state.require()?.drive_manager.list_cloud_folders(&drive_id, &path, whole_account).await.map_err(|e| format!("{e:#}")) }
    #[cfg(not(windows))]
    { let _ = (state, drive_id, path, whole_account); Err(WINDOWS_ONLY.into()) }
}

/// Folders of a drive that are only kept in the cloud
#[tauri::command]
pub async fn get_excluded_folders(state: State<'_, AppStateHandle>, drive_id: String) -> CommandResult<Vec<String>> {
    #[cfg(windows)]
    { state.require()?.drive_manager.get_excluded_folders(&drive_id).await.map_err(|e| format!("{e:#}")) }
    #[cfg(not(windows))]
    { let _ = (state, drive_id); Err(WINDOWS_ONLY.into()) }
}

/// Set which folders of a drive are only kept in the cloud
#[tauri::command]
pub async fn set_excluded_folders(
    state: State<'_, AppStateHandle>,
    drive_id: String,
    folders: Vec<String>,
) -> CommandResult<()> {
    #[cfg(windows)]
    { state.require()?.drive_manager.set_excluded_folders(&drive_id, folders).await.map_err(|e| format!("{e:#}")) }
    #[cfg(not(windows))]
    { let _ = (state, drive_id, folders); Err(WINDOWS_ONLY.into()) }
}

/// Sync one more cloud folder with the account of an existing drive
#[tauri::command]
pub async fn add_synced_folder(
    state: State<'_, AppStateHandle>,
    drive_id: String,
    name: String,
    remote_path: String,
    local_path: String,
) -> CommandResult<String> {
    #[cfg(windows)]
    {
        if is_root_drive(&local_path) {
            return Err(t!("localPathCannotBeRootDrive").to_string());
        }
        state
            .require()?
            .drive_manager
            .add_synced_folder(&drive_id, name, &remote_path, local_path.into())
            .await
            .map_err(|e| format!("{e:#}"))
    }
    #[cfg(not(windows))]
    { let _ = (state, drive_id, name, remote_path, local_path); Err(WINDOWS_ONLY.into()) }
}

/// Turn virtual files on or off for a drive
#[tauri::command]
pub async fn set_virtual_files(
    state: State<'_, AppStateHandle>,
    drive_id: String,
    enabled: bool,
) -> CommandResult<()> {
    let app_state = state.require()?;

    app_state
        .drive_manager
        .set_virtual_files(&drive_id, enabled)
        .await
        .map_err(|e| e.to_string())?;

    #[cfg(windows)]
    app_state
        .drive_manager
        .persist()
        .await
        .map_err(|e| e.to_string())?;

    Ok(())
}

/// Change how many files are downloaded at once for a drive
#[tauri::command]
pub async fn set_max_downloads(
    state: State<'_, AppStateHandle>,
    drive_id: String,
    count: usize,
) -> CommandResult<()> {
    let app_state = state.require()?;

    app_state
        .drive_manager
        .set_max_downloads(&drive_id, count)
        .await
        .map_err(|e| e.to_string())?;

    #[cfg(windows)]
    app_state
        .drive_manager
        .persist()
        .await
        .map_err(|e| e.to_string())?;

    Ok(())
}

/// Get sync status for a drive
#[tauri::command]
pub async fn get_sync_status(
    state: State<'_, AppStateHandle>,
    drive_id: String,
) -> CommandResult<serde_json::Value> {
    let app_state = state.require()?;
    app_state
        .drive_manager
        .get_sync_status(&drive_id)
        .await
        .map_err(|e| e.to_string())
}

/// Get status summary including all drives and recent tasks
#[tauri::command]
pub async fn get_status_summary(
    state: State<'_, AppStateHandle>,
    drive_id: Option<String>,
) -> CommandResult<StatusSummary> {
    let app_state = state.require()?;
    app_state
        .drive_manager
        .get_status_summary(drive_id.as_deref())
        .await
        .map_err(|e| e.to_string())
}

/// Get all drives with their status information for the settings UI
#[tauri::command]
pub async fn get_drives_info(state: State<'_, AppStateHandle>) -> CommandResult<Vec<DriveInfo>> {
    let app_state = state.require()?;
    app_state
        .drive_manager
        .get_drives_info()
        .await
        .map_err(|e| e.to_string())
}

/// Native icon pixels on Windows, or a PNG type icon on macOS.
#[derive(serde::Serialize)]
#[serde(untagged)]
pub enum FileIconResponse {
    #[cfg(not(target_os = "macos"))]
    Rgba { data: String, width: u32, height: u32 },
    #[cfg(target_os = "macos")]
    Png { png: String },
}

/// Get file icon for a given path
#[tauri::command]
pub async fn get_file_icon(path: String, size: Option<u16>) -> CommandResult<FileIconResponse> {
    let icon_size = size.unwrap_or(32);

    #[cfg(target_os = "macos")]
    {
        let name = std::path::Path::new(&path).file_name().and_then(|name| name.to_str()).ok_or("Invalid filename")?;
        let png = cloudreve_file_provider::native::call_async(serde_json::json!({
            "kind": "file_type_icon", "name": name, "size": icon_size,
        })).await.map_err(|e| e.to_string())?;
        Ok(FileIconResponse::Png { png })
    }
    #[cfg(not(target_os = "macos"))]
    {
    // Run the blocking icon retrieval in a separate thread
    let result =
        tokio::task::spawn_blocking(move || file_icon_provider::get_file_icon(&path, icon_size))
            .await
            .map_err(|e| format!("Task join error: {}", e))?
            .map_err(|e| format!("Failed to get file icon: {:?}", e))?;

    Ok(FileIconResponse::Rgba {
        data: BASE64.encode(&result.pixels),
        width: result.width,
        height: result.height,
    })
    }
}

/// Show or create the main window (positioned at tray center)
pub fn show_main_window(app: &AppHandle) {
    crate::popup::show(app, false);
}

/// Show or create the main window centered on the screen.
pub fn show_main_window_center(app: &AppHandle) {
    crate::popup::show(app, true);
}

/// Show a file in the system file explorer (Windows Explorer, Finder, etc.)
/// This will open the parent folder and select/highlight the file.
#[tauri::command]
pub async fn show_file_in_explorer(path: String) -> CommandResult<()> {
    showfile::show_path_in_file_manager(&path);
    Ok(())
}

#[tauri::command]
pub async fn open_drive(state: State<'_, AppStateHandle>, drive_id: String) -> CommandResult<()> {
    let app_state = state.require()?;
    #[cfg(target_os = "macos")]
    {
        let drives = app_state.drive_manager.list_drives().await.map_err(|e| e.to_string())?;
        if !drives.iter().any(|drive| drive.id == drive_id) {
            return Err("Unknown drive".into());
        }
        cloudreve_file_provider::native::call_async::<bool>(
            serde_json::json!({ "kind": "open", "id": drive_id }),
        ).await.map_err(|e| e.to_string())?;
    }
    #[cfg(windows)]
    {
        let drive = app_state.drive_manager.list_drives().await.into_iter()
            .find(|drive| drive.id == drive_id).ok_or_else(|| "Unknown drive".to_string())?;
        showfile::show_path_in_file_manager(drive.sync_path);
    }
    Ok(())
}

/// Command to show the add-drive window
#[tauri::command]
pub async fn show_add_drive_window(app: AppHandle) -> CommandResult<()> {
    show_add_drive_window_impl(&app);
    Ok(())
}

/// Command to show the reauthorize window for a specific drive
#[tauri::command]
pub async fn show_reauthorize_window(
    app: AppHandle,
    drive_id: String,
    site_url: String,
    drive_name: String,
) -> CommandResult<()> {
    show_reauthorize_window_impl(&app, &drive_id, &site_url, &drive_name);
    Ok(())
}

/// Show or create the add-drive window
pub fn show_add_drive_window_impl(app: &AppHandle) {
    show_drive_window_internal(app, "Add Drive", &get_url_with_lang("index.html/#/add-drive"));
}

/// Show or create the reauthorize window for a specific drive
pub fn show_reauthorize_window_impl(
    app: &AppHandle,
    drive_id: &str,
    site_url: &str,
    drive_name: &str,
) {
    // URL encode the site_url to safely pass it in the route
    let encoded_site_url = urlencoding::encode(site_url);
    let encoded_drive_name = urlencoding::encode(drive_name);
    let url_path = format!(
        "index.html/#/reauthorize/{}/{}/{}",
        drive_id, encoded_site_url, encoded_drive_name
    );
    show_drive_window_internal(app, "Reauthorize Drive", &get_url_with_lang(&url_path));
}

/// Internal function to show or create the add-drive/reauthorize window
fn show_drive_window_internal(app: &AppHandle, title: &str, url_path: &str) {
    // Check if window already exists
    if let Some(window) = app.get_webview_window("add-drive") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        return;
    }

    // Create new window with mica effect
    #[cfg(windows)]
    let effects = WindowEffectsConfig {
        effects: vec![WindowEffect::Mica, WindowEffect::Acrylic],
        state: None,
        radius: None,
        color: None,
    };

    let builder = WebviewWindowBuilder::new(app, "add-drive", WebviewUrl::App(url_path.into()))
        .title(title)
        .inner_size(470.0, 630.0)
        .resizable(false)
        .visible(false)
        .decorations(false)
        .minimizable(false);

    #[cfg(windows)]
    let builder = builder.transparent(true).effects(effects);

    // Platform-specific: title_bar_style and hidden_title are macOS-only
    #[cfg(target_os = "macos")]
    let builder = builder
        .decorations(true)
        .minimizable(true)
        .title_bar_style(TitleBarStyle::Overlay)
        .hidden_title(true)
        .transparent(true)
        .effects(WindowEffectsConfig {
            effects: vec![WindowEffect::UnderWindowBackground],
            state: Some(tauri::utils::WindowEffectState::Active),
            radius: None,
            color: None,
        });

    match builder.build() {
        Ok(window) => {
            let _ = window.move_window(Position::Center);
            #[cfg(windows)]
            let _ = window.create_overlay_titlebar();
            let _ = window.show();
            let _ = window.set_focus();
        }
        Err(e) => {
            tracing::error!(target: "main", error = %e, "Failed to create window: {}", title);
        }
    }
}

/// Command to show the settings window
#[tauri::command]
pub async fn show_settings_window(app: AppHandle) -> CommandResult<()> {
    show_settings_window_impl(&app);
    Ok(())
}

/// Show or create the settings window
pub fn show_settings_window_impl(app: &AppHandle) {
    // Check if window already exists
    if let Some(window) = app.get_webview_window("settings") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        return;
    }

    let builder = WebviewWindowBuilder::new(
        app,
        "settings",
        WebviewUrl::App(get_url_with_lang("index.html/#/settings").into()),
    )
    .title("Settings")
    .inner_size(700.0, 500.0)
    .min_inner_size(600.0, 400.0)
    .visible(false)
    .resizable(true)
    .decorations(false)
    .minimizable(true);

    // Platform-specific: title_bar_style and hidden_title are macOS-only
    #[cfg(target_os = "macos")]
    let builder = builder
        .decorations(true)
        .title_bar_style(TitleBarStyle::Overlay)
        .hidden_title(true);

    match builder.build() {
        Ok(window) => {
            let _ = window.move_window(Position::Center);
            #[cfg(windows)]
            let _ = window.create_overlay_titlebar();
            let _ = window.show();
            let _ = window.set_focus();
        }
        Err(e) => {
            tracing::error!(target: "main", error = %e, "Failed to create settings window");
        }
    }
}

/// The TaskId defined in AppxManifest.xml for the startup task
#[cfg(windows)]
const STARTUP_TASK_ID: &str = "cloudreve";

/// Get whether auto-start is enabled using Windows StartupTask API
#[tauri::command]
#[cfg(windows)]
pub async fn get_auto_start_enabled() -> CommandResult<bool> {
    tokio::task::spawn_blocking(|| {
        let task_id: windows::core::HSTRING = STARTUP_TASK_ID.into();
        let task = StartupTask::GetAsync(&task_id)
            .map_err(|e| format!("Failed to get startup task: {}", e))?
            .get()
            .map_err(|e| format!("Failed to get startup task: {}", e))?;

        let state = task
            .State()
            .map_err(|e| format!("Failed to get task state: {}", e))?;

        Ok(matches!(
            state,
            StartupTaskState::Enabled | StartupTaskState::EnabledByPolicy
        ))
    })
    .await
    .map_err(|e| format!("Task join error: {}", e))?
}

/// Set auto-start configuration using Windows StartupTask API
#[tauri::command]
#[cfg(windows)]
pub async fn set_auto_start(enabled: bool) -> CommandResult<bool> {
    tokio::task::spawn_blocking(move || {
        let task_id: windows::core::HSTRING = STARTUP_TASK_ID.into();
        let task = StartupTask::GetAsync(&task_id)
            .map_err(|e| format!("Failed to get startup task: {}", e))?
            .get()
            .map_err(|e| format!("Failed to get startup task: {}", e))?;

        if enabled {
            // Request enable - may prompt user for consent
            let new_state = task
                .RequestEnableAsync()
                .map_err(|e| format!("Failed to request enable: {}", e))?
                .get()
                .map_err(|e| format!("Failed to enable startup task: {}", e))?;

            Ok(matches!(
                new_state,
                StartupTaskState::Enabled | StartupTaskState::EnabledByPolicy
            ))
        } else {
            task.Disable()
                .map_err(|e| format!("Failed to disable startup task: {}", e))?;
            Ok(false)
        }
    })
    .await
    .map_err(|e| format!("Task join error: {}", e))?
}

#[tauri::command]
#[cfg(target_os = "macos")]
pub async fn get_auto_start_enabled() -> CommandResult<bool> {
    cloudreve_file_provider::native::call_async(serde_json::json!({ "kind": "auto_start" }))
        .await.map_err(|e| e.to_string())
}

#[tauri::command]
#[cfg(target_os = "macos")]
pub async fn set_auto_start(enabled: bool) -> CommandResult<bool> {
    cloudreve_file_provider::native::call_async(serde_json::json!({ "kind": "auto_start", "enabled": enabled }))
        .await.map_err(|e| e.to_string())
}

/// Set notification settings for credential expiry
#[tauri::command]
pub async fn set_notify_credential_expired(enabled: bool) -> CommandResult<()> {
    ConfigManager::get()
        .set_notify_credential_expired(enabled)
        .map_err(|e| e.to_string())
}

/// Set notification settings for file conflicts
#[tauri::command]
pub async fn set_notify_file_conflict(enabled: bool) -> CommandResult<()> {
    ConfigManager::get()
        .set_notify_file_conflict(enabled)
        .map_err(|e| e.to_string())
}

/// Set fast popup launch setting
#[tauri::command]
pub async fn set_fast_popup_launch(enabled: bool) -> CommandResult<()> {
    ConfigManager::get()
        .set_fast_popup_launch(enabled)
        .map_err(|e| e.to_string())
}

/// Get all general settings
#[tauri::command]
pub async fn get_general_settings() -> CommandResult<GeneralSettings> {
    let config = ConfigManager::get().get_config();
    Ok(GeneralSettings {
        notify_credential_expired: config.notify_credential_expired,
        notify_file_conflict: config.notify_file_conflict,
        fast_popup_launch: config.fast_popup_launch,
        log_to_file: config.log_to_file,
        log_level: config.log_level.as_str().to_string(),
        log_max_files: config.log_max_files,
        log_dir: ConfigManager::get_log_dir().display().to_string(),
        language: config.language,
    })
}

#[derive(serde::Serialize)]
pub struct GeneralSettings {
    pub notify_credential_expired: bool,
    pub notify_file_conflict: bool,
    pub fast_popup_launch: bool,
    pub log_to_file: bool,
    pub log_level: String,
    pub log_max_files: usize,
    pub log_dir: String,
    pub language: Option<String>,
}

/// Set log to file setting
#[tauri::command]
pub async fn set_log_to_file(enabled: bool) -> CommandResult<()> {
    ConfigManager::get()
        .set_log_to_file(enabled)
        .map_err(|e| e.to_string())
}

/// Set log level setting
#[tauri::command]
pub async fn set_log_level(level: String) -> CommandResult<()> {
    let log_level = LogLevel::from_str(&level);

    // Update config (requires restart to take effect)
    ConfigManager::get()
        .set_log_level(log_level)
        .map_err(|e| e.to_string())
}

/// Set max log files setting
#[tauri::command]
pub async fn set_log_max_files(max_files: usize) -> CommandResult<()> {
    ConfigManager::get()
        .set_log_max_files(max_files)
        .map_err(|e| e.to_string())
}

/// Set language setting and update rust_i18n locale
#[tauri::command]
pub async fn set_language(app: AppHandle, language: Option<String>) -> CommandResult<()> {
    // Update the config
    ConfigManager::get()
        .set_language(language.clone())
        .map_err(|e| e.to_string())?;

    // Update rust_i18n locale
    let locale = language.unwrap_or_else(|| {
        sys_locale::get_locale().unwrap_or_else(|| String::from("en-US"))
    });
    rust_i18n::set_locale(&locale);

    // Close main window to force reload with new language
     // Check if window already exists
    if let Some(window) = app.get_webview_window("main_popup") {
        let _ = window.close();
        let _ = window.destroy();
    }

    Ok(())
}

/// Open the log folder in file explorer
#[tauri::command]
pub async fn open_log_folder() -> CommandResult<()> {
    let log_dir = ConfigManager::get_log_dir();

    // Create the directory if it doesn't exist
    if !log_dir.exists() {
        std::fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
    }

    #[cfg(windows)]
    showfile::show_path_in_file_manager(format!("{}\\", log_dir.display()));
    #[cfg(target_os = "macos")]
    showfile::show_path_in_file_manager(log_dir);
    Ok(())
}
