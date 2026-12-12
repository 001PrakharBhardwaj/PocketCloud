//! The storage node: the part of every device that stores files for the cloud
//! and hands them to the user's other devices.
//!
//! Phase 0 transport is plain HTTP between devices. That works on a home
//! network or across networks through a private mesh like Tailscale. Phase 2
//! replaces it with direct encrypted QUIC (iroh) with NAT traversal.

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
    /// Set when the coordinator says this device is no longer part of the cloud.
    removed: AtomicBool,
    removed_signal: Notify,
    blobs: PathBuf,
    incoming: PathBuf,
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
    /// Stops the node. If `None`, it runs until Ctrl-C or SIGTERM.
    pub shutdown: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl Default for NodeOptions {
    fn default() -> Self {
        Self {
            listener: None,
            heartbeat_interval: Duration::from_secs(HEARTBEAT_INTERVAL_SECS),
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
        removed: AtomicBool::new(false),
        removed_signal: Notify::new(),
        blobs: home.blobs(),
        incoming: home.incoming(),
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
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;

    drop(heartbeat);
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

async fn heartbeat_once(state: &NodeState, device: &DeviceConfig) -> anyhow::Result<()> {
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
    if resp.ops.is_empty() {
        return Ok(());
    }
    let mut done = Vec::new();
    for op in resp.ops {
        match op.kind {
            OpKind::Delete => {
                // An unparseable id cannot exist on disk, so there is nothing to delete.
                let deleted = match checked_id(&op.file_id) {
                    Ok(id) => delete_local(state, &id).await,
                    Err(_) => true,
                };
                // Only report success; a failed delete is retried on the next heartbeat.
                if deleted {
                    done.push(op.id);
                }
            }
        }
    }
    if !done.is_empty() {
        let _: OkResponse = state
            .coordinator
            .post("/api/ops/ack", &AckOpsRequest { op_ids: done })
            .await?;
    }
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
        .map_err(|e| NodeError(StatusCode::FORBIDDEN, format!("{e:#}")))?;
    if info.file_id != file_id || info.kind != kind {
        return Err(NodeError(
            StatusCode::FORBIDDEN,
            "ticket is not for this transfer".into(),
        ));
    }
    Ok(info)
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
    let result = write_verified(&tmp, body, &info).await;
    if let Err(e) = result {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }

    let dest = state.blobs.join(&id);
    tokio::fs::rename(&tmp, &dest).await?;
    let commit: anyhow::Result<OkResponse> = state
        .coordinator
        .post(
            &format!("/api/files/{id}/commit"),
            &CommitRequest {
                blake3: info.blake3.clone(),
            },
        )
        .await;
    if let Err(e) = commit {
        let _ = tokio::fs::remove_file(&dest).await;
        return Err(NodeError(
            StatusCode::BAD_GATEWAY,
            format!("could not confirm upload: {e:#}"),
        ));
    }
    tracing::info!(file_id = %id, size = info.size, "stored file");
    Ok(Json(OkResponse { ok: true }))
}

async fn write_verified(tmp: &std::path::Path, body: Body, info: &RedeemTicketResponse) -> NodeResult<()> {
    let mut file = tokio::fs::File::create(tmp).await?;
    let mut hasher = blake3::Hasher::new();
    let mut received: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| NodeError(StatusCode::BAD_REQUEST, format!("upload interrupted: {e}")))?;
        received += chunk.len() as u64;
        if received > info.size {
            return Err(NodeError(
                StatusCode::BAD_REQUEST,
                "more data than announced".into(),
            ));
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.sync_all().await?;
    if received != info.size {
        return Err(NodeError(
            StatusCode::BAD_REQUEST,
            format!("upload incomplete: got {received} of {} bytes", info.size),
        ));
    }
    if hasher.finalize().to_hex().as_str() != info.blake3 {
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
