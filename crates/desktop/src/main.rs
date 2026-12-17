//! PocketCloud for Windows (and other desktops): runs the coordinator (on the
//! computer that has the cloud), the storage node and the web interface in
//! the background, with an icon in the notification area.
//!
//! The window shows the web interface the gateway serves on this computer.
//! Only the first-run pages bundled with the app (`ui/`) can call into the
//! app; the web interface is an ordinary web page to it.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use pocketcloud_app::{AppDirs, AppSettings, Joining, NewCloud, Running, Tuning};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, WindowEvent, Wry};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

/// Started by Windows at sign-in: stay in the notification area.
const HIDDEN_ARG: &str = "--hidden";
const WINDOW: &str = "main";
/// Where to keep everything, instead of the usual app data folder.
const DATA_VAR: &str = "POCKETCLOUD_DATA";

struct Desktop {
    /// Held for as long as the app runs.
    _lock: pocketcloud_app::AppLock,
    dirs: AppDirs,
    running: tokio::sync::Mutex<Option<Running>>,
    /// Why a first-run or problem page is shown, for it to say.
    notice: Mutex<Option<String>>,
    /// Set once the user chose Quit: windows may close and the app may end.
    quitting: AtomicBool,
    tray: Mutex<Option<TrayItems>>,
}

/// Tray menu items that change.
struct TrayItems {
    share: CheckMenuItem<Wry>,
    phones: MenuItem<Wry>,
    autostart: CheckMenuItem<Wry>,
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // Opened again: show the one that runs.
            let app = app.clone();
            tauri::async_runtime::spawn(async move { show(&app).await });
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec![HIDDEN_ARG]),
        ))
        .invoke_handler(tauri::generate_handler![
            create_cloud,
            join_cloud,
            setup_notice,
            start_again
        ])
        .setup(|app| {
            // `POCKETCLOUD_DATA` puts everything in another folder (a portable
            // copy, or a check that sets up its own).
            let root = match std::env::var_os(DATA_VAR) {
                Some(folder) if !folder.is_empty() => std::path::PathBuf::from(folder),
                _ => app.path().app_local_data_dir()?,
            };
            let dirs = AppDirs::new(root);
            // Another copy runs (and was asked to show itself, where the
            // single-instance plugin works): never run a second one.
            let lock = match dirs.lock() {
                Ok(lock) => lock,
                Err(_) => std::process::exit(0),
            };
            start_logging(&dirs);
            app.manage(Desktop {
                _lock: lock,
                dirs: dirs.clone(),
                running: tokio::sync::Mutex::new(None),
                notice: Mutex::new(None),
                quitting: AtomicBool::new(false),
                tray: Mutex::new(None),
            });
            build_tray(app.handle())?;
            let handle = app.handle().clone();
            let visible = !std::env::args().any(|a| a == HIDDEN_ARG);
            tauri::async_runtime::spawn(async move {
                if dirs.is_set_up() {
                    if let Err(e) = start(&handle).await {
                        problem(&handle, e);
                    } else if visible {
                        show(&handle).await;
                    }
                } else {
                    open_page(&handle, "index.html");
                }
                watch(handle).await;
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps PocketCloud running in the background.
            if let WindowEvent::CloseRequested { api, .. } = event {
                let quitting = window.state::<Desktop>().quitting.load(Ordering::SeqCst);
                if !quitting {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("PocketCloud couldn't start")
        .run(|app, event| {
            if let RunEvent::ExitRequested { api, code, .. } = event {
                // Only Quit ends the app; not closing its last window.
                if code.is_none() && !app.state::<Desktop>().quitting.load(Ordering::SeqCst) {
                    api.prevent_exit();
                }
            }
        });
}

// ---------- the first-run and problem pages ----------

fn platform() -> String {
    std::env::consts::OS.to_string()
}

#[tauri::command]
async fn create_cloud(
    app: AppHandle,
    email: String,
    password: String,
    name: String,
    quota: String,
) -> Result<(), String> {
    let desktop = app.state::<Desktop>();
    let mut running = desktop.running.lock().await;
    if running.is_some() {
        return Err("PocketCloud is already running here.".into());
    }
    let new = NewCloud {
        email,
        password,
        device_name: name,
        platform: platform(),
        quota,
    };
    let started = pocketcloud_app::create_cloud(desktop.dirs.clone(), new, Tuning::default())
        .await
        .map_err(|e| sentence(&e))?;
    set_up(&app, started, &mut running);
    Ok(())
}

#[tauri::command]
async fn join_cloud(app: AppHandle, link: String, name: String, quota: String) -> Result<(), String> {
    let desktop = app.state::<Desktop>();
    let mut running = desktop.running.lock().await;
    if running.is_some() {
        return Err("PocketCloud is already running here.".into());
    }
    let joining = Joining {
        invitation: link,
        device_name: name,
        platform: platform(),
        quota,
    };
    let started = pocketcloud_app::join_cloud(desktop.dirs.clone(), joining, Tuning::default())
        .await
        .map_err(|e| sentence(&e))?;
    set_up(&app, started, &mut running);
    Ok(())
}

/// Just set up: start with Windows from now on (it can be turned off in the
/// tray menu), and show the cloud.
fn set_up(app: &AppHandle, started: Running, running: &mut Option<Running>) {
    if let Err(e) = app.autolaunch().enable() {
        tracing::warn!("couldn't make PocketCloud start with Windows: {e}");
    }
    let url = started.web_url.clone();
    *running = Some(started);
    *app.state::<Desktop>().notice.lock().unwrap() = None;
    show_url(app, &url);
    refresh_tray(app, running.as_ref());
}

/// Why the current page is shown, if there's something to say.
#[tauri::command]
fn setup_notice(app: AppHandle) -> Option<String> {
    app.state::<Desktop>().notice.lock().unwrap().clone()
}

/// Try starting again after a problem.
#[tauri::command]
async fn start_again(app: AppHandle) -> Result<(), String> {
    start(&app).await.map_err(|e| sentence(&e))?;
    show(&app).await;
    Ok(())
}

/// An error as a sentence for the user.
fn sentence(e: &anyhow::Error) -> String {
    let text = format!("{e:#}");
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => {
            let text = format!("{}{}", first.to_uppercase(), chars.as_str());
            if text.ends_with('.') {
                text
            } else {
                format!("{text}.")
            }
        }
        None => text,
    }
}

// ---------- running ----------

/// Start everything for a device that is set up.
async fn start(app: &AppHandle) -> anyhow::Result<()> {
    let desktop = app.state::<Desktop>();
    let mut running = desktop.running.lock().await;
    if running.is_none() {
        *running = Some(Running::start(desktop.dirs.clone(), Tuning::default()).await?);
    }
    *desktop.notice.lock().unwrap() = None;
    refresh_tray(app, running.as_ref());
    Ok(())
}

/// Couldn't start: say why, in the window.
fn problem(app: &AppHandle, e: anyhow::Error) {
    tracing::warn!("PocketCloud couldn't start: {e:#}");
    *app.state::<Desktop>().notice.lock().unwrap() = Some(sentence(&e));
    open_page(app, "problem.html");
}

/// Notice when this device leaves the cloud (removed from another device):
/// stop, and offer to set it up again.
async fn watch(app: AppHandle) {
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let desktop = app.state::<Desktop>();
        let ended = {
            let mut running = desktop.running.lock().await;
            match running.as_ref().and_then(|r| r.node_ended()) {
                Some(why) => {
                    let stopped = running.take().expect("running");
                    let _ = stopped.stop().await;
                    refresh_tray(&app, None);
                    Some(why)
                }
                None => None,
            }
        };
        if let Some(why) = ended {
            let page = match desktop.dirs.is_set_up() {
                true => "problem.html",
                false => "index.html",
            };
            *desktop.notice.lock().unwrap() = Some(sentence(&anyhow::anyhow!(why)));
            open_page(&app, page);
        }
    }
}

/// Stop everything, then end the app.
async fn quit(app: AppHandle) {
    let desktop = app.state::<Desktop>();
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
    let desktop = app.state::<Desktop>();
    let result = async {
        let mut settings = AppSettings::load(&desktop.dirs)?;
        settings.share_on_network = share;
        settings.save(&desktop.dirs)?;
        let mut running = desktop.running.lock().await;
        if let Some(old) = running.take() {
            old.stop().await?;
            *running = Some(Running::start(desktop.dirs.clone(), Tuning::default()).await?);
        }
        refresh_tray(&app, running.as_ref());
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
        Err(e) => problem(&app, e),
    }
}

// ---------- the window ----------

/// Show the window: the cloud if it runs, else the page that explains.
async fn show(app: &AppHandle) {
    let url = {
        let desktop = app.state::<Desktop>();
        let running = desktop.running.lock().await;
        running.as_ref().map(|r| r.web_url.clone())
    };
    match url {
        Some(url) => show_url(app, &url),
        None => match app.get_webview_window(WINDOW) {
            Some(window) => {
                let _ = window.show();
                let _ = window.set_focus();
            }
            None => open_page(app, "index.html"),
        },
    }
}

/// Show the web interface at `url` in the window.
fn show_url(app: &AppHandle, url: &str) {
    let Ok(parsed) = url.parse() else { return };
    match app.get_webview_window(WINDOW) {
        Some(window) => {
            let _ = window.navigate(parsed);
            let _ = window.show();
            let _ = window.set_focus();
        }
        None => build_window(app, WebviewUrl::External(parsed)),
    }
}

/// Show one of the app's own pages (a fresh window, so nothing of the web
/// interface stays around it).
fn open_page(app: &AppHandle, page: &str) {
    if let Some(window) = app.get_webview_window(WINDOW) {
        let _ = window.destroy();
    }
    build_window(app, WebviewUrl::App(page.into()));
}

fn build_window(app: &AppHandle, url: WebviewUrl) {
    let built = WebviewWindowBuilder::new(app, WINDOW, url)
        .title("PocketCloud")
        .inner_size(1100.0, 760.0)
        .min_inner_size(380.0, 520.0)
        .build();
    if let Err(e) = built {
        tracing::error!("couldn't open the window: {e}");
    }
}

// ---------- the tray ----------

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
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
    *app.state::<Desktop>().tray.lock().unwrap() = Some(TrayItems {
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
                    tauri::async_runtime::spawn(async move { show(&app).await });
                }
                "share" => {
                    let share = AppSettings::load(&app.state::<Desktop>().dirs)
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
                tauri::async_runtime::spawn(async move { show(&app).await });
            }
        })
        .build(app)?;
    Ok(())
}

/// Bring the tray menu up to date with what runs.
fn refresh_tray(app: &AppHandle, running: Option<&Running>) {
    let desktop = app.state::<Desktop>();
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
    let desktop = app.state::<Desktop>();
    let tray = desktop.tray.lock().unwrap();
    if let Some(items) = tray.as_ref() {
        let _ = items
            .autostart
            .set_checked(app.autolaunch().is_enabled().unwrap_or(false));
    }
}

// ---------- logging ----------

/// Write what happens to `logs/pocketcloud.log` in the app's folder (a
/// windowed app has nowhere else to say it). A log that grew large starts over.
fn start_logging(dirs: &AppDirs) {
    let dir = dirs.root.join("logs");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("pocketcloud.log");
    let large = std::fs::metadata(&path).is_ok_and(|m| m.len() > 10 * 1024 * 1024);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(!large)
        .write(true)
        .truncate(large)
        .open(&path);
    let Ok(file) = file else { return };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| pocketcloud_net::DEFAULT_LOG_FILTER.into());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(Mutex::new(file))
        .try_init();
}
