//! Test harness: runs a real coordinator and real device nodes in one process.
//!
//! Each device gets its own temporary home folder and its own port, exactly as
//! if it were a separate phone or laptop. Timers are shortened so tests that
//! involve heartbeats and offline detection finish in seconds.

use pocketcloud::api::Coordinator;
use pocketcloud::commands;
use pocketcloud::config::{Home, NetworkSettings};
use pocketcloud::node::{self, NodeOptions};
use pocketcloud::transport;
use pocketcloud_coordinator::{AppState, Settings};
use pocketcloud_proto::*;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub const PASSWORD: &str = "correct-horse-battery";
pub const EMAIL: &str = "me@example.com";
/// Devices send heartbeats this often in tests.
pub const HEARTBEAT: Duration = Duration::from_millis(150);
/// Devices count as offline after this many seconds of silence in tests.
/// Long enough that a slow CI machine (or a test driving a device by hand,
/// with no heartbeats in between) doesn't make a device look offline by
/// accident; devices that stop cleanly say so at once anyway.
pub const OFFLINE_AFTER_SECS: i64 = 5;

/// A coordinator from [`backing_up`] checks this often whether it needs a new backup.
pub const BACKUP_CHECK: Duration = Duration::from_millis(200);

/// Settings the test coordinator runs with. It takes a backup when it starts,
/// and then not again during a test (tests about backups use [`backing_up`]):
/// a backup after every change, fetched by every device, is a lot of disk
/// work, which slows other tests down on a busy machine.
pub fn test_settings() -> Settings {
    Settings {
        offline_after_secs: OFFLINE_AFTER_SECS,
        backup_check: Duration::from_secs(3600),
        ..Settings::default()
    }
}

/// [`test_settings`], checking for a new backup every [`BACKUP_CHECK`].
pub fn backing_up() -> Settings {
    Settings {
        backup_check: BACKUP_CHECK,
        ..test_settings()
    }
}

/// A running coordinator with its own database.
pub struct Cloud {
    /// Its cloud address: devices reach it over iroh, as in real use.
    pub url: String,
    /// Its plain HTTP address on this machine.
    pub http_url: String,
    pub dir: TempDir,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Cloud {
    pub async fn start() -> Cloud {
        Self::start_with(test_settings()).await
    }

    pub async fn start_with(settings: Settings) -> Cloud {
        Self::start_in(tempfile::tempdir().expect("temp dir"), settings, None).await
    }

    /// Start a coordinator on the database and key in `dir` (as left by an
    /// earlier coordinator, or a restore), on UDP address `bind` if given.
    pub async fn start_in(dir: TempDir, settings: Settings, bind: Option<std::net::SocketAddr>) -> Cloud {
        let db = dir.path().join("coordinator.db");
        let pool = pocketcloud_coordinator::open_db(db.to_str().unwrap())
            .await
            .expect("open db");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let http_url = format!("http://{}", listener.local_addr().unwrap());
        let key_path = dir.path().join("coordinator.key");
        let key = pocketcloud_coordinator::load_or_create_key(&key_path).unwrap();
        let key_text = std::fs::read_to_string(&key_path).unwrap();
        let mut network = local_network();
        if let Some(bind) = bind {
            network.bind = Some(bind.to_string());
        }
        let endpoint = pocketcloud_coordinator::api_endpoint(key, &network)
            .await
            .expect("coordinator endpoint");
        let url = pocketcloud_coordinator::cloud_address(&endpoint);
        let (stop, stopped) = oneshot::channel::<()>();
        let listeners = pocketcloud_coordinator::Listeners {
            http: Some(listener),
            iroh: Some(endpoint),
        };
        let state = AppState::new(pool, settings).with_backups(dir.path().join("backups"), key_text);
        let task = tokio::spawn(pocketcloud_coordinator::serve(listeners, state, async {
            let _ = stopped.await;
        }));
        Cloud {
            url,
            http_url,
            dir,
            stop: Some(stop),
            task: Some(task),
        }
    }

    /// The UDP address devices reach the coordinator at.
    pub fn address(&self) -> std::net::SocketAddr {
        let addr = pocketcloud_net::parse_cloud_address(&self.url).expect("cloud address");
        let first = *addr.ip_addrs().next().expect("an address");
        first
    }

    /// Stop the coordinator and hand back its folder (database, key, backups).
    pub async fn shut_down(mut self) -> TempDir {
        self.stop().await;
        std::mem::replace(&mut self.dir, tempfile::tempdir().expect("temp dir"))
    }

    /// Route devices that join from now on through a cable that can be cut: a
    /// stand-in that passes each request on to the coordinator. Once cut, it
    /// keeps connections open but never answers again, as when the
    /// coordinator's machine freezes or loses power mid-conversation.
    pub async fn behind_cable(&mut self) -> Cable {
        let coordinator = pocketcloud_net::parse_cloud_address(&self.url).expect("cloud address");
        let key = iroh::SecretKey::generate();
        let front = pocketcloud_coordinator::api_endpoint(key, &local_network())
            .await
            .expect("stand-in endpoint");
        self.url = pocketcloud_coordinator::cloud_address(&front);
        let back = pocketcloud_net::coordinator_client(&coordinator)
            .await
            .expect("client endpoint");
        let (cut, cut_seen) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(pass_on(front, back, coordinator, cut_seen));
        Cable {
            cut,
            _task: AbortOnDrop(task),
        }
    }

    /// Direct access to the coordinator's database, for setting up situations
    /// the API can't create (such as data from an older version).
    pub async fn db(&self) -> sqlx::SqlitePool {
        let path = self.dir.path().join("coordinator.db");
        pocketcloud_coordinator::open_db(path.to_str().unwrap())
            .await
            .expect("open db")
    }

    /// Wait until `dev` has done and confirmed all the work queued for it (such
    /// as deleting the old copy of a file that moved away).
    pub async fn wait_until_caught_up(&self, dev: &Device) {
        let id = dev.home.load().unwrap().device.expect("registered").id;
        let db = self.db().await;
        wait_for(&format!("{} to finish its queued work", dev.name), || {
            let (db, id) = (db.clone(), id.clone());
            async move {
                let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM pending_ops WHERE device_id = ?")
                    .bind(&id)
                    .fetch_one(&db)
                    .await
                    .ok()?;
                (n == 0).then_some(())
            }
        })
        .await;
        db.close().await;
    }

    /// Create the account (on a home folder that is not a device).
    pub async fn signup(&self) {
        let home = Home::new(Some(self.dir.path().join("signup-home"))).unwrap();
        commands::auth(&home, self.url.clone(), EMAIL.into(), Some(PASSWORD.into()), true)
            .await
            .expect("signup");
    }

    /// Sign in on a new device, register it, and start its storage node.
    pub async fn device(&self, name: &str, quota: &str) -> Device {
        let mut device = self.registered_device(name, quota).await;
        device.start().await;
        device
    }

    /// Sign in on a new device and register it, without starting its node.
    pub async fn registered_device(&self, name: &str, quota: &str) -> Device {
        let dir = tempfile::tempdir().expect("temp dir");
        let home = Home::new(Some(dir.path().to_path_buf())).unwrap();
        commands::auth(
            &home,
            self.url.clone(),
            EMAIL.into(),
            Some(PASSWORD.into()),
            false,
        )
        .await
        .expect("login");
        use_local_network(&home);
        commands::register(&home, name.into(), "test".into(), quota.into())
            .await
            .expect("register");
        Device {
            name: name.into(),
            home,
            dir,
            inventory_interval: Duration::from_secs(3600),
            fetch_patience: NodeOptions::default().fetch_patience,
            running: None,
            cloud_url: self.url.clone(),
        }
    }

    /// A new device that joins with an invitation `link` (not started), or
    /// why it couldn't.
    pub async fn try_pair(&self, name: &str, link: &str) -> anyhow::Result<Device> {
        let dir = tempfile::tempdir().expect("temp dir");
        let home = Home::new(Some(dir.path().to_path_buf())).unwrap();
        // Only the network settings: tests stay on this machine.
        home.save(&pocketcloud::config::Config {
            network: local_network(),
            ..Default::default()
        })
        .unwrap();
        commands::pair(&home, link.into(), name.into(), "test".into(), "1GB".into()).await?;
        Ok(Device {
            name: name.into(),
            home,
            dir,
            inventory_interval: Duration::from_secs(3600),
            fetch_patience: NodeOptions::default().fetch_patience,
            running: None,
            cloud_url: self.url.clone(),
        })
    }

    /// An API client acting as the account owner.
    pub async fn owner(&self) -> Coordinator {
        let api = Coordinator::new(&self.url, None);
        let resp: TokenResponse = api
            .post(
                "/api/login",
                &AuthRequest {
                    email: EMAIL.into(),
                    password: PASSWORD.into(),
                },
            )
            .await
            .expect("login");
        Coordinator::new(&self.url, Some(resp.token))
    }

    pub async fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for Cloud {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// See [`Cloud::behind_cable`].
pub struct Cable {
    cut: tokio::sync::watch::Sender<bool>,
    _task: AbortOnDrop,
}

impl Cable {
    /// From now on, nothing gets through, and nothing says so.
    pub fn cut(&self) {
        self.cut.send_replace(true);
    }
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Pass every request stream that arrives at `front` on to the coordinator
/// until the cable is cut. After that nothing moves, but nothing is closed
/// either (closing would tell the other side), so whoever is waiting waits.
async fn pass_on(
    front: iroh::Endpoint,
    back: iroh::Endpoint,
    coordinator: iroh::EndpointAddr,
    cut: tokio::sync::watch::Receiver<bool>,
) {
    let mut tasks = tokio::task::JoinSet::new();
    while let Some(incoming) = front.accept().await {
        let (back, coordinator, cut) = (back.clone(), coordinator.clone(), cut.clone());
        tasks.spawn(async move {
            let Ok(conn) = incoming.await else { return };
            if *cut.borrow() {
                return std::future::pending().await;
            }
            let Ok(upstream) = back.connect(coordinator, pocketcloud_net::API_ALPN).await else {
                return;
            };
            let mut streams = tokio::task::JoinSet::new();
            while let Ok((send, recv)) = conn.accept_bi().await {
                let Ok((up_send, up_recv)) = upstream.open_bi().await else {
                    break;
                };
                streams.spawn(carry(recv, up_send, cut.clone()));
                streams.spawn(carry(up_recv, send, cut.clone()));
            }
            // Keep both connections open for as long as the cable exists.
            let _keep = (conn, upstream, streams);
            std::future::pending::<()>().await
        });
    }
}

/// Copy one direction of a stream until it ends or the cable is cut.
async fn carry(
    mut from: iroh::endpoint::RecvStream,
    mut to: iroh::endpoint::SendStream,
    mut cut: tokio::sync::watch::Receiver<bool>,
) {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if *cut.borrow() {
            break;
        }
        tokio::select! {
            _ = cut.changed() => break,
            read = from.read(&mut buf) => match read {
                Ok(Some(n)) => {
                    if to.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
                _ => {
                    let _ = to.finish();
                    return;
                }
            },
        }
    }
    // Cut: hold both ends, silently.
    let _keep = (from, to);
    std::future::pending::<()>().await
}

/// A simulated device: its own home folder, port and storage node.
pub struct Device {
    pub name: String,
    pub home: Home,
    pub dir: TempDir,
    pub cloud_url: String,
    /// How often the node checks its stored files. Long by default so tests that
    /// tamper with stored files aren't disturbed; storage tests shorten it.
    pub inventory_interval: Duration,
    /// How long a move's fetch may go without progress before it fails.
    pub fetch_patience: Duration,
    running: Option<(oneshot::Sender<()>, JoinHandle<anyhow::Result<()>>)>,
}

impl Device {
    /// Start the storage node and wait until the coordinator sees it online.
    pub async fn start(&mut self) {
        assert!(self.running.is_none(), "{} is already running", self.name);
        let config = self.home.load().expect("config");
        let (stop, stopped) = oneshot::channel::<()>();
        let options = NodeOptions {
            heartbeat_interval: HEARTBEAT,
            inventory_interval: self.inventory_interval,
            fetch_patience: self.fetch_patience,
            shutdown: Some(Box::pin(async {
                let _ = stopped.await;
            })),
        };
        let task = tokio::spawn(node::run(self.home.clone(), config, options));
        self.running = Some((stop, task));
        let name = self.name.clone();
        let api = self.client();
        wait_for(&format!("{name} to come online"), || {
            let api = api.clone();
            let name = name.clone();
            async move {
                let devices: Vec<DeviceInfo> = api.get("/api/devices").await.ok()?;
                devices.iter().find(|d| d.name == name && d.online).map(|_| ())
            }
        })
        .await;
    }

    /// Shut the node down cleanly (it tells the coordinator it is going offline).
    pub async fn stop(&mut self) -> anyhow::Result<()> {
        let (stop, task) = self.running.take().expect("device is not running");
        let _ = stop.send(());
        task.await.expect("node task panicked")
    }

    /// Simulate a crash or a dead battery: the node vanishes without saying goodbye.
    pub async fn kill(&mut self) {
        let (_stop, task) = self.running.take().expect("device is not running");
        task.abort();
        let _ = task.await;
    }

    /// Run the node when it is expected to stop by itself (e.g. it was removed).
    pub async fn run_expecting_exit(&self) -> anyhow::Result<()> {
        let config = self.home.load().expect("config");
        let options = NodeOptions {
            heartbeat_interval: HEARTBEAT,
            ..NodeOptions::default()
        };
        tokio::time::timeout(
            Duration::from_secs(10),
            node::run(self.home.clone(), config, options),
        )
        .await
        .expect("node did not exit")
    }

    /// Sign in again and re-register this home folder as a device (after it was removed).
    pub async fn rejoin(&self, name: &str) {
        commands::auth(
            &self.home,
            self.cloud_url.clone(),
            EMAIL.into(),
            Some(PASSWORD.into()),
            false,
        )
        .await
        .expect("login");
        commands::register(&self.home, name.into(), "test".into(), "1GB".into())
            .await
            .expect("register");
    }

    pub fn is_running(&self) -> bool {
        self.running.as_ref().is_some_and(|(_, t)| !t.is_finished())
    }

    /// Wait for the node task to end by itself (e.g. after the device is removed).
    pub async fn wait_exit(&mut self) -> anyhow::Result<()> {
        let (_stop, task) = self.running.take().expect("device is not running");
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("node did not exit")
            .expect("node task panicked")
    }

    /// An API client using this device's own credentials.
    pub fn client(&self) -> Coordinator {
        commands::user_client(&self.home.load().expect("config")).expect("client")
    }

    /// Ids of the files physically stored on this device.
    pub fn stored_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = std::fs::read_dir(self.home.blobs())
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        ids.sort();
        ids
    }

    pub fn blob_path(&self, file_id: &str) -> PathBuf {
        self.home.blobs().join(file_id)
    }

    /// This device's own network endpoint, for driving it by hand in tests
    /// (as a device that isn't running its storage node).
    pub async fn endpoint(&self) -> iroh::Endpoint {
        let config = self.home.load().expect("config");
        let key = transport::device_key(config.device.as_ref().expect("registered")).unwrap();
        transport::bind(&config.network, key, vec![])
            .await
            .expect("endpoint")
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        if let Some((_, task)) = &self.running {
            task.abort();
        }
    }
}

/// Devices in tests talk directly over the loopback interface, without relays,
/// so tests never depend on the internet.
pub fn local_network() -> NetworkSettings {
    NetworkSettings {
        relay: Some("none".into()),
        bind: Some("127.0.0.1:0".into()),
    }
}

/// Make a home folder use [`local_network`].
pub fn use_local_network(home: &Home) {
    let mut config = home.load().expect("config");
    config.network = local_network();
    home.save(&config).unwrap();
}

/// Poll until `check` returns `Some`, failing the test after 10 seconds.
pub async fn wait_for<T, F, Fut>(what: &str, check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    wait_up_to(Duration::from_secs(10), what, check).await
}

/// [`wait_for`], failing the test after `patience`.
pub async fn wait_up_to<T, F, Fut>(patience: Duration, what: &str, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let deadline = tokio::time::Instant::now() + patience;
    loop {
        if let Some(v) = check().await {
            return v;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Write a file of `len` pseudo-random bytes (deterministic per `seed`).
pub fn make_file(dir: &Path, name: &str, len: usize, seed: u64) -> PathBuf {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let data: Vec<u8> = (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    let path = dir.join(name);
    std::fs::write(&path, data).unwrap();
    path
}

pub async fn files(api: &Coordinator) -> Vec<FileInfo> {
    api.get("/api/files").await.expect("list files")
}

pub async fn devices(api: &Coordinator) -> Vec<DeviceInfo> {
    api.get("/api/devices").await.expect("list devices")
}

pub async fn file_named(api: &Coordinator, name: &str) -> FileInfo {
    files(api)
        .await
        .into_iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("no file named {name}"))
}

/// The error message of a failed command, for asserting on what users see.
pub fn err_text<T: std::fmt::Debug>(r: anyhow::Result<T>) -> String {
    format!("{:#}", r.expect_err("expected an error"))
}

pub async fn library(api: &Coordinator) -> Library {
    api.get("/api/library").await.expect("library")
}

/// Upload `name` (with `len` bytes) from `from` to the device named `to`, optionally into a folder.
pub async fn upload(from: &Device, to: &str, into: Option<&str>, name: &str, len: usize) -> FileInfo {
    let work = tempfile::tempdir().unwrap();
    let path = make_file(work.path(), name, len, name.len() as u64 + len as u64);
    commands::put(&from.home, path, to.into(), into.map(Into::into), None)
        .await
        .unwrap_or_else(|e| panic!("upload {name}: {e:#}"));
    let lib = library(&from.client()).await;
    let folder = match into {
        Some(p) => commands::find_folder(&lib, p).unwrap(),
        None => ROOT_FOLDER.to_string(),
    };
    lib.files
        .into_iter()
        .find(|f| f.name == name && f.folder_id == folder)
        .expect("uploaded file")
}

/// Act as `dev` by hand (its storage node isn't running): send one heartbeat
/// with its real identity and return the work the coordinator handed out.
pub async fn beat(dev: &Device) -> Vec<PendingOp> {
    let config = dev.home.load().expect("config");
    let key = transport::device_key(config.device.as_ref().expect("registered")).unwrap();
    let resp: HeartbeatResponse = dev
        .client()
        .post(
            "/api/devices/heartbeat",
            &HeartbeatRequest {
                node_id: transport::node_id_of(&key),
                node_addr: String::new(),
                disk_free_bytes: 1 << 40,
                receiving: Vec::new(),
            },
        )
        .await
        .expect("heartbeat");
    resp.ops
}

/// Keep `dev` (driven by hand, its node not running) online until dropped:
/// heartbeats from a thread of its own, so a busy test machine can't make it
/// look offline between two steps of a test. Heartbeats only say it's there:
/// the work queued for it stays queued until a test hands it out with
/// [`beat`] and acknowledges it. Returns once the coordinator has had its
/// first heartbeat: from then on it counts as online.
pub fn keep_alive(dev: &Device) -> KeepAlive {
    let config = dev.home.load().expect("config");
    let key = transport::device_key(config.device.as_ref().expect("registered")).unwrap();
    let node_id = transport::node_id_of(&key);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    let api_config = config.clone();
    let (first, first_beat) = std::sync::mpsc::channel::<()>();
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let api = commands::user_client(&api_config).expect("client");
            while !stopped.load(std::sync::atomic::Ordering::SeqCst) {
                let beat: anyhow::Result<HeartbeatResponse> = api
                    .post(
                        "/api/devices/heartbeat",
                        &HeartbeatRequest {
                            node_id: node_id.clone(),
                            node_addr: String::new(),
                            disk_free_bytes: 1 << 40,
                            receiving: Vec::new(),
                        },
                    )
                    .await;
                if beat.is_ok() {
                    let _ = first.send(());
                }
                tokio::time::sleep(HEARTBEAT).await;
            }
        });
    });
    // A slow first connection (busy CI machines) must not leave it offline
    // for the test's next step.
    let waited = tokio::task::block_in_place(|| first_beat.recv_timeout(Duration::from_secs(60)));
    waited.expect("the device's first heartbeat");
    KeepAlive {
        stop,
        thread: Some(thread),
    }
}

/// See [`keep_alive`].
pub struct KeepAlive {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for KeepAlive {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        // Not joined: the test may end before a heartbeat in flight does.
        self.thread.take();
    }
}

/// Fetch the source copy of a move the way the target device `dev` does, using
/// its identity (the source ticket only works for it).
pub async fn try_pull(dev: &Device, source: &RelocationSource) -> Result<Vec<u8>, transport::TransferError> {
    let ep = dev.endpoint().await;
    let work = tempfile::tempdir().unwrap();
    let part = work.path().join("part");
    let result = transport::download(
        &ep,
        &source.node_id,
        &source.node_addr,
        &source.file_id,
        &source.ticket,
        &part,
        source.size,
        &source.blake3,
    )
    .await;
    ep.close().await;
    result.map(|_| std::fs::read(&part).unwrap())
}

/// [`try_pull`], which must succeed.
pub async fn pull(dev: &Device, source: &RelocationSource) -> Vec<u8> {
    try_pull(dev, source)
        .await
        .unwrap_or_else(|e| panic!("fetch from source: {e}"))
}

/// A browser talking to a gateway that runs on `host`'s home folder.
pub struct Browser {
    pub base: String,
    pub http: reqwest::Client,
    pub token: Option<String>,
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl Browser {
    pub async fn open(host: &Device) -> Browser {
        let config = host.home.load().unwrap();
        let gateway = pocketcloud::gateway::Gateway::new(&host.home, &config)
            .await
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(pocketcloud::gateway::serve(gateway, listener, async {
            let _ = stopped.await;
        }));
        Browser {
            base,
            http: reqwest::Client::builder()
                .user_agent("Mozilla/5.0 (iPhone) Safari")
                .no_proxy()
                .build()
                .unwrap(),
            token: None,
            _stop: stop,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    pub fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let r = self.http.request(method, self.url(path));
        match &self.token {
            Some(t) => r.bearer_auth(t),
            None => r,
        }
    }

    pub async fn sign_in(&mut self) {
        let resp = self
            .request(reqwest::Method::POST, "/api/login")
            .json(&serde_json::json!({ "email": EMAIL, "password": PASSWORD }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: TokenResponse = resp.json().await.unwrap();
        self.token = Some(body.token);
    }

    pub async fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> T {
        let resp = self.request(reqwest::Method::GET, path).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "{path}");
        resp.json().await.unwrap()
    }

    pub async fn upload(&self, name: &str, to: &DeviceInfo, bytes: Vec<u8>) -> reqwest::Response {
        self.request(
            reqwest::Method::POST,
            &format!("/files?name={}&to={}", name.replace(' ', "%20"), to.id),
        )
        .body(bytes)
        .send()
        .await
        .unwrap()
    }

    pub async fn media_key(&self) -> String {
        let resp = self
            .request(reqwest::Method::POST, "/gateway/media-key")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let v: serde_json::Value = resp.json().await.unwrap();
        v["key"].as_str().unwrap().to_string()
    }
}

impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Device({})", self.name)
    }
}
