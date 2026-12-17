//! The icon in the notification area (desktops only): open the window, let
//! phones on this Wi-Fi open PocketCloud, start with the system, quit.

use crate::{shared, WINDOW};
use pocketcloud_app::{AppSettings, Running, Tuning};
use std::sync::atomic::Ordering;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_autostart::ManagerExt;

/// Tray menu items that change.
pub(crate) struct TrayItems {
    share: CheckMenuItem<Wry>,
    phones: MenuItem<Wry>,
    autostart: CheckMenuItem<Wry>,
}

/// Stop everything, then end the app.
async fn quit(app: AppHandle) {
    let desktop = shared(&app);
    desktop.quitting.store(true, Ordering::SeqCst);
    if let Some(running) = desktop.running.lock().await.take() {
        if let Err(e) = running.stop().await {
            tracing::warn!("stopping: {e:#}");
        }
    }
    app.exit(0);
}

/// Turn sharing the web interface with phones on this network on or off,
/// which restarts what runs.
async fn set_sharing(app: AppHandle, share: bool) {
    let desktop = shared(&app);
    let result = async {
        let mut settings = AppSettings::load(&desktop.dirs)?;
        settings.share_on_network = share;
        settings.save(&desktop.dirs)?;
        let mut running = desktop.running.lock().await;
        if let Some(old) = running.take() {
            old.stop().await?;
            *running = Some(Running::start(desktop.dirs.clone(), Tuning::default()).await?);
        }
        refresh(&app, running.as_ref());
        anyhow::Ok(running.as_ref().map(|r| r.web_url.clone()))
    }
    .await;
    match result {
        // The window's address changes with the restart.
        Ok(Some(url)) => {
            if let Some(window) = app.get_webview_window(WINDOW) {
                if let Ok(url) = url.parse() {
                    let _ = window.navigate(url);
                }
            }
        }
        Ok(None) => {}
        Err(e) => crate::problem(&app, e),
    }
}

// ---------- the window ----------

// ---------- the tray ----------

pub(crate) fn build(app: &AppHandle) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Open PocketCloud", true, None::<&str>)?;
    let share = CheckMenuItem::with_id(
        app,
        "share",
        "Let phones on this Wi-Fi open PocketCloud",
        true,
        false,
        None::<&str>,
    )?;
    let phones = MenuItem::with_id(app, "phones", "Phones: not shared", false, None::<&str>)?;
    let autostart = CheckMenuItem::with_id(
        app,
        "autostart",
        "Start with Windows",
        true,
        app.autolaunch().is_enabled().unwrap_or(false),
        None::<&str>,
    )?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit PocketCloud", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &open,
            &PredefinedMenuItem::separator(app)?,
            &share,
            &phones,
            &autostart,
            &PredefinedMenuItem::separator(app)?,
            &quit_item,
        ],
    )?;
    *shared(app).tray.lock().unwrap() = Some(TrayItems {
        share,
        phones,
        autostart,
    });
    TrayIconBuilder::with_id("pocketcloud")
        .icon(app.default_window_icon().cloned().expect("the app has an icon"))
        .tooltip("PocketCloud")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| {
            let app = app.clone();
            match event.id().as_ref() {
                "open" => {
                    tauri::async_runtime::spawn(async move { crate::show(&app).await });
                }
                "share" => {
                    let share = AppSettings::load(&shared(&app).dirs)
                        .map(|s| !s.share_on_network)
                        .unwrap_or(false);
                    tauri::async_runtime::spawn(set_sharing(app, share));
                }
                "autostart" => {
                    let launcher = app.autolaunch();
                    let on = launcher.is_enabled().unwrap_or(false);
                    let _ = if on { launcher.disable() } else { launcher.enable() };
                    refresh_autostart(&app);
                }
                "quit" => {
                    tauri::async_runtime::spawn(quit(app));
                }
                _ => {}
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let tauri::tray::TrayIconEvent::Click {
                button: tauri::tray::MouseButton::Left,
                button_state: tauri::tray::MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle().clone();
                tauri::async_runtime::spawn(async move { crate::show(&app).await });
            }
        })
        .build(app)?;
    Ok(())
}

/// Bring the tray menu up to date with what runs.
pub(crate) fn refresh(app: &AppHandle, running: Option<&Running>) {
    let desktop = shared(app);
    let tray = desktop.tray.lock().unwrap();
    let Some(items) = tray.as_ref() else { return };
    let shared = running.and_then(|r| r.shared_at);
    let _ = items.share.set_checked(shared.is_some());
    let text = match (shared, pocketcloud_app::lan_address()) {
        (Some(at), Some(ip)) => format!("Phones: open http://{ip}:{}", at.port()),
        (Some(_), None) => "Phones: this computer isn't on a network".to_string(),
        (None, _) => "Phones: not shared".to_string(),
    };
    let _ = items.phones.set_text(text);
    drop(tray);
    refresh_autostart(app);
}

fn refresh_autostart(app: &AppHandle) {
    let desktop = shared(app);
    let tray = desktop.tray.lock().unwrap();
    if let Some(items) = tray.as_ref() {
        let _ = items
            .autostart
            .set_checked(app.autolaunch().is_enabled().unwrap_or(false));
    }
}
