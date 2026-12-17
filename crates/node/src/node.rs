//! The storage node: the part of every device that stores files for the cloud
//! and hands them to the user's other devices.
//!
//! Devices talk to each other over iroh (encrypted QUIC with NAT traversal),
//! see [`crate::transport`]. Every transfer carries a ticket from the
//! coordinator, which the node checks (together with the verified identity of
//! the device presenting it) before moving any bytes. Downloads and previews
//! may instead carry a [`ReadPass`] from one of the account's devices, checked
//! against this device's copies of the account's devices and library
//! ([`crate::copies`]), so they work while the coordinator is off.

use crate::api::failure_status;
use crate::api::Coordinator;
use crate::config::{Config, Home};
use crate::copies::{self, Kept};
use crate::transport::{
    self, ReadPass, RequestKind, TransferError, TransferReply, TransferRequest, BLOBS_ALPN,
};
use anyhow::Context;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::Endpoint;
use pocketcloud_proto::*;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Notify;

struct NodeState {
    coordinator: Coordinator,
    /// This device's id in the cloud.
    device_id: String,
    home: Home,
    /// This device's network endpoint (its identity), for serving and fetching.
    endpoint: Endpoint,
    /// Held while the set of stored files changes (a file arriving, being
    /// confirmed, or deleted), so those steps never interleave.
    storage: tokio::sync::Mutex<()>,
    /// Fetch jobs (by op id) currently running, so a job is never started twice.
    fetching: std::sync::Mutex<HashSet<i64>>,
    /// Files (by id) currently arriving, so two transfers never write one file.
    arriving: std::sync::Mutex<HashSet<String>>,
    /// Limits how many files are pulled from other devices at once.
    fetch_slots: tokio::sync::Semaphore,
    /// For moves whose fetch was interrupted (by relocation id): since when the
    /// fetch has made no progress.
    stalled: std::sync::Mutex<HashMap<String, Instant>>,
    /// How long a move's fetch may go without progress before it fails.
    fetch_patience: Duration,
    /// Set when the coordinator says this device is no longer part of the cloud.
    removed: AtomicBool,
    removed_signal: Notify,
    blobs: PathBuf,
    incoming: PathBuf,
    orphaned: PathBuf,
    previews: PathBuf,
    /// Preview tickets the coordinator confirmed, by (ticket, peer), with when
    /// they stop working. Previews keep loading without asking it every time.
    preview_passes: std::sync::Mutex<HashMap<(String, String), Instant>>,
    /// Previews are made one at a time: decoding a photo takes a lot of memory.
    preview_slot: tokio::sync::Semaphore,
    /// Files just stored, whose previews should be made now rather than when
    /// first asked for.
    preview_queue: tokio::sync::mpsc::UnboundedSender<String>,
    /// Backups of the coordinator's database kept here.
    backups: PathBuf,
    /// Set while a backup is being fetched.
    fetching_backup: AtomicBool,
    /// Held while a heartbeat is under way, so stopping can wait for it.
    beating: tokio::sync::Mutex<()>,
    /// What this device knows of its account without asking the coordinator:
    /// the revisions of its copies, its devices, and the files stored here.
    known: std::sync::RwLock<Known>,
    /// Set while deletes the coordinator asked for are being done.
    deleting: AtomicBool,
    /// Set while a copy is being fetched.
    fetching_library: AtomicBool,
    fetching_peers: AtomicBool,
}

/// From this device's copies of the library and the account's devices.
#[derive(Default)]
struct Known {
    library_revision: Option<String>,
    peers_revision: Option<String>,
    /// The account's devices' network identities.
    devices: HashSet<String>,
    /// Files stored on this device and available, by id: (size, BLAKE3).
    files_here: HashMap<String, (u64, String)>,
}

impl Known {
    fn take_library(&mut self, copy: &LibraryCopy, device_id: &str) {
        self.library_revision = Some(copy.revision.clone());
        self.files_here = copy
            .library
            .files
            .iter()
            .filter(|f| f.host_device_id == device_id && f.state == FileState::Available)
            .map(|f| (f.id.clone(), (f.size, f.blake3.clone())))
            .collect();
    }

    fn take_peers(&mut self, copy: &PeersCopy) {
        self.peers_revision = Some(copy.revision.clone());
        self.devices = copy.devices.iter().filter_map(|d| d.node_id.clone()).collect();
    }
}

/// A refusal sent back to the requesting device: an HTTP-style status and a message.
#[derive(Debug)]
struct NodeError(u16, String);

impl From<std::io::Error> for NodeError {
    fn from(e: std::io::Error) -> Self {
        tracing::error!("storage error: {e}");
        NodeError(500, "storage error on device".into())
    }
}

type NodeResult<T> = Result<T, NodeError>;

/// File ids are UUIDs. Checking that keeps a request from naming a path outside our folders.
fn checked_id(id: &str) -> NodeResult<String> {
    uuid::Uuid::parse_str(id)
        .map(|u| u.to_string())
        .map_err(|_| NodeError(400, "invalid file id".into()))
}

/// Marks a file as arriving for as long as it lives.
struct Arriving<'a> {
    state: &'a NodeState,
    id: String,
}

impl<'a> Arriving<'a> {
    fn claim(state: &'a NodeState, id: &str) -> NodeResult<Self> {
        if !state.arriving.lock().unwrap().insert(id.to_string()) {
            return Err(NodeError(409, "this file is already being received".into()));
        }
        Ok(Self {
            state,
            id: id.to_string(),
        })
    }
}

impl Drop for Arriving<'_> {
    fn drop(&mut self) {
        self.state.arriving.lock().unwrap().remove(&self.id);
    }
}

/// How a storage node runs. The defaults are for real use; tests adjust them.
pub struct NodeOptions {
    /// How often to send a heartbeat (and pick up queued work).
    pub heartbeat_interval: Duration,
    /// How often to check stored files against the library (also done at start).
    pub inventory_interval: Duration,
    /// A move whose fetch keeps being interrupted fails once it has made no
    /// progress for this long. Until then it is retried with each heartbeat,
    /// continuing from the bytes already received.
    pub fetch_patience: Duration,
    /// Stops the node. If `None`, it runs until Ctrl-C or SIGTERM.
    pub shutdown: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl Default for NodeOptions {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_secs(HEARTBEAT_INTERVAL_SECS),
            inventory_interval: Duration::from_secs(INVENTORY_INTERVAL_SECS),
            fetch_patience: Duration::from_secs(10 * 60),
            shutdown: None,
        }
    }
}

/// Partly received files untouched for this long are abandoned.
const STALE_PARTIAL: Duration = Duration::from_secs(7 * 24 * 3600);

pub async fn run(home: Home, mut config: Config, options: NodeOptions) -> anyhow::Result<()> {
    let mut device = config
        .device
        .clone()
        .context("this device has not joined the cloud yet (run `pocketcloud register`)")?;
    home.ensure_dirs()?;
    // Devices registered before network identities existed get one now.
    if device.node_key.is_none() {
        device.node_key = Some(transport::new_node_key());
        config.device = Some(device.clone());
        home.save(&config)?;
    }
    let key = transport::device_key(&device)?;
    let endpoint = transport::bind(&config.network, key, vec![BLOBS_ALPN.to_vec()]).await?;
    let coordinator = Coordinator::new(&config.server, Some(device.token.clone()));
    let (preview_queue, previews_wanted) = tokio::sync::mpsc::unbounded_channel();
    let mut known = Known::default();
    if let Some(kept) = copies::read_library(&home) {
        known.take_library(&kept.copy, &device.id);
    }
    if let Some(kept) = copies::read_peers(&home) {
        known.take_peers(&kept.copy);
    }
    let state = Arc::new(NodeState {
        coordinator,
        device_id: device.id.clone(),
        home: home.clone(),
        endpoint: endpoint.clone(),
        storage: tokio::sync::Mutex::new(()),
        fetching: std::sync::Mutex::new(HashSet::new()),
        arriving: std::sync::Mutex::new(HashSet::new()),
        fetch_slots: tokio::sync::Semaphore::new(MAX_PARALLEL_FETCHES),
        stalled: std::sync::Mutex::new(HashMap::new()),
        fetch_patience: options.fetch_patience,
        removed: AtomicBool::new(false),
        removed_signal: Notify::new(),
        blobs: home.blobs(),
        incoming: home.incoming(),
        orphaned: home.orphaned(),
        previews: home.previews(),
        preview_passes: std::sync::Mutex::new(HashMap::new()),
        preview_slot: tokio::sync::Semaphore::new(1),
        preview_queue,
        backups: home.backups(),
        fetching_backup: AtomicBool::new(false),
        beating: tokio::sync::Mutex::new(()),
        known: std::sync::RwLock::new(known),
        deleting: AtomicBool::new(false),
        fetching_library: AtomicBool::new(false),
        fetching_peers: AtomicBool::new(false),
    });

    // Partly received files are kept so transfers can resume, but not forever.
    purge_older_than(&state.incoming, STALE_PARTIAL).await;
    sweep_previews(&state).await;

    let requested = options.shutdown.unwrap_or_else(|| Box::pin(shutdown_signal()));

    println!("PocketCloud node '{}' is running", device.name);
    println!("  storing files in  {}", state.blobs.display());
    println!("  device identity   {}", endpoint.id());
    println!("  press Ctrl-C to go offline");

    let server = AbortOnDrop(tokio::spawn(accept_loop(state.clone())));
    let heartbeat = AbortOnDrop(tokio::spawn(heartbeat_loop(
        state.clone(),
        options.heartbeat_interval,
    )));
    let inventory = AbortOnDrop(tokio::spawn(inventory_loop(
        state.clone(),
        options.inventory_interval,
    )));
    let previewer = AbortOnDrop(tokio::spawn(preview_loop(state.clone(), previews_wanted)));
    tokio::select! {
        _ = requested => {}
        _ = state.removed_signal.notified() => {}
    }

    // A heartbeat already on its way must be answered before the goodbye is
    // sent: landing after it, it would mark this device online again. Holding
    // the lock also keeps another one from starting.
    let _quiet = tokio::time::timeout(OFFLINE_NOTICE_PATIENCE, state.beating.lock()).await;
    drop(heartbeat);
    drop(inventory);
    drop(previewer);
    drop(server);
    endpoint.close().await;
    if state.removed.load(Ordering::SeqCst) {
        return Err(left_cloud(&home));
    }
    // Tell the coordinator right away instead of waiting for the timeout. Only a
    // courtesy: if the coordinator can't be reached, don't hold up stopping.
    let _ = tokio::time::timeout(OFFLINE_NOTICE_PATIENCE, async {
        loop {
            match state
                .coordinator
                .post_empty::<OkResponse>("/api/devices/offline")
                .await
            {
                Ok(_) => break,
                Err(e) if refused(&e) => break,
                // A connection that broke just now: a new one may work.
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
    })
    .await;
    println!(
        "'{}' is now offline. Its files stay in the library and show as unavailable.",
        device.name
    );
    Ok(())
}

/// This device was removed from the cloud: forget the registration and set its
/// stored files aside (never delete them: it may have been removed by mistake).
fn left_cloud(home: &Home) -> anyhow::Error {
    let mut msg = String::from("this device was removed from your cloud, so it stopped serving files.");
    // No longer this device's to know: the list of files, and of devices.
    copies::forget(home);
    if let Ok(mut config) = home.load() {
        config.device = None;
        if let Err(e) = home.save(&config) {
            msg.push_str(&format!(" (Could not update settings: {e:#}.)"));
        }
    }
    match home.quarantine_blobs() {
        Ok(Some(dir)) => msg.push_str(&format!(
            " The files it was storing were moved to {} (nothing was deleted).",
            dir.display()
        )),
        Ok(None) => {}
        Err(e) => msg.push_str(&format!(" Its stored files could not be moved aside: {e:#}.")),
    }
    msg.push_str(" To rejoin, run `pocketcloud login` and then `pocketcloud register`.");
    anyhow::anyhow!(msg)
}

/// Stops a background task when the owner goes away, however it ends.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// How long a stopping node waits to tell the coordinator it's going offline.
const OFFLINE_NOTICE_PATIENCE: Duration = Duration::from_secs(3);

/// Ctrl-C, or SIGTERM from a service manager.
pub(crate) async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

async fn heartbeat_loop(state: Arc<NodeState>, interval: Duration) {
    let mut connected = None;
    let mut contact = ContactNote::new(&state.home);
    loop {
        let beat = {
            let _beating = state.beating.lock().await;
            heartbeat_once(&state).await
        };
        // Any answer counts, a refusal too: the coordinator is there.
        let answered = match &beat {
            Ok(()) => true,
            Err(e) => failure_status(e).is_some(),
        };
        contact.note(answered).await;
        match beat {
            Ok(()) => {
                if connected != Some(true) {
                    tracing::info!("connected to coordinator");
                }
                connected = Some(true);
            }
            Err(e) if crate::api::failure_status(&e) == Some(401) => {
                tracing::warn!("the coordinator no longer recognises this device: {e:#}");
                state.removed.store(true, Ordering::SeqCst);
                state.removed_signal.notify_one();
                return;
            }
            Err(e) => {
                if connected != Some(false) {
                    tracing::warn!("coordinator unreachable, retrying: {e:#}");
                }
                connected = Some(false);
            }
        }
        tokio::time::sleep(interval).await;
    }
}

/// Keeps [`copies::Contact`] up to date for this device's other programs.
struct ContactNote {
    path: PathBuf,
    written: Option<copies::Contact>,
    last_answer: Option<i64>,
}

impl ContactNote {
    fn new(home: &Home) -> Self {
        let last_answer = copies::read_contact(home).and_then(|c| c.last_answer);
        Self {
            path: copies::contact_path(home),
            written: None,
            last_answer,
        }
    }

    /// The coordinator answered (`true`), or couldn't be reached.
    async fn note(&mut self, answered: bool) {
        let now = now_secs();
        if answered {
            self.last_answer = Some(now);
        }
        let due = match &self.written {
            None => true,
            Some(w) if w.reachable != answered => true,
            // Renewed while unreachable, so a stale note can be told apart.
            Some(w) => !answered && now - w.checked_at >= copies::CONTACT_RENEW_SECS,
        };
        if !due {
            return;
        }
        let contact = copies::Contact {
            reachable: answered,
            last_answer: self.last_answer,
            checked_at: now,
        };
        match copies::store(&self.path, &contact).await {
            Ok(()) => self.written = Some(contact),
            Err(e) => tracing::debug!("couldn't note whether the coordinator answers: {e:#}"),
        }
    }
}

async fn heartbeat_once(state: &Arc<NodeState>) -> anyhow::Result<()> {
    let disk_free_bytes = fs2::available_space(&state.blobs).unwrap_or(0);
    let receiving: Vec<String> = {
        let arriving = state.arriving.lock().unwrap();
        arriving.iter().take(MAX_RECEIVING).cloned().collect()
    };
    let resp: HeartbeatResponse = state
        .coordinator
        .post(
            "/api/devices/heartbeat",
            &HeartbeatRequest {
                node_id: state.endpoint.id().to_string(),
                node_addr: transport::describe(&state.endpoint),
                disk_free_bytes,
                receiving,
            },
        )
        .await?;
    let mut deletes = Vec::new();
    for op in resp.ops {
        match op.kind {
            OpKind::Delete => deletes.push(op),
            OpKind::Fetch => start_fetch(state, op),
            // Work from a newer version: leave it queued.
            OpKind::Unknown => {}
        }
    }
    if !deletes.is_empty() {
        start_deletes(state, deletes);
    }
    if let Some(backup) = resp.backup {
        keep_backup(state, backup);
    }
    if let Some(revisions) = resp.copies {
        refresh_copies(state, &revisions);
    }
    Ok(())
}

/// Delete the files the coordinator asked to, in the background: deleting
/// waits for the storage lock, which a move or a storage check can hold for a
/// while, and heartbeats must keep going meanwhile (or this device would look
/// offline). One round at a time; work not done yet comes again with the next
/// heartbeat, as everything not acknowledged does.
fn start_deletes(state: &Arc<NodeState>, ops: Vec<PendingOp>) {
    if state.deleting.swap(true, Ordering::SeqCst) {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let mut done = Vec::new();
        for op in ops {
            // An unparseable id cannot exist on disk, so there is nothing to delete.
            let deleted = match checked_id(&op.file_id) {
                Ok(id) => {
                    let _guard = state.storage.lock().await;
                    delete_local(&state, &id).await
                }
                Err(_) => true,
            };
            // Only report success; a failed delete is tried again later.
            if deleted {
                done.push(op.id);
            }
        }
        if !done.is_empty() {
            if let Err(e) = ack(&state, done).await {
                tracing::debug!("couldn't confirm deletes yet, will again: {e:#}");
            }
        }
        state.deleting.store(false, Ordering::SeqCst);
    });
}

// ---------- copies of the library and the account's devices ----------

/// Fetch the copies whose revision changed, in the background.
fn refresh_copies(state: &Arc<NodeState>, current: &CopyRevisions) {
    let (library_stale, peers_stale) = {
        let known = state.known.read().unwrap();
        (
            known.library_revision.as_deref() != Some(current.library.as_str()),
            known.peers_revision.as_deref() != Some(current.peers.as_str()),
        )
    };
    if library_stale && !state.fetching_library.swap(true, Ordering::SeqCst) {
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = fetch_library(&state).await {
                tracing::warn!("couldn't update this device's copy of the library: {e:#}");
            }
            state.fetching_library.store(false, Ordering::SeqCst);
        });
    }
    if peers_stale && !state.fetching_peers.swap(true, Ordering::SeqCst) {
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = fetch_peers(&state).await {
                tracing::warn!("couldn't update this device's list of your devices: {e:#}");
            }
            state.fetching_peers.store(false, Ordering::SeqCst);
        });
    }
}

async fn fetch_library(state: &NodeState) -> anyhow::Result<()> {
    let copy: LibraryCopy = state.coordinator.get("/api/devices/library-copy").await?;
    let kept = Kept {
        kept_at: now_secs(),
        copy,
    };
    copies::store(&copies::library_path(&state.home), &kept).await?;
    state
        .known
        .write()
        .unwrap()
        .take_library(&kept.copy, &state.device_id);
    tracing::debug!(revision = %kept.copy.revision, "updated the copy of the library");
    Ok(())
}

async fn fetch_peers(state: &NodeState) -> anyhow::Result<()> {
    let copy: PeersCopy = state.coordinator.get("/api/devices/peers").await?;
    let kept = Kept {
        kept_at: now_secs(),
        copy,
    };
    copies::store(&copies::peers_path(&state.home), &kept).await?;
    state.known.write().unwrap().take_peers(&kept.copy);
    tracing::debug!(revision = %kept.copy.revision, "updated the list of devices");
    Ok(())
}

// ---------- backups of the coordinator ----------

/// How many backups of the coordinator a device keeps (the newest).
pub const KEEP_BACKUPS: usize = 3;

/// A backup this device keeps: when it was taken, and its file.
#[derive(Debug, Clone)]
pub struct HeldBackup {
    pub created_at: i64,
    pub path: PathBuf,
    pub size: u64,
}

/// The backups kept in `dir`, newest first.
pub fn held_backups(dir: &std::path::Path) -> Vec<HeldBackup> {
    let mut held = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(created_at) = name
            .strip_prefix("backup-")
            .and_then(|rest| rest.strip_suffix(".pcbackup"))
            .and_then(|rest| rest.split('-').next())
            .and_then(|t| t.parse::<i64>().ok())
        else {
            continue;
        };
        let meta = entry.metadata().ok();
        held.push((
            HeldBackup {
                created_at,
                path: entry.path(),
                size: meta.as_ref().map(|m| m.len()).unwrap_or(0),
            },
            meta.and_then(|m| m.modified().ok()),
        ));
    }
    // Two backups can be taken in the same second: then the one fetched last is newer.
    held.sort_by(|(a, a_kept), (b, b_kept)| b.created_at.cmp(&a.created_at).then_with(|| b_kept.cmp(a_kept)));
    held.into_iter().map(|(backup, _)| backup).collect()
}

fn backup_name(info: &BackupInfo) -> String {
    format!(
        "backup-{}-{}.pcbackup",
        info.created_at,
        &info.blake3[..16.min(info.blake3.len())]
    )
}

/// Fetch the coordinator's latest backup in the background, unless it is
/// already here or being fetched.
fn keep_backup(state: &Arc<NodeState>, info: BackupInfo) {
    if !is_valid_hash(&info.blake3) || state.backups.join(backup_name(&info)).exists() {
        return;
    }
    if state.fetching_backup.swap(true, Ordering::SeqCst) {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        if let Err(e) = fetch_backup(&state, &info).await {
            tracing::warn!("couldn't keep a backup of the coordinator: {e:#}");
        }
        state.fetching_backup.store(false, Ordering::SeqCst);
    });
}

async fn fetch_backup(state: &NodeState, info: &BackupInfo) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(&state.backups).await?;
    // Leftovers of a fetch that was cut short.
    if let Ok(mut entries) = tokio::fs::read_dir(&state.backups).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.path().extension().is_some_and(|e| e == "tmp") {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }
    if fs2::available_space(&state.backups).unwrap_or(0) < info.size.saturating_mul(2) {
        anyhow::bail!("not enough free space on this device");
    }
    let (status, bytes) = state
        .coordinator
        .forward(reqwest::Method::GET, "/api/backup", None)
        .await?;
    if status != 200 {
        anyhow::bail!("the coordinator answered {status}");
    }
    if bytes.len() as u64 != info.size || blake3::hash(&bytes).to_hex().as_str() != info.blake3 {
        // A newer backup replaced it meanwhile, or it was damaged on the way.
        // The next heartbeat says what's current.
        anyhow::bail!("the backup that arrived isn't the one announced; trying again later");
    }
    let path = state.backups.join(backup_name(info));
    let tmp = path.with_extension("tmp");
    tokio::fs::write(&tmp, &bytes).await?;
    restrict_permissions(&tmp);
    tokio::fs::rename(&tmp, &path).await?;
    tracing::info!(size = info.size, "kept a backup of the coordinator");
    for old in held_backups(&state.backups).into_iter().skip(KEEP_BACKUPS) {
        let _ = tokio::fs::remove_file(&old.path).await;
    }
    Ok(())
}

/// Backups hold the coordinator's key: readable by this user only.
fn restrict_permissions(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

async fn ack(state: &NodeState, op_ids: Vec<i64>) -> anyhow::Result<()> {
    let _: OkResponse = state
        .coordinator
        .post("/api/ops/ack", &AckOpsRequest { op_ids })
        .await?;
    Ok(())
}

/// Remove every local trace of a file. Returns false if something could not be removed.
async fn delete_local(state: &NodeState, id: &str) -> bool {
    let mut ok = true;
    for path in [state.blobs.join(id), state.incoming.join(id)] {
        match tokio::fs::remove_file(&path).await {
            Ok(()) => tracing::info!(file_id = %id, "deleted file"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!("could not delete {}, will retry: {e}", path.display());
                ok = false;
            }
        }
    }
    forget_preview(state, id).await;
    ok
}

/// The coordinator definitely refused (as opposed to "we couldn't reach it").
fn refused(e: &anyhow::Error) -> bool {
    matches!(failure_status(e), Some(s) if (400..500).contains(&s))
}

/// Orphaned files are kept this long before being deleted.
const ORPHAN_KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

async fn inventory_loop(state: Arc<NodeState>, interval: Duration) {
    loop {
        match check_storage(&state).await {
            Ok(()) => {}
            // The heartbeat notices a removal and stops the node.
            Err(e) if failure_status(&e) == Some(401) => return,
            Err(e) => tracing::warn!("storage check skipped: {e:#}"),
        }
        tokio::time::sleep(interval).await;
    }
}

/// Compare the files on disk with what the library expects here.
async fn check_storage(state: &NodeState) -> anyhow::Result<()> {
    {
        // Nothing may arrive or leave between the scan and acting on the answer.
        let _guard = state.storage.lock().await;
        let files = scan_blobs(&state.blobs).await?;
        let resp: InventoryResponse = state
            .coordinator
            .post("/api/devices/inventory", &InventoryRequest { files })
            .await?;
        if resp.missing > 0 {
            tracing::warn!(
                "{} stored file(s) are missing from this device's disk",
                resp.missing
            );
        }
        if resp.restored > 0 {
            tracing::info!("{} missing file(s) found again", resp.restored);
        }
        for id in resp.orphans {
            if let Ok(id) = checked_id(&id) {
                set_aside(state, &id).await;
            }
        }
    }
    purge_older_than(&state.orphaned, ORPHAN_KEEP).await;
    Ok(())
}

/// Every stored file (name and size). Fails rather than return a partial list,
/// which would make files look missing.
async fn scan_blobs(dir: &std::path::Path) -> anyhow::Result<Vec<InventoryEntry>> {
    let mut files = Vec::new();
    let mut entries = tokio::fs::read_dir(dir)
        .await
        .with_context(|| format!("can't read {}", dir.display()))?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        // Only files this app named; anything else isn't ours to report.
        if checked_id(name).ok().as_deref() != Some(name) {
            continue;
        }
        let meta = entry.metadata().await?;
        if meta.is_file() {
            files.push(InventoryEntry {
                id: name.to_string(),
                size: meta.len(),
            });
        }
    }
    Ok(files)
}

/// Move a file the library doesn't expect here out of the way, without deleting it.
async fn set_aside(state: &NodeState, id: &str) {
    let to = state.orphaned.join(id);
    let result = async {
        tokio::fs::create_dir_all(&state.orphaned).await?;
        tokio::fs::rename(state.blobs.join(id), &to).await?;
        // Start the clock for deletion now, not when the file was written.
        let file = std::fs::OpenOptions::new().write(true).open(&to)?;
        file.set_modified(std::time::SystemTime::now())
    }
    .await;
    match result {
        Ok(()) => {
            forget_preview(state, id).await;
            tracing::warn!(
                file_id = %id,
                "this file isn't in your library; moved it to {} (deleted after 7 days)",
                to.display()
            )
        }
        Err(e) => tracing::warn!(file_id = %id, "could not set aside an unexpected file: {e}"),
    }
}

/// Files pulled from other devices at the same time.
const MAX_PARALLEL_FETCHES: usize = 3;

/// How a fetch for a move ended.
enum FetchOutcome {
    /// The file is here and the move is complete.
    Moved,
    /// The coordinator says the move is over (cancelled, failed or already done).
    NotActive,
    /// The move can't succeed; report why.
    Failed(String),
    /// Something was unreachable; try again on a later heartbeat.
    RetryLater(String),
}

/// How many bytes of a file have arrived so far (0 if none).
async fn partial_len(part: &std::path::Path) -> u64 {
    tokio::fs::metadata(part).await.map(|m| m.len()).unwrap_or(0)
}

/// Remove what was received of a file whose move is over without success.
async fn discard_partial(state: &NodeState, file_id: &str) {
    let Ok(id) = checked_id(file_id) else { return };
    // Skip it if a transfer of the same file is running: that one owns it.
    let Ok(_arriving) = Arriving::claim(state, &id) else {
        return;
    };
    match tokio::fs::remove_file(state.incoming.join(&id)).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(file_id = %id, "could not remove a partly received file: {e}"),
    }
}

/// Start a fetch job in the background, unless it is already running.
fn start_fetch(state: &Arc<NodeState>, op: PendingOp) {
    if !state.fetching.lock().unwrap().insert(op.id) {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let _slot = state.fetch_slots.acquire().await;
        let outcome = match &op.relocation_id {
            Some(rid) => fetch_for_move(&state, rid, &op.file_id).await,
            None => FetchOutcome::NotActive,
        };
        if !matches!(outcome, FetchOutcome::RetryLater(_)) {
            if let Some(rid) = &op.relocation_id {
                state.stalled.lock().unwrap().remove(rid);
            }
        }
        if matches!(outcome, FetchOutcome::NotActive | FetchOutcome::Failed(_)) {
            discard_partial(&state, &op.file_id).await;
        }
        let finished = match outcome {
            FetchOutcome::Moved => {
                tracing::info!(file_id = %op.file_id, "file moved to this device");
                true
            }
            FetchOutcome::NotActive => true,
            FetchOutcome::Failed(why) => {
                tracing::warn!(file_id = %op.file_id, "move failed: {why}");
                let rid = op.relocation_id.clone().unwrap_or_default();
                let report: anyhow::Result<OkResponse> = state
                    .coordinator
                    .post(
                        &format!("/api/relocations/{rid}/fail"),
                        &RelocationFailure { error: why },
                    )
                    .await;
                report.is_ok()
            }
            FetchOutcome::RetryLater(why) => {
                tracing::warn!(file_id = %op.file_id, "move paused, will retry: {why}");
                false
            }
        };
        if finished {
            if let Err(e) = ack(&state, vec![op.id]).await {
                tracing::warn!("could not acknowledge finished move, will retry: {e:#}");
            }
        }
        state.fetching.lock().unwrap().remove(&op.id);
    });
}

/// Pull a file from the device that holds it, verify it, then ask the coordinator
/// to make this device its home. The old copy is only deleted after that succeeds.
async fn fetch_for_move(state: &NodeState, relocation_id: &str, file_id: &str) -> FetchOutcome {
    let Ok(id) = checked_id(file_id) else {
        return FetchOutcome::Failed("invalid file id".into());
    };
    let source: RelocationSource = match state
        .coordinator
        .post_empty(&format!("/api/relocations/{relocation_id}/source"))
        .await
    {
        Ok(s) => s,
        Err(e) if refused(&e) => return FetchOutcome::NotActive,
        Err(e) => return FetchOutcome::RetryLater(format!("{e:#}")),
    };
    if source.file_id != id {
        return FetchOutcome::Failed("the coordinator named a different file".into());
    }
    if fs2::available_space(&state.blobs).unwrap_or(0) < source.size {
        return FetchOutcome::Failed("not enough disk space on the receiving device".into());
    }

    let _arriving = match Arriving::claim(state, &id) {
        Ok(a) => a,
        Err(e) => return FetchOutcome::RetryLater(e.1),
    };
    let part = state.incoming.join(&id);
    let attempt_started = Instant::now();
    let had = partial_len(&part).await;
    let fetched = transport::download(
        &state.endpoint,
        &source.node_id,
        &source.node_addr,
        &id,
        &source.ticket,
        &part,
        source.size,
        &source.blake3,
    )
    .await;
    match fetched {
        Ok(_) => {}
        Err(TransferError::Refused { message, .. }) => {
            return FetchOutcome::Failed(format!("the device holding the file refused: {message}"))
        }
        Err(TransferError::Corrupt(message)) => return FetchOutcome::Failed(message),
        Err(TransferError::Interrupted(message)) => {
            // Keep what arrived and try again later, unless this has stopped
            // getting anywhere.
            let progressed = partial_len(&part).await > had;
            let mut stalled = state.stalled.lock().unwrap();
            let since = stalled
                .entry(relocation_id.to_string())
                .or_insert(attempt_started);
            if progressed {
                *since = Instant::now();
            }
            if since.elapsed() >= state.fetch_patience {
                return FetchOutcome::Failed(format!(
                    "couldn't reach the device holding the file: {message}"
                ));
            }
            return FetchOutcome::RetryLater(format!(
                "lost the connection to the device holding the file: {message}"
            ));
        }
    }

    let _guard = state.storage.lock().await;
    let dest = state.blobs.join(&id);
    if let Err(e) = tokio::fs::rename(&part, &dest).await {
        let _ = tokio::fs::remove_file(&part).await;
        return FetchOutcome::Failed(format!("couldn't store the file: {e}"));
    }
    let complete: anyhow::Result<OkResponse> = state
        .coordinator
        .post(
            &format!("/api/relocations/{relocation_id}/complete"),
            &CommitRequest {
                blake3: source.blake3.clone(),
            },
        )
        .await;
    match complete {
        Ok(_) => {
            let _ = state.preview_queue.send(id.clone());
            FetchOutcome::Moved
        }
        Err(e) if refused(&e) => {
            // The move was called off; this copy is not the file's home.
            let _ = tokio::fs::remove_file(&dest).await;
            FetchOutcome::NotActive
        }
        // Unknown whether it went through: keep the copy. A retry finds out (the
        // move is either still pending, or done and this is now the file's home).
        Err(e) => FetchOutcome::RetryLater(format!("{e:#}")),
    }
}

// ---------- serving other devices ----------

/// Accept connections from other devices for as long as the node runs.
async fn accept_loop(state: Arc<NodeState>) {
    while let Some(incoming) = state.endpoint.accept().await {
        let state = state.clone();
        tokio::spawn(async move {
            match incoming.await {
                Ok(conn) => serve_connection(state, conn).await,
                Err(e) => tracing::debug!("incoming connection failed: {e}"),
            }
        });
    }
}

async fn serve_connection(state: Arc<NodeState>, conn: Connection) {
    let peer = conn.remote_id().to_string();
    while let Ok((send, recv)) = conn.accept_bi().await {
        let state = state.clone();
        let peer = peer.clone();
        tokio::spawn(async move { serve_stream(&state, &peer, send, recv).await });
    }
}

/// One transfer: read the request, check its ticket, then receive or send the file.
async fn serve_stream(state: &NodeState, peer: &str, mut send: SendStream, mut recv: RecvStream) {
    let request: TransferRequest = match transport::read_message(&mut recv).await {
        Ok(r) => r,
        Err(e) => {
            let _ =
                transport::write_message(&mut send, &TransferReply::error(400, format!("bad request: {e}")))
                    .await;
            let _ = send.finish();
            return;
        }
    };
    let result = match request.kind {
        RequestKind::Upload if request.pass.is_some() => Err(NodeError(
            403,
            "a pass only lets you read files; storing one needs the coordinator".into(),
        )),
        RequestKind::Upload => receive_file(state, peer, &request, &mut send, &mut recv).await,
        RequestKind::Download => send_file(state, peer, &request, &mut send).await,
        RequestKind::Preview => send_preview(state, peer, &request, &mut send).await,
    };
    if let Err(NodeError(status, message)) = result {
        let _ = transport::write_message(&mut send, &TransferReply::error(status, message)).await;
    }
    let _ = send.finish();
    // Give the reply a moment to leave before the stream is dropped.
    let _ = tokio::time::timeout(Duration::from_secs(5), send.stopped()).await;
}

/// Ask the coordinator whether this ticket lets `peer` make this transfer.
async fn authorize(
    state: &NodeState,
    request: &TransferRequest,
    peer: &str,
    file_id: &str,
) -> NodeResult<RedeemTicketResponse> {
    let info: RedeemTicketResponse = state
        .coordinator
        .post(
            "/api/tickets/redeem",
            &RedeemTicketRequest {
                ticket: request.ticket.clone(),
                peer_node_id: peer.to_string(),
            },
        )
        .await
        .map_err(|e| {
            if refused(&e) {
                NodeError(403, format!("{e:#}"))
            } else {
                NodeError(502, format!("this device can't reach the coordinator: {e:#}"))
            }
        })?;
    if info.file_id != file_id || Some(info.kind) != request.kind.ticket_kind() {
        return Err(NodeError(403, "ticket is not for this transfer".into()));
    }
    Ok(info)
}

/// Check a read pass presented by `peer` for `file_id`, using what this device
/// knows of its account. Returns the file's size and BLAKE3 hash.
fn authorize_pass(
    state: &NodeState,
    pass: &ReadPass,
    peer: &str,
    file_id: &str,
) -> NodeResult<(u64, String)> {
    pass.check(peer, now_secs()).map_err(|m| NodeError(403, m))?;
    let known = state.known.read().unwrap();
    if known.peers_revision.is_none() || known.library_revision.is_none() {
        return Err(NodeError(
            503,
            "this device doesn't know your library yet: it needs to reach the coordinator once".into(),
        ));
    }
    if !known.devices.contains(&pass.device) {
        return Err(NodeError(
            403,
            "the device that gave this pass isn't one of your cloud's devices (or was removed from it)"
                .into(),
        ));
    }
    known.files_here.get(file_id).cloned().ok_or_else(|| {
        NodeError(
            404,
            "this device doesn't have that file to share (as far as its copy of the library says)".into(),
        )
    })
}

/// Accept a file from another device: append to whatever an earlier attempt
/// left, verify size and hash, then confirm with the coordinator. Bytes are
/// stored exactly as sent.
async fn receive_file(
    state: &NodeState,
    peer: &str,
    request: &TransferRequest,
    send: &mut SendStream,
    recv: &mut RecvStream,
) -> NodeResult<()> {
    let id = checked_id(&request.file_id)?;
    let info = authorize(state, request, peer, &id).await?;
    let _arriving = Arriving::claim(state, &id)?;

    let part = state.incoming.join(&id);
    let dest = state.blobs.join(&id);
    {
        // An earlier attempt stored the file but couldn't confirm it (the upload
        // is still unfinished, or the ticket would have been refused): check it
        // again instead of receiving it all again.
        let _guard = state.storage.lock().await;
        if !tokio::fs::try_exists(&part).await? && tokio::fs::try_exists(&dest).await? {
            tokio::fs::rename(&dest, &part).await?;
        }
    }
    let (mut hasher, mut have) = transport::hash_prefix(&part).await?;
    if have > info.size {
        tokio::fs::remove_file(&part).await?;
        hasher = blake3::Hasher::new();
        have = 0;
    }
    let free = fs2::available_space(&state.blobs).unwrap_or(0);
    if info.size - have > free {
        return Err(NodeError(507, "this device's disk is full".into()));
    }
    let ready = TransferReply {
        offset: have,
        ..TransferReply::ok()
    };
    transport::write_message(send, &ready)
        .await
        .map_err(|e| NodeError(500, format!("{e}")))?;

    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&part)
        .await?;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = match recv.read(&mut buf).await {
            Ok(Some(n)) => n,
            Ok(None) => break,
            Err(e) => {
                // Keep what arrived: the sender can resume from here.
                let _ = file.flush().await;
                return Err(NodeError(500, format!("transfer interrupted: {e}")));
            }
        };
        if have + n as u64 > info.size {
            drop(file);
            let _ = tokio::fs::remove_file(&part).await;
            return Err(NodeError(400, "more data than announced".into()));
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n]).await?;
        have += n as u64;
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    if have != info.size {
        // Keep it: the sender can resume.
        return Err(NodeError(
            400,
            format!("transfer incomplete: got {have} of {} bytes", info.size),
        ));
    }
    if hasher.finalize().to_hex().as_str() != info.blake3 {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(NodeError(400, "content does not match its hash".into()));
    }

    let _guard = state.storage.lock().await;
    if let Err(e) = tokio::fs::rename(&part, &dest).await {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(e.into());
    }
    let commit: anyhow::Result<OkResponse> = state
        .coordinator
        .post(
            &format!("/api/files/{id}/commit"),
            &CommitRequest {
                blake3: info.blake3.clone(),
            },
        )
        .await;
    match commit {
        Ok(_) => {
            tracing::info!(file_id = %id, size = info.size, "stored file");
            let _ = state.preview_queue.send(id.clone());
            transport::write_message(send, &TransferReply::ok())
                .await
                .map_err(|e| NodeError(500, format!("{e}")))
        }
        Err(e) if refused(&e) => {
            // The coordinator won't take it (e.g. it was deleted meanwhile): drop the bytes.
            let _ = tokio::fs::remove_file(&dest).await;
            Err(NodeError(409, format!("upload not accepted: {e:#}")))
        }
        // Unknown whether the coordinator recorded it, so the bytes stay. If it
        // didn't, the unfinished upload expires and the device is told to delete them.
        Err(e) => Err(NodeError(
            502,
            format!("the file was stored but couldn't be confirmed: {e:#}"),
        )),
    }
}

/// Serve an original file to another device, from the offset it asks for.
async fn send_file(
    state: &NodeState,
    peer: &str,
    request: &TransferRequest,
    send: &mut SendStream,
) -> NodeResult<()> {
    let id = checked_id(&request.file_id)?;
    let size = match &request.pass {
        Some(pass) => authorize_pass(state, pass, peer, &id)?.0,
        None => authorize(state, request, peer, &id).await?.size,
    };
    let path = state.blobs.join(&id);
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(NodeError(404, "the file is missing from this device".into()))
        }
        Err(e) => return Err(e.into()),
    };
    let len = file.metadata().await?.len();
    if len != size {
        return Err(NodeError(409, "the stored copy has the wrong size".into()));
    }
    if request.offset > len {
        return Err(NodeError(400, "asked to start past the end of the file".into()));
    }
    let ready = TransferReply {
        size: len,
        ..TransferReply::ok()
    };
    let io = |e: anyhow::Error| NodeError(500, format!("{e}"));
    transport::write_message(send, &ready).await.map_err(io)?;
    file.seek(std::io::SeekFrom::Start(request.offset)).await?;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if send.write_all(&buf[..n]).await.is_err() {
            // The requester went away; it can resume later.
            break;
        }
    }
    Ok(())
}

// ---------- previews ----------

/// Most preview tickets remembered at once.
const MAX_PREVIEW_PASSES: usize = 1024;

/// Ask the coordinator (unless it already said so recently) whether this
/// preview ticket lets `peer` fetch previews from this device.
async fn authorize_preview(state: &NodeState, request: &TransferRequest, peer: &str) -> NodeResult<()> {
    let key = (request.ticket.clone(), peer.to_string());
    let now = Instant::now();
    if let Some(until) = state.preview_passes.lock().unwrap().get(&key) {
        if *until > now {
            return Ok(());
        }
    }
    let answer: RedeemPreviewTicketResponse = state
        .coordinator
        .post(
            "/api/preview-tickets/redeem",
            &RedeemPreviewTicketRequest {
                ticket: request.ticket.clone(),
                peer_node_id: peer.to_string(),
            },
        )
        .await
        .map_err(|e| {
            if refused(&e) {
                NodeError(403, format!("{e:#}"))
            } else {
                NodeError(502, format!("this device can't reach the coordinator: {e:#}"))
            }
        })?;
    let lifetime = Duration::from_secs(answer.expires_in.min(PREVIEW_PASS_MAX_SECS));
    let mut passes = state.preview_passes.lock().unwrap();
    passes.retain(|_, until| *until > now);
    if passes.len() >= MAX_PREVIEW_PASSES {
        passes.clear();
    }
    passes.insert(key, now + lifetime);
    Ok(())
}

/// The refusal for a file that has no preview (it isn't a picture this app can
/// read). Unlike 404 (not stored here), this answer doesn't change.
pub const PREVIEW_NONE_STATUS: u16 = 415;

/// A remembered preview ticket is trusted for at most this long.
const PREVIEW_PASS_MAX_SECS: u64 = 30 * 60;

/// Send the preview of a stored file, making it first if needed.
async fn send_preview(
    state: &NodeState,
    peer: &str,
    request: &TransferRequest,
    send: &mut SendStream,
) -> NodeResult<()> {
    let id = checked_id(&request.file_id)?;
    match &request.pass {
        Some(pass) => {
            authorize_pass(state, pass, peer, &id)?;
        }
        None => authorize_preview(state, request, peer).await?,
    }
    let Some(bytes) = preview_of(state, &id).await? else {
        return Err(NodeError(PREVIEW_NONE_STATUS, "this file has no preview".into()));
    };
    let ready = TransferReply {
        size: bytes.len() as u64,
        ..TransferReply::ok()
    };
    let io = |e: anyhow::Error| NodeError(500, format!("{e}"));
    transport::write_message(send, &ready).await.map_err(io)?;
    // The requester may have gone away; nothing to do about it.
    let _ = send.write_all(&bytes).await;
    Ok(())
}

fn preview_paths(state: &NodeState, id: &str) -> (PathBuf, PathBuf) {
    (
        state.previews.join(format!("{id}.jpg")),
        state.previews.join(format!("{id}.none")),
    )
}

/// The preview of stored file `id`: made earlier, or made now. `None` if the
/// file isn't a picture this app can read.
async fn preview_of(state: &NodeState, id: &str) -> NodeResult<Option<Vec<u8>>> {
    let (jpg, none) = preview_paths(state, id);
    let blob = state.blobs.join(id);
    if !tokio::fs::try_exists(&blob).await.unwrap_or(false) {
        return Err(NodeError(404, "the file isn't stored on this device".into()));
    }
    if let Some(found) = read_preview(&jpg, &none).await? {
        return Ok(found);
    }
    let _slot = state.preview_slot.acquire().await;
    // It may have been made while waiting.
    if let Some(found) = read_preview(&jpg, &none).await? {
        return Ok(found);
    }
    let made = tokio::task::spawn_blocking({
        let blob = blob.clone();
        move || crate::preview::make(&blob)
    })
    .await
    .map_err(|e| NodeError(500, format!("making the preview failed: {e}")))?;
    let made = match made {
        Ok(made) => made,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(NodeError(404, "the file isn't stored on this device".into()))
        }
        Err(e) => return Err(e.into()),
    };
    let (path, bytes): (&PathBuf, &[u8]) = match &made {
        Some(bytes) => (&jpg, bytes),
        None => (&none, b""),
    };
    // Written under another name first, so a half-written preview is never served.
    let tmp = state.previews.join(format!("{id}.tmp"));
    tokio::fs::create_dir_all(&state.previews).await?;
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, path).await?;
    // The file may have been deleted meanwhile; then its preview goes too.
    if !tokio::fs::try_exists(&blob).await.unwrap_or(false) {
        forget_preview(state, id).await;
    }
    Ok(made)
}

/// `Some(preview)` if it was made already (`Some(None)`: the file has none).
async fn read_preview(jpg: &std::path::Path, none: &std::path::Path) -> NodeResult<Option<Option<Vec<u8>>>> {
    match tokio::fs::read(jpg).await {
        Ok(bytes) => return Ok(Some(Some(bytes))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if tokio::fs::try_exists(none).await.unwrap_or(false) {
        return Ok(Some(None));
    }
    Ok(None)
}

/// Remove a file's preview (it was deleted or set aside).
async fn forget_preview(state: &NodeState, id: &str) {
    let (jpg, none) = preview_paths(state, id);
    for path in [jpg, none] {
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("could not remove {}: {e}", path.display()),
        }
    }
}

/// Make previews of newly stored files, one after another.
async fn preview_loop(state: Arc<NodeState>, mut wanted: tokio::sync::mpsc::UnboundedReceiver<String>) {
    while let Some(id) = wanted.recv().await {
        if let Err(NodeError(_, why)) = preview_of(&state, &id).await {
            tracing::debug!(file_id = %id, "no preview made: {why}");
        }
    }
}

/// Remove previews whose files are no longer here, and leftovers of previews
/// that were being written when the app stopped. Then queue previews for the
/// stored files that don't have one yet (stored before previews existed, or
/// while the app was stopped), to be made in the background.
async fn sweep_previews(state: &NodeState) {
    let Ok(mut entries) = tokio::fs::read_dir(&state.previews).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let keep = match (
            path.file_stem().and_then(|s| s.to_str()),
            path.extension().and_then(|s| s.to_str()),
        ) {
            (Some(stem), Some("jpg" | "none")) => {
                checked_id(stem).ok().as_deref() == Some(stem)
                    && tokio::fs::try_exists(state.blobs.join(stem))
                        .await
                        .unwrap_or(false)
            }
            _ => false,
        };
        if !keep {
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
    let Ok(mut stored) = tokio::fs::read_dir(&state.blobs).await else {
        return;
    };
    while let Ok(Some(entry)) = stored.next_entry().await {
        let name = entry.file_name();
        let Some(id) = name.to_str() else { continue };
        if checked_id(id).ok().as_deref() != Some(id) {
            continue;
        }
        let (jpg, none) = preview_paths(state, id);
        if !jpg.exists() && !none.exists() {
            let _ = state.preview_queue.send(id.to_string());
        }
    }
}

/// Delete files in `dir` that haven't changed for longer than `age`.
async fn purge_older_than(dir: &std::path::Path, age: Duration) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    let cutoff = std::time::SystemTime::now() - age;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let old = entry
            .metadata()
            .await
            .and_then(|m| m.modified())
            .is_ok_and(|t| t < cutoff);
        if old {
            match tokio::fs::remove_file(entry.path()).await {
                Ok(()) => tracing::info!("deleted {} (unused for a long time)", entry.path().display()),
                Err(e) => tracing::warn!("could not delete {}: {e}", entry.path().display()),
            }
        }
    }
}
