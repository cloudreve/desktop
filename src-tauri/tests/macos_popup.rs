#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    use anyhow::{ensure, Context, Result};
    use cloudreve_file_provider::native;
    use serde_json::json;
    use std::{sync::mpsc, time::Duration};
    use tauri::{tray::TrayIconBuilder, Manager, WebviewUrl, WebviewWindowBuilder};

    if std::env::var_os("CLOUDREVE_RUN_NATIVE_UI_TESTS").is_none() {
        println!("Set CLOUDREVE_RUN_NATIVE_UI_TESTS=1 to run the macOS popover integration test.");
        return;
    }

    extern "C" fn dismissed(_: u32) {}

    let (plugin_done_tx, plugin_done_rx) = mpsc::sync_channel::<Result<()>>(1);
    let plugin_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let plugin_flag = plugin_ran.clone();
    let plugin = tauri::plugin::Builder::<tauri::Wry, ()>::new("deadlock-regression")
        .on_event(move |app, event| {
            // Runs while `app_manager.plugins` is locked on the main thread (same lock
            // held during `deep_link().on_open_url`). Creating a window directly here
            // self-deadlocks; `defer_to_main` must schedule it after the lock releases.
            if matches!(event, tauri::RunEvent::Ready)
                && !plugin_flag.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let tx = plugin_done_tx.clone();
                app_lib::defer_to_main(app, move |app| {
                    let result = (|| -> Result<()> {
                        let window = WebviewWindowBuilder::new(
                            &app,
                            "plugin-deferred-window",
                            WebviewUrl::External("about:blank".parse()?),
                        )
                        .visible(false)
                        .build()?;
                        window.destroy()?;
                        Ok(())
                    })();
                    let _ = tx.send(result);
                });
            }
        })
        .build();

    let mut context = tauri::generate_context!();
    context.config_mut().app.windows.clear();
    tauri::Builder::default()
        .plugin(plugin)
        .setup(|app| {
            let tray = TrayIconBuilder::with_id("popup-test")
                .icon(app.default_window_icon().context("Missing test icon")?.clone())
                .tooltip("Cloudreve popup regression test")
                .build(app)?;
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                let result = (|| -> Result<()> {
                    plugin_done_rx
                        .recv_timeout(Duration::from_secs(10))
                        .context("Deferred window creation from plugin callback deadlocked or timed out")??;
                    use base64::Engine;
                    let icon: String = native::call(json!({
                        "kind": "file_type_icon", "name": "nonexistent-file.pdf", "size": 64,
                    }))?;
                    let bytes = base64::engine::general_purpose::STANDARD.decode(icon)?;
                    ensure!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "System type icon is not a PNG");
                    for _ in 0..3 {
                        for phase in 0..6 {
                            let (tx, rx) = mpsc::sync_channel(1);
                            let app = handle.clone();
                            let tray = tray.clone();
                            handle.run_on_main_thread(move || {
                                let result = (|| -> Result<()> {
                                    if phase == 0 {
                                        WebviewWindowBuilder::new(
                                            &app, "popup-test", WebviewUrl::External("about:blank".parse()?),
                                        )
                                        .visible(false).focused(false).decorations(false)
                                        .inner_size(370.0, 530.0).build()?;
                                    }
                                    let window = app.get_webview_window("popup-test").context("Missing host")?;
                                    let host = window.ns_window()? as usize;
                                    native::call::<bool>(json!({
                                        "kind": "popup_configure", "window": host,
                                        "dismiss_callback": dismissed as *const () as usize,
                                    }))?;
                                    // This exact call used to panic after popup_configure cleared contentView.
                                    ensure!(window.ns_window()? as usize == host, "Native host identity changed");
                                    if matches!(phase, 1 | 3) {
                                        let status = tray.with_inner_tray_icon(|tray| {
                                            tray.ns_status_item().map(|item| &*item as *const _ as usize)
                                        })?.context("Missing status item")?;
                                        native::call::<bool>(json!({
                                            "kind": "popup_present", "window": host, "tray": status,
                                        }))?;
                                        ensure!(window.ns_window()? as usize == host, "Popover replaced the native host");
                                        let state: serde_json::Value = native::call(json!({
                                            "kind": "popup_state", "window": window.ns_window()? as usize,
                                        }))?;
                                        ensure!(state["visible"] == true, "Popover did not appear");
                                        ensure!(!window.is_visible()?, "Tauri host became visible");
                                        window.eval("document.body.innerText = 'Cloudreve popover regression';")?;
                                    } else if matches!(phase, 2 | 4) {
                                        native::call::<bool>(json!({ "kind": "popup_close", "window": host }))?;
                                        ensure!(window.ns_window()? as usize == host, "Host was lost on dismissal");
                                    } else if phase == 5 {
                                        window.destroy()?;
                                    }
                                    Ok(())
                                })();
                                let _ = tx.send(result);
                            })?;
                            rx.recv_timeout(Duration::from_secs(10))??;
                            std::thread::sleep(Duration::from_millis(150));
                        }
                    }
                    Ok(())
                })();
                match result {
                    Ok(()) => {
                        println!("Tauri native handles survive repeated popover show/close/destroy/recreate.");
                        handle.exit(0);
                    }
                    Err(error) => {
                        eprintln!("Popover integration failed: {error:#}");
                        handle.exit(1);
                    }
                }
            });
            Ok(())
        })
        .build(context)
        .expect("Cannot build native popup regression")
        .run(|_, event| {
            if let tauri::RunEvent::ExitRequested { api, code: None, .. } = event {
                api.prevent_exit();
            }
        });
}
