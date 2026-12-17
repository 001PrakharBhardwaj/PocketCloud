//! The PocketCloud app, for Windows (and other desktops) and Android: runs
//! the coordinator (on the device that has the cloud), the storage node and
//! the web interface, and shows the web interface in its window.
//!
//! On a desktop it runs in the background with an icon in the notification
//! area. On Android the app's foreground service (see `gen/android`) keeps it
//! running while its screen is closed; the app's state is kept once per
//! process, because Android can close and reopen the screen while the
//! process goes on.
//!
//! Only the first-run pages bundled with the app (`ui/`) can call into it;
//! the web interface is an ordinary web page to it.

use pocketcloud_app::{AppDirs, Joining, NewCloud, Running, Tuning};
#[cfg(desktop)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

#[cfg(desktop)]
mod tray;

const WINDOW: &str = "main";
/// Where to keep everything, instead of the usual app data folder.
const DATA_VAR: &str = "POCKETCLOUD_DATA";
/// Started by the system at sign-in: stay in the background.
#[cfg(desktop)]
const HIDDEN_ARG: &str = "--hidden";

/// What the app knows, once per process.
pub(crate) struct Shared {
    /// Held for as long as the process runs: no second copy on one folder.
    _lock: pocketcloud_app::AppLock,
    pub(crate) dirs: AppDirs,
    pub(crate) running: tokio::sync::Mutex<Option<Running>>,
    /// Why a first-run or problem page is shown, for it to say.
    notice: Mutex<Option<String>>,
    /// Set once the user chose Quit: windows may close and the app may end.
    #[cfg(desktop)]
    pub(crate) quitting: AtomicBool,
    /// The app as it is now (Android can make a new one for the same process).
    app: Mutex<Option<AppHandle>>,
    #[cfg(desktop)]
    pub(crate) tray: Mutex<Option<tray::TrayItems>>,
    /// How opening PocketCloud from anywhere (Tailscale) is going.
    #[cfg(desktop)]
    pub(crate) anywhere: Mutex<tray::Anywhere>,
}

static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

/// The app's folder, inside the system's data folder for the app.
fn app_root(system: std::path::PathBuf) -> std::path::PathBuf {
    if cfg!(target_os = "android") {
        // The app's private data folder, which Android also hands the service.
        system.join("pocketcloud")
    } else {
        system
    }
}

/// The app's state for this process, made now if it's the first time (then
/// `true`). Fails if another process holds the folder.
fn shared_for(root: std::path::PathBuf) -> anyhow::Result<(Arc<Shared>, bool)> {
    static MAKING: Mutex<()> = Mutex::new(());
    let _one_at_a_time = MAKING.lock().unwrap();
    if let Some(state) = SHARED.get() {
        return Ok((state.clone(), false));
    }
    let dirs = AppDirs::new(root);
    let lock = dirs.lock()?;
    start_logging(&dirs);
    let state = Arc::new(Shared {
        _lock: lock,
        dirs,
        running: tokio::sync::Mutex::new(None),
        notice: Mutex::new(None),
        #[cfg(desktop)]
        quitting: AtomicBool::new(false),
        app: Mutex::new(None),
        #[cfg(desktop)]
        tray: Mutex::new(None),
        #[cfg(desktop)]
        anywhere: Mutex::new(tray::Anywhere::Off),
    });
    Ok((SHARED.get_or_init(|| state).clone(), true))
}

/// Android's background service starts PocketCloud this way when the phone
/// starts (or the system restarts the service), before any screen opens.
/// `data_dir` is the app's private data folder. Starting twice is harmless.
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_app_pocketcloud_PocketCloudNative_start(
    mut env: jni::JNIEnv,
    _class: jni::objects::JClass,
    data_dir: jni::objects::JString,
) {
    let Ok(data_dir) = env.get_string(&data_dir) else {
        return;
    };
    let root = app_root(std::path::PathBuf::from(String::from(data_dir)));
    let Ok((state, first)) = shared_for(root) else {
        return;
    };
    if !first {
        return;
    }
    tauri::async_runtime::spawn(async move {
        if state.dirs.is_set_up() {
            if let Err(e) = start_shared(&state).await {
                tracing::warn!("PocketCloud couldn't start: {e:#}");
                *state.notice.lock().unwrap() = Some(sentence(&e));
            }
        }
        watch(state).await;
    });
}

pub(crate) fn shared(app: &AppHandle) -> Arc<Shared> {
    app.state::<Arc<Shared>>().inner().clone()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default();
    #[cfg(desktop)]
    let builder = builder
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // Opened again: show the one that runs.
            let app = app.clone();
            tauri::async_runtime::spawn(async move { show(&app).await });
        }))
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![HIDDEN_ARG]),
        ));
    #[cfg(target_os = "android")]
    let builder = builder.plugin(tauri_plugin_barcode_scanner::init());
    builder
        .invoke_handler(tauri::generate_handler![
            create_cloud,
            join_cloud,
            setup_notice,
            start_again,
            platform,
            tailscale_notice,
            tailscale_open_link,
            tailscale_try_again
        ])
        .setup(|app| {
            // `POCKETCLOUD_DATA` puts everything in another folder (a portable
            // copy, or a check that sets up its own).
            let root = match std::env::var_os(DATA_VAR) {
                Some(folder) if !folder.is_empty() => std::path::PathBuf::from(folder),
                _ => app_root(app.path().app_local_data_dir()?),
            };
            let (state, first) = match shared_for(root) {
                Ok(found) => found,
                // Another copy runs (and was asked to show itself, where the
                // single-instance plugin works): never run a second one.
                Err(_) => std::process::exit(0),
            };
            *state.app.lock().unwrap() = Some(app.handle().clone());
            app.manage(state.clone());
            #[cfg(desktop)]
            tray::build(app.handle())?;
            #[cfg(desktop)]
            let visible = !std::env::args().any(|a| a == HIDDEN_ARG);
            #[cfg(mobile)]
            let visible = true;
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if first && state.dirs.is_set_up() {
                    if let Err(e) = start_shared(&state).await {
                        problem(&handle, e);
                    }
                    #[cfg(desktop)]
                    tray::refresh(&handle, state.running.lock().await.as_ref());
                    #[cfg(desktop)]
                    tauri::async_runtime::spawn(tray::check_tailscale(handle.clone()));
                }
                let running = state.running.lock().await.is_some();
                let notice = state.notice.lock().unwrap().is_some();
                match (state.dirs.is_set_up(), running) {
                    (true, true) if visible => show(&handle).await,
                    (true, true) => {}
                    (true, false) if notice => open_page(&handle, "problem.html"),
                    (true, false) => {}
                    (false, _) => open_page(&handle, "index.html"),
                }
                if first {
                    watch(state).await;
                }
            });
            Ok(())
        })
        .on_window_event(|_window, _event| {
            // Closing the window keeps PocketCloud running in the background.
            #[cfg(desktop)]
            if let tauri::WindowEvent::CloseRequested { api, .. } = _event {
                let quitting = shared(_window.app_handle()).quitting.load(Ordering::SeqCst);
                if !quitting {
                    api.prevent_close();
                    let _ = _window.hide();
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("PocketCloud couldn't start")
        .run(|_app, _event| {
            #[cfg(desktop)]
            if let tauri::RunEvent::ExitRequested { api, code, .. } = _event {
                // Only Quit ends the app; not closing its last window.
                if code.is_none() && !shared(_app).quitting.load(Ordering::SeqCst) {
                    api.prevent_exit();
                }
            }
        });
}

// ---------- the first-run and problem pages ----------

/// The system the app runs on ("windows", "android", ...), for the pages.
#[tauri::command]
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
    let state = shared(&app);
    let mut running = state.running.lock().await;
    if running.is_some() {
        return Err("PocketCloud is already running here.".into());
    }
    let new = NewCloud {
        email,
        password,
        device_name: name,
        platform: std::env::consts::OS.to_string(),
        quota,
    };
    let started = pocketcloud_app::create_cloud(state.dirs.clone(), new, Tuning::default())
        .await
        .map_err(|e| sentence(&e))?;
    set_up(&app, started, &mut running);
    Ok(())
}

#[tauri::command]
async fn join_cloud(app: AppHandle, link: String, name: String, quota: String) -> Result<(), String> {
    let state = shared(&app);
    let mut running = state.running.lock().await;
    if running.is_some() {
        return Err("PocketCloud is already running here.".into());
    }
    let joining = Joining {
        invitation: link,
        device_name: name,
        platform: std::env::consts::OS.to_string(),
        quota,
    };
    let started = pocketcloud_app::join_cloud(state.dirs.clone(), joining, Tuning::default())
        .await
        .map_err(|e| sentence(&e))?;
    set_up(&app, started, &mut running);
    Ok(())
}

/// Just set up: on a desktop, start with the system from now on (it can be
/// turned off in the tray menu). Then show the cloud.
fn set_up(app: &AppHandle, started: Running, running: &mut Option<Running>) {
    #[cfg(desktop)]
    {
        use tauri_plugin_autostart::ManagerExt;
        if let Err(e) = app.autolaunch().enable() {
            tracing::warn!("couldn't make PocketCloud start with the system: {e}");
        }
    }
    let url = started.web_url.clone();
    *running = Some(started);
    *shared(app).notice.lock().unwrap() = None;
    show_url(app, &url);
    #[cfg(desktop)]
    tray::refresh(app, running.as_ref());
}

/// Why opening PocketCloud from anywhere doesn't work, for its page.
#[derive(serde::Serialize)]
struct TailscaleNotice {
    message: String,
    link: Option<String>,
}

#[tauri::command]
fn tailscale_notice(app: AppHandle) -> Option<TailscaleNotice> {
    #[cfg(desktop)]
    if let tray::Anywhere::Problem(p, _) = &*shared(&app).anywhere.lock().unwrap() {
        return Some(TailscaleNotice {
            message: p.message.clone(),
            link: p.link.clone(),
        });
    }
    let _ = app;
    None
}

/// Open the link the Tailscale page shows (only that one), in the browser.
#[tauri::command]
fn tailscale_open_link(app: AppHandle) {
    #[cfg(desktop)]
    if let tray::Anywhere::Problem(p, _) = &*shared(&app).anywhere.lock().unwrap() {
        if let Some(link) = &p.link {
            tray::open_in_browser(link);
        }
    }
    let _ = app;
}

#[cfg(desktop)]
#[tauri::command]
async fn tailscale_try_again(app: AppHandle) -> Result<(), String> {
    // What was asked last, again.
    let on = match &*shared(&app).anywhere.lock().unwrap() {
        tray::Anywhere::Problem(_, on) => *on,
        _ => true,
    };
    match tray::set_tailscale(app.clone(), on).await {
        true => {
            show(&app).await;
            Ok(())
        }
        false => Err("It didn't work yet.".into()),
    }
}

#[cfg(mobile)]
#[tauri::command]
async fn tailscale_try_again() -> Result<(), String> {
    Err("This is for computers.".into())
}

/// Why the current page is shown, if there's something to say.
#[tauri::command]
fn setup_notice(app: AppHandle) -> Option<String> {
    shared(&app).notice.lock().unwrap().clone()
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
pub(crate) async fn start(app: &AppHandle) -> anyhow::Result<()> {
    let state = shared(app);
    start_shared(&state).await?;
    #[cfg(desktop)]
    {
        tray::refresh(app, state.running.lock().await.as_ref());
        tauri::async_runtime::spawn(tray::check_tailscale(app.clone()));
    }
    Ok(())
}

/// [`start`], without a window (Android's background service starts this way).
async fn start_shared(state: &Shared) -> anyhow::Result<()> {
    let mut running = state.running.lock().await;
    if running.is_none() {
        *running = Some(Running::start(state.dirs.clone(), Tuning::default()).await?);
    }
    *state.notice.lock().unwrap() = None;
    Ok(())
}

/// Couldn't start: say why, in the window.
pub(crate) fn problem(app: &AppHandle, e: anyhow::Error) {
    tracing::warn!("PocketCloud couldn't start: {e:#}");
    *shared(app).notice.lock().unwrap() = Some(sentence(&e));
    open_page(app, "problem.html");
}

/// Notice when this device leaves the cloud (removed from another device):
/// stop, and offer to set it up again. Runs for as long as the process does.
async fn watch(state: Arc<Shared>) {
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let ended = {
            let mut running = state.running.lock().await;
            match running.as_ref().and_then(|r| r.node_ended()) {
                Some(why) => {
                    let stopped = running.take().expect("running");
                    let _ = stopped.stop().await;
                    Some(why)
                }
                None => None,
            }
        };
        let Some(why) = ended else { continue };
        let page = match state.dirs.is_set_up() {
            true => "problem.html",
            false => "index.html",
        };
        *state.notice.lock().unwrap() = Some(sentence(&anyhow::anyhow!(why)));
        let app = state.app.lock().unwrap().clone();
        if let Some(app) = app {
            #[cfg(desktop)]
            tray::refresh(&app, None);
            open_page(&app, page);
        }
    }
}

// ---------- the window ----------

/// Show the window: the cloud if it runs, else the page that explains.
pub(crate) async fn show(app: &AppHandle) {
    let url = {
        let state = shared(app);
        let running = state.running.lock().await;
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
pub(crate) fn show_url(app: &AppHandle, url: &str) {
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

/// Show one of the app's own pages.
pub(crate) fn open_page(app: &AppHandle, page: &str) {
    match app.get_webview_window(WINDOW) {
        Some(window) => {
            if let Ok(url) = app_page(page).parse() {
                let _ = window.navigate(url);
            }
            let _ = window.show();
            let _ = window.set_focus();
        }
        None => build_window(app, WebviewUrl::App(page.into())),
    }
}

/// Where the webview finds the app's own page `page`.
fn app_page(page: &str) -> String {
    if cfg!(any(windows, target_os = "android")) {
        format!("http://tauri.localhost/{page}")
    } else {
        format!("tauri://localhost/{page}")
    }
}

fn build_window(app: &AppHandle, url: WebviewUrl) {
    let builder = WebviewWindowBuilder::new(app, WINDOW, url);
    #[cfg(desktop)]
    let builder = builder
        .title("PocketCloud")
        .inner_size(1100.0, 760.0)
        .min_inner_size(380.0, 520.0);
    if let Err(e) = builder.build() {
        tracing::error!("couldn't open the window: {e}");
    }
}

// ---------- logging ----------

/// Write what happens to `logs/pocketcloud.log` in the app's folder (an app
/// has nowhere else to say it). A log that grew large starts over.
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
