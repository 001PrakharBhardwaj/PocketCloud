//! The storage node: the part of every device that stores files for the cloud
//! and hands them to the user's other devices.
//!
//! Phase 0 transport is plain HTTP between devices. That works on a home
//! network or across networks through a private mesh like Tailscale. Phase 2
//! replaces it with direct encrypted QUIC (iroh) with NAT traversal.

use crate::api::failure_status;
use crate::api::Coordinator;
use crate::config::{Config, DeviceConfig, Home};
use anyhow::Context;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use futures::StreamExt;
use pocketcloud_proto::*;
use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;
use tokio_util::io::ReaderStream;

struct NodeState {
    coordinator: Coordinator,
    http: reqwest::Client,
    /// Held while the set of stored files changes (a file arriving, being
    /// confirmed, or deleted), so those steps never interleave.
    storage: tokio::sync::Mutex<()>,
    /// Fetch jobs (by op id) currently running, so a job is never started twice.
    fetching: std::sync::Mutex<HashSet<i64>>,
    /// Limits how many files are pulled from other devices at once.
    fetch_slots: tokio::sync::Semaphore,
    /// Set when the coordinator says this device is no longer part of the cloud.
    removed: AtomicBool,
    removed_signal: Notify,
    blobs: PathBuf,
    incoming: PathBuf,
    orphaned: PathBuf,
}

struct NodeError(StatusCode, String);

impl IntoResponse for NodeError {
    fn into_response(self) -> Response {
        (self.0, Json(ApiError { error: self.1 })).into_response()
    }
}

impl From<std::io::Error> for NodeError {
    fn from(e: std::io::Error) -> Self {
        tracing::error!("storage error: {e}");
        NodeError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage error on device".into(),
        )
    }
}

type NodeResult<T> = Result<T, NodeError>;

/// File ids are UUIDs. Checking that keeps a request from naming a path outside our folders.
fn checked_id(id: &str) -> NodeResult<String> {
    uuid::Uuid::parse_str(id)
        .map(|u| u.to_string())
        .map_err(|_| NodeError(StatusCode::BAD_REQUEST, "invalid file id".into()))
}

/// How a storage node runs. The defaults are for real use; tests adjust them.
pub struct NodeOptions {
    /// A socket that is already bound. If `None`, the node binds its configured address.
    pub listener: Option<tokio::net::TcpListener>,
    /// How often to send a heartbeat (and pick up queued work).
    pub heartbeat_interval: Duration,
    /// How often to check stored files against the library (also done at start).
    pub inventory_interval: Duration,
    /// Stops the node. If `None`, it runs until Ctrl-C or SIGTERM.
    pub shutdown: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl Default for NodeOptions {
    fn default() -> Self {
        Self {
            listener: None,
            heartbeat_interval: Duration::from_secs(HEARTBEAT_INTERVAL_SECS),
            inventory_interval: Duration::from_secs(INVENTORY_INTERVAL_SECS),
            shutdown: None,
        }
    }
}

pub async fn run(home: Home, config: Config, options: NodeOptions) -> anyhow::Result<()> {
    let device = config
        .device
        .clone()
        .context("this device has not joined the cloud yet (run `pocketcloud register`)")?;
    home.ensure_dirs()?;
    let coordinator = Coordinator::new(&config.server, Some(device.token.clone()));
    let state = Arc::new(NodeState {
        coordinator,
        http: crate::api::http_client(),
        storage: tokio::sync::Mutex::new(()),
        fetching: std::sync::Mutex::new(HashSet::new()),
        fetch_slots: tokio::sync::Semaphore::new(MAX_PARALLEL_FETCHES),
        removed: AtomicBool::new(false),
        removed_signal: Notify::new(),
        blobs: home.blobs(),
        incoming: home.incoming(),
        orphaned: home.orphaned(),
    });

    // Uploads cut off by an earlier shutdown can't be resumed in Phase 0.
    if let Ok(mut entries) = tokio::fs::read_dir(&state.incoming).await {
        while let Ok(Some(e)) = entries.next_entry().await {
            let _ = tokio::fs::remove_file(e.path()).await;
        }
    }

    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/blobs/{id}", put(receive_file).get(send_file))
        .layer(DefaultBodyLimit::disable())
        .with_state(state.clone());

    let listener = match options.listener {
        Some(l) => l,
        None => tokio::net::TcpListener::bind(&device.listen)
            .await
            .with_context(|| format!("cannot listen on {}", device.listen))?,
    };
    let requested = options.shutdown.unwrap_or_else(|| Box::pin(shutdown_signal()));
    let watcher = state.clone();
    let shutdown = async move {
        tokio::select! {
            _ = requested => {}
            _ = watcher.removed_signal.notified() => {}
        }
    };

    println!("PocketCloud node '{}' is running", device.name);
    println!("  storing files in  {}", state.blobs.display());
    println!("  reachable at      {}", device.endpoint);
    println!("  press Ctrl-C to go offline");

    let heartbeat = AbortOnDrop(tokio::spawn(heartbeat_loop(
        state.clone(),
        device.clone(),
        options.heartbeat_interval,
    )));
    let inventory = AbortOnDrop(tokio::spawn(inventory_loop(
        state.clone(),
        options.inventory_interval,
    )));
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;

    drop(heartbeat);
    drop(inventory);
    if state.removed.load(Ordering::SeqCst) {
        return Err(left_cloud(&home));
    }
    // Tell the coordinator right away instead of waiting for the timeout.
    let _: Result<OkResponse, _> = state.coordinator.post_empty("/api/devices/offline").await;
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

/// Ctrl-C, or SIGTERM from a service manager.
async fn shutdown_signal() {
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

async fn heartbeat_loop(state: Arc<NodeState>, device: DeviceConfig, interval: Duration) {
    let mut connected = None;
    loop {
        match heartbeat_once(&state, &device).await {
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

async fn heartbeat_once(state: &Arc<NodeState>, device: &DeviceConfig) -> anyhow::Result<()> {
    let disk_free_bytes = fs2::available_space(&state.blobs).unwrap_or(0);
    let resp: HeartbeatResponse = state
        .coordinator
        .post(
            "/api/devices/heartbeat",
            &HeartbeatRequest {
                endpoint: device.endpoint.clone(),
                disk_free_bytes,
            },
        )
        .await?;
    let mut done = Vec::new();
    for op in resp.ops {
        match op.kind {
            OpKind::Delete => {
                // An unparseable id cannot exist on disk, so there is nothing to delete.
                let deleted = match checked_id(&op.file_id) {
                    Ok(id) => {
                        let _guard = state.storage.lock().await;
                        delete_local(state, &id).await
                    }
                    Err(_) => true,
                };
                // Only report success; a failed delete is retried on the next heartbeat.
                if deleted {
                    done.push(op.id);
                }
            }
            OpKind::Fetch => start_fetch(state, op),
            // Work from a newer version: leave it queued.
            OpKind::Unknown => {}
        }
    }
    if !done.is_empty() {
        ack(state, done).await?;
    }
    Ok(())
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
    purge_orphans(&state.orphaned).await;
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
        Ok(()) => tracing::warn!(
            file_id = %id,
            "this file isn't in your library; moved it to {} (deleted after 7 days)",
            to.display()
        ),
        Err(e) => tracing::warn!(file_id = %id, "could not set aside an unexpected file: {e}"),
    }
}

/// Delete set-aside files once they have been kept long enough.
async fn purge_orphans(dir: &std::path::Path) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    let cutoff = std::time::SystemTime::now() - ORPHAN_KEEP;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let old = entry
            .metadata()
            .await
            .and_then(|m| m.modified())
            .is_ok_and(|t| t < cutoff);
        if old {
            match tokio::fs::remove_file(entry.path()).await {
                Ok(()) => tracing::info!("deleted {} (set aside 7 days ago)", entry.path().display()),
                Err(e) => tracing::warn!("could not delete {}: {e}", entry.path().display()),
            }
        }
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

    let resp = match state
        .http
        .get(format!("{}/blobs/{id}", source.endpoint))
        .header(TICKET_HEADER, &source.ticket)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return FetchOutcome::Failed(format!("couldn't reach the device holding the file: {e}")),
    };
    let resp = match crate::api::check(resp).await {
        Ok(r) => r,
        Err(e) => return FetchOutcome::Failed(format!("the device holding the file refused: {e:#}")),
    };

    let tmp = state.incoming.join(&id);
    let mut file = match create_new(&tmp).await {
        Ok(f) => f,
        Err(e) => return FetchOutcome::RetryLater(e.1),
    };
    if let Err(e) = write_verified(&mut file, resp.bytes_stream(), source.size, &source.blake3).await {
        drop(file);
        let _ = tokio::fs::remove_file(&tmp).await;
        return FetchOutcome::Failed(e.1);
    }
    drop(file);

    let _guard = state.storage.lock().await;
    let dest = state.blobs.join(&id);
    if let Err(e) = tokio::fs::rename(&tmp, &dest).await {
        let _ = tokio::fs::remove_file(&tmp).await;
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
        Ok(_) => FetchOutcome::Moved,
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

/// Ask the coordinator whether the presented ticket allows this transfer.
async fn authorize(
    state: &NodeState,
    headers: &HeaderMap,
    file_id: &str,
    kind: TicketKind,
) -> NodeResult<RedeemTicketResponse> {
    let ticket = headers
        .get(TICKET_HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| NodeError(StatusCode::UNAUTHORIZED, "missing transfer ticket".into()))?;
    let info: RedeemTicketResponse = state
        .coordinator
        .post(
            "/api/tickets/redeem",
            &RedeemTicketRequest {
                ticket: ticket.to_string(),
            },
        )
        .await
        .map_err(|e| {
            if refused(&e) {
                NodeError(StatusCode::FORBIDDEN, format!("{e:#}"))
            } else {
                NodeError(
                    StatusCode::BAD_GATEWAY,
                    format!("this device can't reach the coordinator: {e:#}"),
                )
            }
        })?;
    if info.file_id != file_id || info.kind != kind {
        return Err(NodeError(
            StatusCode::FORBIDDEN,
            "ticket is not for this transfer".into(),
        ));
    }
    Ok(info)
}

/// Create a file that must not exist yet (so two transfers of one file can't collide).
async fn create_new(path: &std::path::Path) -> NodeResult<tokio::fs::File> {
    match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
    {
        Ok(f) => Ok(f),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(NodeError(
            StatusCode::CONFLICT,
            "this file is already being received".into(),
        )),
        Err(e) => Err(e.into()),
    }
}

/// Accept a file from another device: stream it to disk, verify size and hash,
/// then confirm with the coordinator. Bytes are stored exactly as sent.
async fn receive_file(
    State(state): State<Arc<NodeState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> NodeResult<Json<OkResponse>> {
    let id = checked_id(&id)?;
    let info = authorize(&state, &headers, &id, TicketKind::Upload).await?;

    let free = fs2::available_space(&state.blobs).unwrap_or(0);
    if info.size > free {
        return Err(NodeError(
            StatusCode::INSUFFICIENT_STORAGE,
            "this device's disk is full".into(),
        ));
    }

    let tmp = state.incoming.join(&id);
    let mut file = create_new(&tmp).await?;
    if let Err(e) = write_verified(&mut file, body.into_data_stream(), info.size, &info.blake3).await {
        drop(file);
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }
    drop(file);

    let _guard = state.storage.lock().await;
    let dest = state.blobs.join(&id);
    if let Err(e) = tokio::fs::rename(&tmp, &dest).await {
        let _ = tokio::fs::remove_file(&tmp).await;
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
            Ok(Json(OkResponse { ok: true }))
        }
        Err(e) if refused(&e) => {
            // The coordinator won't take it (e.g. it was deleted meanwhile): drop the bytes.
            let _ = tokio::fs::remove_file(&dest).await;
            Err(NodeError(
                StatusCode::CONFLICT,
                format!("upload not accepted: {e:#}"),
            ))
        }
        // Unknown whether the coordinator recorded it, so the bytes stay. If it
        // didn't, the unfinished upload expires and the device is told to delete them.
        Err(e) => Err(NodeError(
            StatusCode::BAD_GATEWAY,
            format!("the file was stored but couldn't be confirmed: {e:#}"),
        )),
    }
}

/// Stream data into `file`, checking it is exactly `size` bytes with the given BLAKE3 hash.
async fn write_verified<S, B, E>(
    file: &mut tokio::fs::File,
    mut stream: S,
    size: u64,
    blake3: &str,
) -> NodeResult<()>
where
    S: futures::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    let mut hasher = blake3::Hasher::new();
    let mut received: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| NodeError(StatusCode::BAD_REQUEST, format!("transfer interrupted: {e}")))?;
        let chunk = chunk.as_ref();
        received += chunk.len() as u64;
        if received > size {
            return Err(NodeError(
                StatusCode::BAD_REQUEST,
                "more data than announced".into(),
            ));
        }
        hasher.update(chunk);
        file.write_all(chunk).await?;
    }
    file.sync_all().await?;
    if received != size {
        return Err(NodeError(
            StatusCode::BAD_REQUEST,
            format!("transfer incomplete: got {received} of {size} bytes"),
        ));
    }
    if hasher.finalize().to_hex().as_str() != blake3 {
        return Err(NodeError(
            StatusCode::BAD_REQUEST,
            "content does not match its hash".into(),
        ));
    }
    Ok(())
}

/// Serve an original file to another device.
async fn send_file(
    State(state): State<Arc<NodeState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> NodeResult<Response> {
    let id = checked_id(&id)?;
    let info = authorize(&state, &headers, &id, TicketKind::Download).await?;
    let path = state.blobs.join(&id);
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(NodeError(
                StatusCode::NOT_FOUND,
                "the file is missing from this device".into(),
            ))
        }
        Err(e) => return Err(e.into()),
    };
    let len = file.metadata().await?.len();
    if len != info.size {
        return Err(NodeError(
            StatusCode::CONFLICT,
            "the stored copy has the wrong size".into(),
        ));
    }
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::CONTENT_LENGTH, len.to_string()),
        ],
        Body::from_stream(ReaderStream::with_capacity(file, 256 * 1024)),
    )
        .into_response())
}
