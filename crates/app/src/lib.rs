//! PocketCloud as an app: everything the desktop and Android apps do, apart
//! from drawing windows.
//!
//! An app keeps all its data in one folder ([`AppDirs`]): this device's home
//! (settings, stored files, copies of the library), the coordinator's database
//! and key when this device runs the cloud, and the app's own settings
//! ([`AppSettings`]). On first start the user either creates a cloud here
//! ([`create_cloud`]: coordinator, account and this device) or joins one with
//! an invitation from another device ([`join_cloud`]). After that,
//! [`Running::start`] runs the coordinator (if this device has it), the storage
//! node and the gateway that serves the web interface, and
//! [`Running::stop`] stops them in the right order.

use anyhow::Context;
use pocketcloud::commands;
use pocketcloud::config::{Config, Home, NetworkSettings};
use pocketcloud::gateway::Gateway;
use pocketcloud::node::{self, NodeOptions};
use pocketcloud_proto::*;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub mod tailscale;

/// Where the app keeps everything.
#[derive(Debug, Clone)]
pub struct AppDirs {
    pub root: PathBuf,
}

impl AppDirs {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// This device's own folder: what `pocketcloud --home` points at.
    pub fn home(&self) -> Home {
        Home {
            root: self.root.join("device"),
        }
    }

    /// The coordinator's database, when this device runs the cloud. Its key is
    /// next to it (`.key`), and its backups in `<database>-backups`.
    pub fn coordinator_db(&self) -> PathBuf {
        self.root.join("coordinator").join("pocketcloud.db")
    }

    fn coordinator_key(&self) -> PathBuf {
        self.coordinator_db().with_extension("key")
    }

    fn coordinator_backups(&self) -> PathBuf {
        PathBuf::from(format!("{}-backups", self.coordinator_db().display()))
    }

    fn settings_path(&self) -> PathBuf {
        self.root.join("app.json")
    }

    /// Hold the app's folder for this program alone, for as long as the
    /// returned lock lives. Two copies of the app on one folder would run two
    /// storage nodes with the same identity over the same files. Fails if
    /// another copy holds it.
    pub fn lock(&self) -> anyhow::Result<AppLock> {
        use fs2::FileExt;
        std::fs::create_dir_all(&self.root)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join("app.lock"))?;
        file.try_lock_exclusive()
            .map_err(|_| anyhow::anyhow!("PocketCloud is already running on this computer"))?;
        Ok(AppLock { _file: file })
    }

    /// Whether this device has joined a cloud (created here or elsewhere).
    pub fn is_set_up(&self) -> bool {
        let home = self.home();
        home.config_path().exists() && home.load().is_ok_and(|c| c.device.is_some())
    }
}

/// Proof that this program alone uses the app's folder (see [`AppDirs::lock`]).
/// The operating system lets go of it when the program ends, however it ends.
pub struct AppLock {
    _file: std::fs::File,
}

/// The app's own settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    /// This device runs the cloud's coordinator.
    pub runs_coordinator: bool,
    /// The coordinator's relay: "default" (free public relays), "none" (this
    /// network only), or a relay's URL.
    pub coordinator_relay: String,
    /// The coordinator's UDP address. A fixed port keeps the cloud address
    /// the same across restarts.
    pub coordinator_bind: String,
    /// Let other devices on this network (the iPhone, in Safari) open the web
    /// interface. Plain HTTP: only on a network you trust.
    pub share_on_network: bool,
    /// The web interface's port. 0: any free one.
    pub web_port: u16,
    /// Open the web interface from anywhere over HTTPS, with Tailscale
    /// ([`tailscale`]). The web interface then needs its port: no other.
    pub tailscale: bool,
    /// The port Tailscale was last told to forward to (0: none), so that
    /// PocketCloud recognises its own entry there.
    pub tailscale_port: u16,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            runs_coordinator: false,
            coordinator_relay: "default".into(),
            coordinator_bind: "0.0.0.0:7070".into(),
            share_on_network: false,
            web_port: 8800,
            tailscale: false,
            tailscale_port: 0,
        }
    }
}

impl AppSettings {
    pub fn load(dirs: &AppDirs) -> anyhow::Result<Self> {
        let path = dirs.settings_path();
        match std::fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save(&self, dirs: &AppDirs) -> anyhow::Result<()> {
        std::fs::create_dir_all(&dirs.root)?;
        let path = dirs.settings_path();
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }
}

/// Timings and networks, for tests. Real use takes the defaults.
#[derive(Clone)]
pub struct Tuning {
    pub coordinator: pocketcloud_coordinator::Settings,
    pub heartbeat_interval: Duration,
    pub inventory_interval: Duration,
    /// Network settings for this device (instead of the defaults), set when
    /// it joins a cloud.
    pub device_network: Option<NetworkSettings>,
}

impl Default for Tuning {
    fn default() -> Self {
        let node = NodeOptions::default();
        Self {
            coordinator: pocketcloud_coordinator::Settings::default(),
            heartbeat_interval: node.heartbeat_interval,
            inventory_interval: node.inventory_interval,
            device_network: None,
        }
    }
}

/// Starting a new cloud on this device.
#[derive(Debug, Clone)]
pub struct NewCloud {
    pub email: String,
    pub password: String,
    /// This device's name, like "laptop".
    pub device_name: String,
    pub platform: String,
    /// How much storage this device lends, like "100GB".
    pub quota: String,
}

/// Joining a cloud with an invitation from one of its devices.
#[derive(Debug, Clone)]
pub struct Joining {
    pub invitation: String,
    pub device_name: String,
    pub platform: String,
    pub quota: String,
}

/// Create a cloud on this device: its coordinator, the account, and this
/// device as the cloud's first member. Then everything runs.
///
/// Everything is checked before anything is created; if a later step fails,
/// what this call created is removed again, so it can simply be tried again.
pub async fn create_cloud(dirs: AppDirs, new: NewCloud, tuning: Tuning) -> anyhow::Result<Running> {
    let (dirs, tuning) = (&dirs, &tuning);
    if dirs.is_set_up() {
        anyhow::bail!("this device already belongs to a cloud");
    }
    let email = new.email.trim().to_lowercase();
    if !email.contains('@') {
        anyhow::bail!("enter a valid email address");
    }
    validate_password(&new.password).map_err(anyhow::Error::msg)?;
    validate_device_name(&new.device_name).map_err(anyhow::Error::msg)?;
    commands::parse_quota(&new.quota)?;
    if dirs.coordinator_db().exists() {
        anyhow::bail!(
            "there is already a coordinator's database in {}. Move it away to start a new cloud",
            dirs.coordinator_db().display()
        );
    }

    let mut settings = AppSettings::load(dirs)?;
    settings.runs_coordinator = true;
    let (coordinator, address) = start_coordinator(dirs, &settings, tuning, true).await?;
    let joined = async {
        let home = dirs.home();
        prepare_home(&home, tuning)?;
        commands::auth(
            &home,
            address.clone(),
            email.clone(),
            Some(new.password.clone()),
            true,
        )
        .await?;
        commands::register(
            &home,
            new.device_name.clone(),
            new.platform.clone(),
            new.quota.clone(),
        )
        .await?;
        settings.save(dirs)
    }
    .await;
    if let Err(e) = joined {
        let _ = coordinator.stop().await;
        // Nothing here existed before this call.
        let _ = std::fs::remove_dir_all(dirs.coordinator_db().parent().expect("in a folder"));
        let _ = std::fs::remove_file(dirs.home().config_path());
        return Err(e);
    }
    Running::start_with(dirs, settings, tuning, Some((coordinator, address))).await
}

/// Join a cloud with an invitation from one of its devices. Then everything runs.
pub async fn join_cloud(dirs: AppDirs, joining: Joining, tuning: Tuning) -> anyhow::Result<Running> {
    let (dirs, tuning) = (&dirs, &tuning);
    if dirs.is_set_up() {
        anyhow::bail!("this device already belongs to a cloud");
    }
    let home = dirs.home();
    prepare_home(&home, tuning)?;
    commands::pair(
        &home,
        joining.invitation,
        joining.device_name,
        joining.platform,
        joining.quota,
    )
    .await?;
    let mut settings = AppSettings::load(dirs)?;
    settings.runs_coordinator = false;
    settings.save(dirs)?;
    Running::start(dirs.clone(), tuning.clone()).await
}

/// Give a home that has no settings yet the network settings to use.
fn prepare_home(home: &Home, tuning: &Tuning) -> anyhow::Result<()> {
    if home.config_path().exists() {
        return Ok(());
    }
    home.save(&Config {
        network: tuning.device_network.clone().unwrap_or_default(),
        ..Config::default()
    })
}

/// Something the app runs until told to stop.
struct Service {
    stop: oneshot::Sender<()>,
    task: JoinHandle<anyhow::Result<()>>,
}

impl Service {
    async fn stop(self) -> anyhow::Result<()> {
        let _ = self.stop.send(());
        match self.task.await {
            Ok(result) => result,
            Err(e) => Err(anyhow::anyhow!("it stopped unexpectedly: {e}")),
        }
    }
}

/// Start this device's coordinator. Returns it and its cloud address.
/// `wait_for_relay`: wait (a little) until the address names a relay, so it
/// works for devices on other networks.
async fn start_coordinator(
    dirs: &AppDirs,
    settings: &AppSettings,
    tuning: &Tuning,
    wait_for_relay: bool,
) -> anyhow::Result<(Service, String)> {
    let db = dirs.coordinator_db();
    std::fs::create_dir_all(db.parent().expect("in a folder"))?;
    let pool =
        pocketcloud_coordinator::open_db(db.to_str().context("the app's folder isn't valid text")?).await?;
    let key = pocketcloud_coordinator::load_or_create_key(&dirs.coordinator_key())?;
    let key_text = std::fs::read_to_string(dirs.coordinator_key())?;
    let network = NetworkSettings {
        relay: Some(settings.coordinator_relay.clone()),
        bind: Some(settings.coordinator_bind.clone()),
    };
    pocketcloud_net::check_settings(&network)?;
    let endpoint = pocketcloud_coordinator::api_endpoint(key, &network)
        .await
        .with_context(|| {
            format!(
                "couldn't start the coordinator on {} (is another PocketCloud coordinator running on \
                 this computer?)",
                settings.coordinator_bind
            )
        })?;
    if wait_for_relay && network.uses_public_relays() {
        let _ = tokio::time::timeout(Duration::from_secs(20), endpoint.online()).await;
    }
    let address = pocketcloud_coordinator::cloud_address(&endpoint);
    let state = pocketcloud_coordinator::AppState::new(pool, tuning.coordinator.clone())
        .with_backups(dirs.coordinator_backups(), key_text);
    let (stop, stopped) = oneshot::channel::<()>();
    let listeners = pocketcloud_coordinator::Listeners {
        http: None,
        iroh: Some(endpoint),
    };
    let task = tokio::spawn(pocketcloud_coordinator::serve(listeners, state, async {
        let _ = stopped.await;
    }));
    Ok((Service { stop, task }, address))
}

/// What the app is running.
pub struct Running {
    /// Where the web interface is, on this device.
    pub web_url: String,
    /// Its port, on 127.0.0.1 (and on every address when it's shared).
    pub web_port: u16,
    /// The address other devices on the network can open it at, if it's shared.
    pub shared_at: Option<std::net::SocketAddr>,
    /// The cloud address.
    pub cloud_address: String,
    /// This device's name in the cloud.
    pub device_name: String,
    coordinator: Option<Service>,
    node: Service,
    /// Why the storage node stopped by itself (e.g. the device was removed
    /// from the cloud), once it has.
    node_ended: Arc<Mutex<Option<String>>>,
    gateway: Service,
}

impl Running {
    /// Run everything for a device that is set up.
    pub async fn start(dirs: AppDirs, tuning: Tuning) -> anyhow::Result<Running> {
        let (dirs, tuning) = (&dirs, &tuning);
        let settings = AppSettings::load(dirs)?;
        let coordinator = match settings.runs_coordinator {
            true => Some(start_coordinator(dirs, &settings, tuning, false).await?),
            false => None,
        };
        Self::start_with(dirs, settings, tuning, coordinator).await
    }

    async fn start_with(
        dirs: &AppDirs,
        settings: AppSettings,
        tuning: &Tuning,
        coordinator: Option<(Service, String)>,
    ) -> anyhow::Result<Running> {
        let started = Self::start_device(
            dirs,
            &settings,
            tuning,
            coordinator.as_ref().map(|c| c.1.as_str()),
        )
        .await;
        match started {
            Ok((node, node_ended, gateway, web_url, shared_at, config)) => Ok(Running {
                web_port: shared_at.map(|a| a.port()).unwrap_or_else(|| port_of(&web_url)),
                web_url,
                shared_at,
                cloud_address: coordinator
                    .as_ref()
                    .map(|c| c.1.clone())
                    .unwrap_or(config.server.clone()),
                device_name: config.device.map(|d| d.name).unwrap_or_default(),
                coordinator: coordinator.map(|c| c.0),
                node,
                node_ended,
                gateway,
            }),
            Err(e) => {
                if let Some((coordinator, _)) = coordinator {
                    let _ = coordinator.stop().await;
                }
                Err(e)
            }
        }
    }

    #[allow(clippy::type_complexity)]
    async fn start_device(
        dirs: &AppDirs,
        settings: &AppSettings,
        tuning: &Tuning,
        coordinator_address: Option<&str>,
    ) -> anyhow::Result<(
        Service,
        Arc<Mutex<Option<String>>>,
        Service,
        String,
        Option<std::net::SocketAddr>,
        Config,
    )> {
        let home = dirs.home();
        let mut config = home.load()?;
        if config.device.is_none() {
            anyhow::bail!("this device hasn't joined a cloud yet");
        }
        // The coordinator runs here: keep the address devices are invited
        // with current (its identity never changes; where it is can).
        if let Some(address) = coordinator_address {
            if same_identity(address, &config.server) && address != config.server {
                config.server = address.to_string();
                home.save(&config)?;
            }
        }

        let listen = match settings.share_on_network {
            true => format!("0.0.0.0:{}", settings.web_port),
            false => format!("127.0.0.1:{}", settings.web_port),
        };
        let listener = match tokio::net::TcpListener::bind(&listen).await {
            Ok(listener) => listener,
            // Only this computer uses it: any free port will do.
            Err(_) if !settings.share_on_network && !settings.tailscale => {
                tokio::net::TcpListener::bind("127.0.0.1:0").await?
            }
            // Tailscale forwards to this port, and nothing else.
            Err(e) if !settings.share_on_network => {
                return Err(e).with_context(|| {
                    format!(
                        "can't open the web interface for Tailscale on port {}: another program uses \
                         it. Close that program and try again, or turn off \"Open from anywhere with \
                         Tailscale\" in PocketCloud's menu",
                        settings.web_port
                    )
                })
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "can't share the web interface on port {}: another program uses it",
                        settings.web_port
                    )
                })
            }
        };
        let local = listener.local_addr()?;
        let web_port = local.port();
        let web_url = format!("http://127.0.0.1:{web_port}/");
        let shared_at = settings.share_on_network.then_some(local);
        let gateway = Gateway::new(&home, &config).await?;

        let (node_stop, node_stopped) = oneshot::channel::<()>();
        let options = NodeOptions {
            heartbeat_interval: tuning.heartbeat_interval,
            inventory_interval: tuning.inventory_interval,
            shutdown: Some(Box::pin(async {
                let _ = node_stopped.await;
            })),
            ..NodeOptions::default()
        };
        let node_ended = Arc::new(Mutex::new(None));
        let ended = node_ended.clone();
        let (node_home, node_config) = (home.clone(), config.clone());
        let node_task = tokio::spawn(async move {
            let result = node::run(node_home, node_config, options).await;
            if let Err(e) = &result {
                *ended.lock().unwrap() = Some(format!("{e:#}"));
            }
            result
        });

        let (gateway_stop, gateway_stopped) = oneshot::channel::<()>();
        let gateway_task = tokio::spawn(pocketcloud::gateway::serve(gateway, listener, async {
            let _ = gateway_stopped.await;
        }));
        Ok((
            Service {
                stop: node_stop,
                task: node_task,
            },
            node_ended,
            Service {
                stop: gateway_stop,
                task: gateway_task,
            },
            web_url,
            shared_at,
            config,
        ))
    }

    /// Whether this device runs the cloud's coordinator.
    pub fn runs_coordinator(&self) -> bool {
        self.coordinator.is_some()
    }

    /// Why the storage node stopped by itself, if it did (for example, the
    /// device was removed from the cloud: then it is no longer set up).
    pub fn node_ended(&self) -> Option<String> {
        self.node_ended.lock().unwrap().clone()
    }

    /// Stop everything: the web interface, then the storage node (which tells
    /// the coordinator it's going offline), then the coordinator.
    pub async fn stop(self) -> anyhow::Result<()> {
        let gateway = self.gateway.stop().await;
        // A node that already stopped by itself has said why (`node_ended`).
        let ended_before = self.node_ended.lock().unwrap().is_some();
        let node = match self.node.stop().await {
            Err(_) if ended_before => Ok(()),
            other => other,
        };
        let coordinator = match self.coordinator {
            Some(coordinator) => coordinator.stop().await,
            None => Ok(()),
        };
        gateway.and(node).and(coordinator)
    }
}

fn port_of(url: &str) -> u16 {
    url.trim_end_matches('/')
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or_default()
}

/// Whether two cloud addresses name the same coordinator.
fn same_identity(a: &str, b: &str) -> bool {
    match (
        pocketcloud_net::parse_cloud_address(a),
        pocketcloud_net::parse_cloud_address(b),
    ) {
        (Ok(a), Ok(b)) => a.id == b.id,
        _ => false,
    }
}

impl std::fmt::Debug for Running {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Running")
            .field("web_url", &self.web_url)
            .field("cloud_address", &self.cloud_address)
            .field("device_name", &self.device_name)
            .finish_non_exhaustive()
    }
}

/// This computer's address on its local network: where phones on the same
/// Wi-Fi reach the web interface when it's shared. `None` without a network.
pub fn lan_address() -> Option<std::net::IpAddr> {
    // Choosing a route sends nothing; it says which local address would be used.
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
}

/// Apps run these on multi-threaded runtimes: they must stay `Send`.
#[cfg(test)]
mod send_check {
    use super::*;
    fn sendable<T: Send>(_: T) {}
    #[allow(dead_code)]
    fn futures_are_send(dirs: &AppDirs, tuning: &Tuning, new: NewCloud, joining: Joining) {
        sendable(Running::start(dirs.clone(), tuning.clone()));
        sendable(join_cloud(dirs.clone(), joining, tuning.clone()));
        sendable(create_cloud(dirs.clone(), new, tuning.clone()));
        let tailscale = tailscale::Tailscale::at("tailscale");
        sendable(tailscale::turn_on(dirs.clone(), 8800, tailscale.clone()));
        sendable(tailscale::turn_off(dirs.clone(), Some(tailscale)));
    }
}
