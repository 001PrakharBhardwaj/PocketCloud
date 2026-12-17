//! The icon in the notification area (desktops only): open the window, let
//! phones on this Wi-Fi open PocketCloud, open it from anywhere with
//! Tailscale, start with the system, quit.

use crate::{shared, WINDOW};
use pocketcloud_app::tailscale::{self, ProblemKind, Tailscale, TailscaleProblem};
use pocketcloud_app::{AppSettings, Running, Tuning};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_autostart::ManagerExt;

/// Tray menu items that change.
pub(crate) struct TrayItems {
    share: CheckMenuItem<Wry>,
    phones: MenuItem<Wry>,
    tailscale: CheckMenuItem<Wry>,
    anywhere: MenuItem<Wry>,
    autostart: CheckMenuItem<Wry>,
}

/// How opening PocketCloud from anywhere (Tailscale) is going.
#[derive(Debug, Clone)]
pub(crate) enum Anywhere {
    Off,
    Asking,
    /// Open at this address.
    On(String),
    /// Being turned on (`true`) or off didn't work, or it's on and doesn't
    /// work: why.
    Problem(TailscaleProblem, bool),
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

// ---------- Tailscale ----------

/// Turn opening PocketCloud from anywhere with Tailscale on or off. Says why
/// on a page if it doesn't work. Whether it did what was asked.
pub(crate) async fn set_tailscale(app: AppHandle, on: bool) -> bool {
    let desktop = shared(&app);
    set_anywhere(&app, Anywhere::Asking);
    let result = match on {
        true => turn_on(&app).await.map(Anywhere::On),
        false => tailscale::turn_off(desktop.dirs.clone(), Tailscale::find().ok())
            .await
            .map(|()| Anywhere::Off),
    };
    let worked = result.is_ok();
    match result {
        Ok(now) => set_anywhere(&app, now),
        Err(problem) => {
            tracing::warn!("Tailscale: {problem}");
            set_anywhere(&app, Anywhere::Problem(problem, on));
            crate::open_page(&app, "tailscale.html");
        }
    }
    worked
}

async fn turn_on(app: &AppHandle) -> Result<String, TailscaleProblem> {
    let desktop = shared(app);
    let port = desktop.running.lock().await.as_ref().map(|r| r.web_port);
    let Some(port) = port else {
        return Err(TailscaleProblem {
            kind: ProblemKind::Failed,
            message: "PocketCloud isn't running on this computer right now. Start it (Open \
                      PocketCloud), then try again."
                .into(),
            link: None,
        });
    };
    tailscale::turn_on(desktop.dirs.clone(), port, Tailscale::find()?).await
}

/// At start: if PocketCloud is to be opened from anywhere, make sure it is
/// (Tailscale keeps what it shares, but its port or Tailscale may have
/// changed). Tailscale may still be starting with the computer: then this
/// keeps trying for a while. Shows problems in the menu only.
pub(crate) async fn check_tailscale(app: AppHandle) {
    let desktop = shared(&app);
    for _ in 0..20 {
        if !AppSettings::load(&desktop.dirs).is_ok_and(|s| s.tailscale) {
            return;
        }
        match turn_on(&app).await {
            Ok(address) => return set_anywhere(&app, Anywhere::On(address)),
            Err(problem) => {
                let waiting = matches!(
                    problem.kind,
                    ProblemKind::NotRunning | ProblemKind::Stopped | ProblemKind::TimedOut
                );
                tracing::warn!("Tailscale: {problem}");
                set_anywhere(&app, Anywhere::Problem(problem, true));
                if !waiting {
                    return;
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
        // The user turned it on or off meanwhile: that answer counts.
        if !matches!(*desktop.anywhere.lock().unwrap(), Anywhere::Problem(..)) {
            return;
        }
    }
}

fn set_anywhere(app: &AppHandle, now: Anywhere) {
    *shared(app).anywhere.lock().unwrap() = now;
    refresh_anywhere(app);
}

/// Open an address in the system's web browser.
pub(crate) fn open_in_browser(url: &str) {
    if !url.starts_with("https://") {
        return;
    }
    let mut command = if cfg!(windows) {
        let mut c = std::process::Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else {
        std::process::Command::new("xdg-open")
    };
    if let Err(e) = command.arg(url).spawn() {
        tracing::warn!("couldn't open {url}: {e}");
    }
}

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
    let tailscale = CheckMenuItem::with_id(
        app,
        "tailscale",
        "Open from anywhere with Tailscale",
        true,
        false,
        None::<&str>,
    )?;
    let anywhere = MenuItem::with_id(app, "anywhere", "Anywhere: off", false, None::<&str>)?;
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
            &PredefinedMenuItem::separator(app)?,
            &tailscale,
            &anywhere,
            &PredefinedMenuItem::separator(app)?,
            &autostart,
            &PredefinedMenuItem::separator(app)?,
            &quit_item,
        ],
    )?;
    *shared(app).tray.lock().unwrap() = Some(TrayItems {
        share,
        phones,
        tailscale,
        anywhere,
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
                "tailscale" => {
                    let on = AppSettings::load(&shared(&app).dirs)
                        .map(|s| !s.tailscale)
                        .unwrap_or(true);
                    tauri::async_runtime::spawn(async move {
                        set_tailscale(app, on).await;
                    });
                }
                "anywhere" => {
                    let now = shared(&app).anywhere.lock().unwrap().clone();
                    match now {
                        Anywhere::On(address) => open_in_browser(&address),
                        Anywhere::Problem(..) => crate::open_page(&app, "tailscale.html"),
                        Anywhere::Off | Anywhere::Asking => {}
                    }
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
    refresh_anywhere(app);
    refresh_autostart(app);
}

fn refresh_anywhere(app: &AppHandle) {
    let desktop = shared(app);
    let tray = desktop.tray.lock().unwrap();
    let Some(items) = tray.as_ref() else { return };
    let on = AppSettings::load(&desktop.dirs).is_ok_and(|s| s.tailscale);
    let now = desktop.anywhere.lock().unwrap().clone();
    let (text, clickable) = match now {
        Anywhere::Off => ("Anywhere: off".to_string(), false),
        Anywhere::Asking => ("Anywhere: asking Tailscale…".to_string(), false),
        Anywhere::On(address) => (format!("Anywhere: open {address}"), true),
        Anywhere::Problem(..) => ("Anywhere: not working, click to see why".to_string(), true),
    };
    let _ = items.tailscale.set_checked(on);
    let _ = items.anywhere.set_text(text);
    let _ = items.anywhere.set_enabled(clickable);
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
