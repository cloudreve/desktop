#[cfg(target_os = "macos")]
use anyhow::Context;
use anyhow::Result;
use cloudreve_sync::ConfigManager;
#[cfg(target_os = "macos")]
use std::sync::OnceLock;
use tauri::{
    tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconEvent},
    AppHandle, Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent,
};
#[cfg(not(target_os = "macos"))]
use tauri_plugin_positioner::{Position, WindowExt};

pub const TRAY_ID: &str = "cloudreve-tray";
const WINDOW_ID: &str = "main_popup";
#[cfg(target_os = "macos")]
static POPUP_APP: OnceLock<AppHandle> = OnceLock::new();

#[cfg(target_os = "macos")]
extern "C" fn dismiss_popup(reason: u32) {
    tracing::debug!(target: "main_popup", reason, "Native popup dismissal");
    if let Some(window) = POPUP_APP
        .get()
        .and_then(|app| app.get_webview_window(WINDOW_ID))
    {
        report(window.close().map_err(Into::into));
    }
}

pub fn show(app: &AppHandle, centered: bool) {
    #[cfg(target_os = "macos")]
    {
        let handle = app.clone();
        if let Err(error) = app.run_on_main_thread(move || report(show_on_main(&handle, centered)))
        {
            report(Err(error.into()));
        }
    }
    #[cfg(not(target_os = "macos"))]
    report(show_on_main(app, centered));
}

fn report(result: Result<()>) {
    if let Err(error) = result {
        tracing::error!(target: "main_popup", error = %format!("{error:#}"), "Popup operation failed");
    }
}

pub fn handle_tray_event(tray: &TrayIcon, event: TrayIconEvent) {
    #[cfg(target_os = "macos")]
    {
        let handle = tray.app_handle().clone();
        let tray = tray.clone();
        if let Err(error) = handle.run_on_main_thread(move || {
            report(handle_mac_tray_event(&tray, event));
        }) {
            report(Err(error.into()));
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        tauri_plugin_positioner::on_tray_event(tray.app_handle(), &event);
        if matches!(
            event,
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
        ) {
            show(tray.app_handle(), false);
        }
    }
}

#[cfg(target_os = "macos")]
fn native_tray_pointer(app: &AppHandle) -> Result<usize> {
    app.tray_by_id(TRAY_ID)
        .context("Tray icon is unavailable")?
        .with_inner_tray_icon(|tray| {
            tray.ns_status_item()
                .map(|item| &*item as *const _ as usize)
        })?
        .context("Native status item is unavailable")
}

#[cfg(target_os = "macos")]
fn handle_mac_tray_event(tray: &TrayIcon, event: TrayIconEvent) -> Result<()> {
    let toggling = matches!(
        event,
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        }
    );
    if toggling {
        if let Some(window) = tray.app_handle().get_webview_window(WINDOW_ID) {
            let visible_here: bool = cloudreve_file_provider::native::call(serde_json::json!({
                "kind": "popup_visible_here", "window": window.ns_window()? as usize,
            }))?;
            if visible_here {
                window.close()?;
                return Ok(());
            }
            window.hide()?;
        }
    }
    if toggling {
        show_on_main(tray.app_handle(), false)?;
    }
    Ok(())
}

fn show_on_main(app: &AppHandle, centered: bool) -> Result<()> {
    #[cfg(target_os = "macos")]
    POPUP_APP.get_or_init(|| app.clone());
    #[cfg(target_os = "macos")]
    let _ = centered;
    let window = if let Some(window) = app.get_webview_window(WINDOW_ID) {
        window
    } else {
        let builder = WebviewWindowBuilder::new(
            app,
            WINDOW_ID,
            WebviewUrl::App(crate::commands::get_url_with_lang("index.html/#/popup").into()),
        )
        .title("Cloudreve")
        .inner_size(370.0, 530.0)
        .resizable(false)
        .visible(false)
        .decorations(false)
        .skip_taskbar(true)
        .minimizable(false);
        #[cfg(target_os = "macos")]
        let builder = builder
            .focused(false)
            .transparent(true)
            .shadow(true)
            .accept_first_mouse(true);
        let window = builder.build()?;
        let handle = window.clone();
        window.on_window_event(move |event| match event {
            WindowEvent::CloseRequested { api, .. } => {
                #[cfg(target_os = "macos")]
                report((|| {
                    cloudreve_file_provider::native::call::<bool>(serde_json::json!({
                        "kind": "popup_close", "window": handle.ns_window()? as usize,
                    }))?;
                    Ok(())
                })());
                if ConfigManager::get().fast_popup_launch() {
                    api.prevent_close();
                    report(handle.hide().map_err(Into::into));
                }
            }
            _ => {}
        });
        window
    };

    #[cfg(target_os = "macos")]
    cloudreve_file_provider::native::call::<bool>(serde_json::json!({
        "kind": "popup_configure",
        "window": window.ns_window()? as usize,
        "dismiss_callback": dismiss_popup as *const () as usize,
    }))?;
    #[cfg(not(target_os = "macos"))]
    window.move_window(if centered {
        Position::Center
    } else {
        Position::TrayCenter
    })?;
    #[cfg(target_os = "macos")]
    cloudreve_file_provider::native::call::<bool>(serde_json::json!({
        "kind": "popup_present", "window": window.ns_window()? as usize,
        "tray": native_tray_pointer(app)?,
    }))?;
    #[cfg(target_os = "macos")]
    {
        let details: serde_json::Value =
            cloudreve_file_provider::native::call(serde_json::json!({
                "kind": "popup_state", "window": window.ns_window()? as usize,
            }))?;
        tracing::debug!(target: "main_popup", %details, "Presented native popup");
    }
    #[cfg(not(target_os = "macos"))]
    {
        window.show()?;
        window.unminimize()?;
        window.set_focus()?;
    }
    Ok(())
}
