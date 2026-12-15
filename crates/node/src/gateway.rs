//! The gateway: PocketCloud for web browsers.
//!
//! It serves the web interface and a small HTTP API for it. This is what the
//! iPhone opens in Safari (from the laptop), and what the Windows and Android
//! apps show in their windows (from their own device).
//!
//! - `/api/…` is passed on to the coordinator as it is, with the browser's own
//!   sign-in (`Authorization: Bearer …`). The gateway keeps no passwords and
//!   no sign-ins of its own.
//! - `GET /files/{id}/content` streams a file from the device that stores it,
//!   including byte ranges (so videos can seek). A whole file is checked
//!   against its BLAKE3 hash before its last piece is sent: if it doesn't
//!   match, the download is cut off rather than completed with wrong bytes.
//! - `POST /files` stores a file sent by the browser on the device the user
//!   chose. The browser can't hash a file before sending it, so the gateway
//!   keeps it briefly in a holding folder, hashes it, uploads it to its device,
//!   and deletes it.
//!
//! `<img>` and `<video>` can't send a sign-in, so for those the browser asks
//! for a media key (`POST /gateway/media-key`) and adds `?k=…` to file links.
//! A key works for an hour and only for the sign-in that asked for it.
//!
//! Plain HTTP: keep the gateway on 127.0.0.1 (the default), a home network you
//! trust, or a private network such as Tailscale.

use crate::api::Coordinator;
use crate::config::{Config, Home};
use crate::transport::{self, IncomingFile, TransferError};
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::header::{
    ACCEPT_RANGES, AUTHORIZATION, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_SECURITY_POLICY, CONTENT_TYPE, RANGE, REFERRER_POLICY, USER_AGENT, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use bytes::Bytes;
use futures::StreamExt;
use iroh::Endpoint;
use pocketcloud_proto::*;
use serde::Deserialize;
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

/// How long a media key works.
const MEDIA_KEY_LIFETIME: Duration = Duration::from_secs(3600);
/// At most this many media keys are kept (the oldest give way).
const MAX_MEDIA_KEYS: usize = 10_000;
/// Largest API request passed on to the coordinator.
const MAX_API_BODY: usize = 1 << 20;
/// Attempts to deliver a browser upload to its device.
const UPLOAD_ATTEMPTS: u32 = 3;
/// Previews kept by the gateway are dropped after this long (they're made again if needed).
const PREVIEW_CACHE_DAYS: u64 = 30;
/// A preview ticket is renewed this long before it expires.
const PREVIEW_TICKET_MARGIN: Duration = Duration::from_secs(120);
/// How long to wait for a storage device when fetching a preview.
const PREVIEW_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Gateway {
    coordinator: Coordinator,
    /// The gateway's own network identity, for fetching and sending files.
    endpoint: Endpoint,
    /// Uploads from browsers wait here while they are hashed and sent on.
    holding: PathBuf,
    media_keys: Mutex<HashMap<String, (String, Instant)>>,
    /// Previews fetched from storage devices (`<id>.jpg`, or `<id>.none`), so
    /// pictures show at once next time, even while their device is offline.
    preview_cache: PathBuf,
    /// Preview tickets, by (sign-in, device id), with when to renew them.
    preview_tickets: Mutex<HashMap<(String, String), (PreviewTicket, Instant)>>,
    /// Open connections to storage devices, by node id, reused for previews.
    connections: Mutex<HashMap<String, iroh::endpoint::Connection>>,
}

impl Gateway {
    /// A gateway for the cloud this device belongs to (or is signed in to).
    pub async fn new(home: &Home, config: &Config) -> anyhow::Result<Arc<Self>> {
        if config.server.is_empty() {
            anyhow::bail!("this device isn't connected to a cloud yet (run `pocketcloud login` first)");
        }
        let holding = home.root.join("web-uploads");
        // Anything left from before is from uploads that never finished.
        let _ = tokio::fs::remove_dir_all(&holding).await;
        tokio::fs::create_dir_all(&holding).await?;
        let preview_cache = home.root.join("preview-cache");
        tokio::fs::create_dir_all(&preview_cache).await?;
        drop_older_than(
            &preview_cache,
            Duration::from_secs(PREVIEW_CACHE_DAYS * 24 * 3600),
        )
        .await;
        Ok(Arc::new(Self {
            coordinator: Coordinator::new(&config.server, None),
            endpoint: transport::client_endpoint(&config.network).await?,
            holding,
            media_keys: Mutex::new(HashMap::new()),
            preview_cache,
            preview_tickets: Mutex::new(HashMap::new()),
            connections: Mutex::new(HashMap::new()),
        }))
    }

    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/", get(index))
            .route("/app.js", get(script))
            .route("/app.css", get(style))
            .route("/api/{*path}", any(forward))
            .route("/gateway/media-key", post(media_key))
            .route(
                "/files",
                post(upload).layer(axum::extract::DefaultBodyLimit::disable()),
            )
            .route("/files/{id}/content", get(content))
            .route("/files/{id}/preview", get(preview))
            .with_state(self.clone())
    }

    /// Stop: close the network endpoint properly.
    pub async fn close(&self) {
        self.endpoint.close().await;
    }

    /// The coordinator, acting for the browser that sent `headers` (or the
    /// sign-in a media key stands for).
    fn acting_for(&self, headers: &HeaderMap, media_key: Option<&str>) -> Result<Coordinator, Failure> {
        let token = self.sign_in(headers, media_key)?;
        let agent = headers
            .get(USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(|ua| format!("web browser: {ua}"))
            .unwrap_or_else(|| "web browser".into());
        Ok(self.coordinator.with_token(token).with_agent(agent))
    }

    /// The browser's sign-in token: from the media key if there is one, else
    /// from the Authorization header.
    fn sign_in(&self, headers: &HeaderMap, media_key: Option<&str>) -> Result<Option<String>, Failure> {
        Ok(match media_key {
            Some(key) => Some(self.redeem_media_key(key)?),
            None => bearer(headers),
        })
    }

    fn redeem_media_key(&self, key: &str) -> Result<String, Failure> {
        let keys = self.media_keys.lock().unwrap();
        match keys.get(key) {
            Some((token, expires)) if *expires > Instant::now() => Ok(token.clone()),
            _ => Err(Failure(
                StatusCode::UNAUTHORIZED,
                "this link has expired: reload the page".into(),
            )),
        }
    }
}

/// Serve the gateway on `listener` until `shutdown` completes.
pub async fn serve(
    gateway: Arc<Gateway>,
    listener: tokio::net::TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let result = axum::serve(listener, gateway.router())
        .with_graceful_shutdown(shutdown)
        .await;
    gateway.close().await;
    result.map_err(|e| anyhow::anyhow!("web server error: {e}"))
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(|t| t.trim().to_string())
}

/// An error answer in the same shape as the coordinator's: `{"error": "…"}`.
#[derive(Debug)]
struct Failure(StatusCode, String);

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(ApiError { error: self.1 })).into_response()
    }
}

impl From<anyhow::Error> for Failure {
    fn from(e: anyhow::Error) -> Self {
        match crate::api::failure_status(&e) {
            Some(status) => Failure(
                StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
                e.chain()
                    .find_map(|c| c.downcast_ref::<crate::api::ApiFailure>())
                    .map(|f| f.message.clone())
                    .unwrap_or_else(|| format!("{e:#}")),
            ),
            None => Failure(StatusCode::BAD_GATEWAY, format!("{e:#}")),
        }
    }
}

impl From<TransferError> for Failure {
    fn from(e: TransferError) -> Self {
        match e {
            TransferError::Refused { status, message } => Failure(
                StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
                message,
            ),
            other => Failure(StatusCode::BAD_GATEWAY, other.to_string()),
        }
    }
}

// ---------- pages ----------

/// What the web interface may load: only its own files, from this gateway.
const PAGE_POLICY: &str = "default-src 'self'; img-src 'self' blob:; media-src 'self'; \
     script-src 'self'; style-src 'self'; connect-src 'self'; object-src 'none'; \
     base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

async fn index() -> impl IntoResponse {
    page("text/html; charset=utf-8", include_str!("web/index.html"))
}

async fn script() -> impl IntoResponse {
    page("text/javascript; charset=utf-8", include_str!("web/app.js"))
}

async fn style() -> impl IntoResponse {
    page("text/css; charset=utf-8", include_str!("web/app.css"))
}

/// One of the web interface's own files. Always checked for a newer version,
/// so an updated gateway is picked up at once.
fn page(content_type: &'static str, body: &'static str) -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, content_type),
            (CACHE_CONTROL, "no-cache"),
            (CONTENT_SECURITY_POLICY, PAGE_POLICY),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (REFERRER_POLICY, "no-referrer"),
        ],
        body,
    )
}

// ---------- the coordinator's API ----------

/// Pass an API request on to the coordinator and its answer back.
async fn forward(State(gw): State<Arc<Gateway>>, request: Request) -> Result<Response, Failure> {
    let (parts, body) = request.into_parts();
    let path = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_default();
    let body = axum::body::to_bytes(body, MAX_API_BODY)
        .await
        .map_err(|_| Failure(StatusCode::PAYLOAD_TOO_LARGE, "request too large".into()))?;
    let body = (!body.is_empty()).then(|| body.to_vec());
    let method = Method::from_bytes(parts.method.as_str().as_bytes())
        .map_err(|_| Failure(StatusCode::METHOD_NOT_ALLOWED, "unsupported method".into()))?;
    let api = gw.acting_for(&parts.headers, None)?;
    let (status, answer) = api.forward(method, &path, body).await?;
    Ok((
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
        [(CONTENT_TYPE, "application/json")],
        answer,
    )
        .into_response())
}

/// A key that lets file links work for an hour with the caller's sign-in.
async fn media_key(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Failure> {
    let token = bearer(&headers).ok_or_else(|| Failure(StatusCode::UNAUTHORIZED, "sign in first".into()))?;
    // Only for a sign-in the coordinator accepts.
    let _: Vec<DeviceInfo> = gw.acting_for(&headers, None)?.get("/api/devices").await?;
    let key = pocketcloud_net::new_key();
    let now = Instant::now();
    let mut keys = gw.media_keys.lock().unwrap();
    keys.retain(|_, (_, expires)| *expires > now);
    if keys.len() >= MAX_MEDIA_KEYS {
        if let Some(oldest) = keys.iter().min_by_key(|(_, (_, e))| *e).map(|(k, _)| k.clone()) {
            keys.remove(&oldest);
        }
    }
    keys.insert(key.clone(), (token, now + MEDIA_KEY_LIFETIME));
    Ok(Json(
        serde_json::json!({ "key": key, "expires_in": MEDIA_KEY_LIFETIME.as_secs() }),
    ))
}

// ---------- downloads ----------

#[derive(Deserialize)]
struct ContentQuery {
    /// Media key, for links that can't send a sign-in.
    k: Option<String>,
    /// Save rather than show.
    download: Option<String>,
}

// ---------- previews ----------

/// A small picture of a stored photo. The coordinator is asked whether this
/// sign-in may see the file every time; the picture itself comes from the
/// gateway's cache or, once, from the device that stores the file.
async fn preview(
    State(gw): State<Arc<Gateway>>,
    Path(id): Path<String>,
    Query(query): Query<ContentQuery>,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    let id = uuid::Uuid::parse_str(&id)
        .map_err(|_| Failure(StatusCode::BAD_REQUEST, "invalid file id".into()))?
        .to_string();
    let token = gw.sign_in(&headers, query.k.as_deref())?;
    let api = gw.acting_for(&headers, query.k.as_deref())?;
    let file: FileInfo = api.get(&format!("/api/files/{id}")).await?;
    let none = || Failure(StatusCode::NOT_FOUND, format!("'{}' has no preview", file.name));
    let jpg_path = gw.preview_cache.join(format!("{id}.jpg"));
    let none_path = gw.preview_cache.join(format!("{id}.none"));
    if let Ok(bytes) = tokio::fs::read(&jpg_path).await {
        return Ok(preview_response(bytes));
    }
    if tokio::fs::try_exists(&none_path).await.unwrap_or(false) {
        return Err(none());
    }
    if !file.available {
        return Err(Failure(
            StatusCode::NOT_FOUND,
            format!(
                "'{}' has no preview here yet: {} is offline",
                file.name, file.host_device_name
            ),
        ));
    }
    let token = token.unwrap_or_default();
    // A second try, if the first fails in a way a new ticket (which carries
    // the device's current address) or a new connection can fix.
    let mut retry = false;
    loop {
        let ticket = gw
            .preview_ticket(&api, &token, &file.host_device_id, retry)
            .await?;
        let fetched = match gw.connection(&ticket, retry).await {
            Ok(conn) => transport::fetch_preview(&conn, &id, &ticket.ticket).await,
            Err(e) => Err(e),
        };
        match fetched {
            Ok(bytes) => {
                if !bytes.starts_with(&[0xFF, 0xD8]) {
                    return Err(Failure(
                        StatusCode::BAD_GATEWAY,
                        "the device sent a damaged preview".into(),
                    ));
                }
                cache_preview(&gw.preview_cache, &id, "jpg", &bytes).await;
                return Ok(preview_response(bytes));
            }
            Err(TransferError::Refused { status, .. }) if status == crate::node::PREVIEW_NONE_STATUS => {
                cache_preview(&gw.preview_cache, &id, "none", b"").await;
                return Err(none());
            }
            // An expired ticket, a stale connection, or a device that restarted
            // somewhere else.
            Err(TransferError::Refused { status: 403, .. } | TransferError::Interrupted(_)) if !retry => {
                retry = true
            }
            Err(e) => return Err(e.into()),
        }
    }
}

impl Gateway {
    /// A preview ticket for `device_id` under this sign-in, reusing one while it lasts.
    async fn preview_ticket(
        &self,
        api: &Coordinator,
        token: &str,
        device_id: &str,
        renew: bool,
    ) -> Result<PreviewTicket, Failure> {
        let key = (token.to_string(), device_id.to_string());
        if !renew {
            if let Some((ticket, renew_at)) = self.preview_tickets.lock().unwrap().get(&key) {
                if *renew_at > Instant::now() {
                    return Ok(ticket.clone());
                }
            }
        }
        let ticket: PreviewTicket = api
            .post(
                &format!("/api/devices/{device_id}/preview-ticket"),
                &CreatePreviewTicketRequest {
                    client_node_id: self.endpoint.id().to_string(),
                },
            )
            .await?;
        let renew_at =
            Instant::now() + Duration::from_secs(ticket.expires_in).saturating_sub(PREVIEW_TICKET_MARGIN);
        let mut tickets = self.preview_tickets.lock().unwrap();
        let now = Instant::now();
        tickets.retain(|_, (_, at)| *at > now);
        tickets.insert(key, (ticket.clone(), renew_at));
        Ok(ticket)
    }

    /// A connection to the device a ticket names: the open one if there is one.
    async fn connection(
        &self,
        ticket: &PreviewTicket,
        fresh: bool,
    ) -> Result<iroh::endpoint::Connection, TransferError> {
        if !fresh {
            let open = self.connections.lock().unwrap().get(&ticket.node_id).cloned();
            if let Some(conn) = open {
                if conn.close_reason().is_none() {
                    return Ok(conn);
                }
            }
        }
        let conn = tokio::time::timeout(
            PREVIEW_CONNECT_TIMEOUT,
            transport::connect(&self.endpoint, &ticket.node_id, &ticket.node_addr),
        )
        .await
        .map_err(|_| TransferError::Interrupted("the device didn't answer".into()))??;
        if let Some(old) = self
            .connections
            .lock()
            .unwrap()
            .insert(ticket.node_id.clone(), conn.clone())
        {
            old.close(0u32.into(), b"replaced");
        }
        Ok(conn)
    }
}

fn preview_response(bytes: Vec<u8>) -> Response {
    (
        [
            (CONTENT_TYPE, "image/jpeg"),
            (CACHE_CONTROL, "private, max-age=86400"),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response()
}

/// Keep a preview (or the fact that there is none) for next time. Written
/// under another name first, so a half-written one is never served.
async fn cache_preview(dir: &std::path::Path, id: &str, kind: &str, bytes: &[u8]) {
    let tmp = dir.join(format!("{id}.{}.tmp", uuid::Uuid::new_v4()));
    let done = async {
        tokio::fs::write(&tmp, bytes).await?;
        tokio::fs::rename(&tmp, dir.join(format!("{id}.{kind}"))).await
    }
    .await;
    if let Err(e) = done {
        let _ = tokio::fs::remove_file(&tmp).await;
        tracing::warn!("could not keep a preview: {e}");
    }
}

/// Delete files in `dir` last changed more than `age` ago (and leftovers of
/// unfinished writes).
async fn drop_older_than(dir: &std::path::Path, age: Duration) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let unfinished = path.extension().is_some_and(|e| e == "tmp");
        let old = entry
            .metadata()
            .await
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|elapsed| elapsed > age);
        if unfinished || old {
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
}

async fn content(
    State(gw): State<Arc<Gateway>>,
    Path(id): Path<String>,
    Query(query): Query<ContentQuery>,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    let id = uuid::Uuid::parse_str(&id)
        .map_err(|_| Failure(StatusCode::BAD_REQUEST, "invalid file id".into()))?
        .to_string();
    let api = gw.acting_for(&headers, query.k.as_deref())?;
    let file: FileInfo = api.get(&format!("/api/files/{id}")).await?;
    let range = match headers.get(RANGE).and_then(|v| v.to_str().ok()) {
        Some(spec) => match parse_range(spec, file.size) {
            Some(r) => Some(r),
            None => {
                return Ok((
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(CONTENT_RANGE, format!("bytes */{}", file.size))],
                )
                    .into_response())
            }
        },
        None => None,
    };
    let (start, end) = range.unwrap_or((0, file.size.saturating_sub(1)));
    let len = if file.size == 0 { 0 } else { end - start + 1 };

    let ticket: TransferTicket = api
        .post(
            &format!("/api/files/{id}/download"),
            &CreateDownloadRequest {
                client_node_id: gw.endpoint.id().to_string(),
            },
        )
        .await?;
    let incoming = transport::open_download(
        &gw.endpoint,
        &ticket.node_id,
        &ticket.node_addr,
        &id,
        &ticket.ticket,
        start,
    )
    .await?;
    if incoming.size != file.size {
        incoming.close();
        return Err(Failure(
            StatusCode::CONFLICT,
            "the stored copy has the wrong size".into(),
        ));
    }
    // The whole file is verified before it is complete; a part can't be.
    let verify = (range.is_none() || (start == 0 && len == file.size)).then(|| file.blake3.clone());
    let body = Body::from_stream(stream_file(incoming, len, verify));

    let (content_type, inline) = media_type(&file.name);
    let inline = inline && query.download.is_none();
    let disposition = format!(
        "{}; filename*=UTF-8''{}",
        if inline { "inline" } else { "attachment" },
        percent_encode(&file.name)
    );
    let mut response = Response::new(body);
    *response.status_mut() = if range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let h = response.headers_mut();
    h.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(CONTENT_LENGTH, HeaderValue::from(len));
    h.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if range.is_some() {
        h.insert(
            CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end}/{}", file.size)).expect("ascii"),
        );
    }
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        h.insert(CONTENT_DISPOSITION, v);
    }
    // A file is never allowed to act as a page of this site.
    h.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "sandbox; default-src 'none'; img-src 'self'; media-src 'self'; style-src 'unsafe-inline'",
        ),
    );
    h.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    // A file's content never changes (a new version is a new file).
    h.insert(CACHE_CONTROL, HeaderValue::from_static("private, max-age=86400"));
    Ok(response)
}

/// The bytes of `incoming`, `len` of them. With `verify`, the last piece is
/// held back until the whole file matches that hash; otherwise the transfer
/// is cut off with an error.
fn stream_file(
    incoming: IncomingFile,
    len: u64,
    verify: Option<String>,
) -> impl futures::Stream<Item = Result<Bytes, std::io::Error>> {
    struct Reading {
        incoming: Option<IncomingFile>,
        left: u64,
        hasher: Option<(blake3::Hasher, String)>,
        held: Option<Bytes>,
    }
    let start = Reading {
        incoming: Some(incoming),
        left: len,
        hasher: verify.map(|h| (blake3::Hasher::new(), h)),
        held: None,
    };
    futures::stream::unfold(start, |mut st| async move {
        loop {
            let incoming = st.incoming.as_mut()?;
            if st.left == 0 {
                let incoming = st.incoming.take().expect("open");
                incoming.close();
                if let Some((hasher, expected)) = st.hasher.take() {
                    if hasher.finalize().to_hex().as_str() != expected {
                        tracing::warn!("a file didn't match its hash; download cut off");
                        return Some((Err(io_error("the file doesn't match its hash")), st));
                    }
                }
                return st.held.take().map(|last| (Ok(last), st));
            }
            let mut buf = vec![0u8; (st.left as usize).min(256 * 1024)];
            match incoming.read(&mut buf).await {
                Ok(Some(n)) => {
                    buf.truncate(n);
                    st.left -= n as u64;
                    let piece = Bytes::from(buf);
                    match &mut st.hasher {
                        None => return Some((Ok(piece), st)),
                        Some((hasher, _)) => {
                            hasher.update(&piece);
                            if let Some(previous) = st.held.replace(piece) {
                                return Some((Ok(previous), st));
                            }
                        }
                    }
                }
                Ok(None) => {
                    if let Some(incoming) = st.incoming.take() {
                        incoming.close();
                    }
                    return Some((Err(io_error("the device sent less than the whole file")), st));
                }
                Err(e) => {
                    if let Some(incoming) = st.incoming.take() {
                        incoming.close();
                    }
                    return Some((Err(io_error(&e.to_string())), st));
                }
            }
        }
    })
}

fn io_error(message: &str) -> std::io::Error {
    std::io::Error::other(message.to_string())
}

/// A single byte range (`bytes=a-b`, `bytes=a-` or `bytes=-n`) within a file
/// of `size` bytes, as (first, last). `None` if it can't be served.
fn parse_range(spec: &str, size: u64) -> Option<(u64, u64)> {
    let spec = spec.trim().strip_prefix("bytes=")?;
    if spec.contains(',') || size == 0 {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    let (start, end) = if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        if n == 0 {
            return None;
        }
        (size.saturating_sub(n), size - 1)
    } else {
        let start: u64 = a.parse().ok()?;
        let end = if b.is_empty() {
            size - 1
        } else {
            b.parse::<u64>().ok()?.min(size - 1)
        };
        (start, end)
    };
    (start <= end && start < size).then_some((start, end))
}

/// The type to send a file as, and whether a browser may show it in the page.
/// Only plain media is shown; anything that could run code (HTML, SVG, …) is
/// always a download.
fn media_type(name: &str) -> (&'static str, bool) {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" => ("image/jpeg", true),
        "png" => ("image/png", true),
        "gif" => ("image/gif", true),
        "webp" => ("image/webp", true),
        "heic" => ("image/heic", true),
        "heif" => ("image/heif", true),
        "avif" => ("image/avif", true),
        "mp4" | "m4v" => ("video/mp4", true),
        "mov" => ("video/quicktime", true),
        "webm" => ("video/webm", true),
        "mp3" => ("audio/mpeg", true),
        "m4a" => ("audio/mp4", true),
        "aac" => ("audio/aac", true),
        "wav" => ("audio/wav", true),
        "ogg" | "oga" => ("audio/ogg", true),
        "flac" => ("audio/flac", true),
        "pdf" => ("application/pdf", true),
        "txt" | "md" | "log" | "csv" => ("text/plain; charset=utf-8", true),
        _ => ("application/octet-stream", false),
    }
}

/// `name` for a `filename*=UTF-8''…` header.
fn percent_encode(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

// ---------- uploads ----------

#[derive(Deserialize)]
struct UploadQuery {
    name: String,
    /// Device to store it on.
    to: String,
    /// Folder id; the top level if absent.
    #[serde(default)]
    folder: String,
}

/// Store a file sent by the browser on the chosen device.
async fn upload(
    State(gw): State<Arc<Gateway>>,
    Query(query): Query<UploadQuery>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<FileInfo>, Failure> {
    validate_name(&query.name).map_err(|e| Failure(StatusCode::BAD_REQUEST, e))?;
    let api = gw.acting_for(&headers, None)?;
    if bearer(&headers).is_none() {
        return Err(Failure(StatusCode::UNAUTHORIZED, "sign in first".into()));
    }
    if let Some(announced) = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
    {
        let free = fs2::available_space(&gw.holding).unwrap_or(0);
        if announced > free {
            return Err(Failure(
                StatusCode::INSUFFICIENT_STORAGE,
                format!(
                    "this device needs {} of temporary space to pass the file on, but has {}",
                    human_bytes(announced),
                    human_bytes(free)
                ),
            ));
        }
    }

    let held = gw.holding.join(format!("{}.part", uuid::Uuid::new_v4()));
    let result = async {
        let (size, hash) = receive(body, &held).await?;
        let request = CreateUploadRequest {
            name: query.name.clone(),
            size,
            blake3: hash,
            target_device_id: query.to.clone(),
            folder_id: query.folder.clone(),
            client_node_id: gw.endpoint.id().to_string(),
        };
        let mut attempt = 0;
        let file_id = loop {
            attempt += 1;
            // Asking again continues the same upload.
            let ticket: TransferTicket = api.post("/api/uploads", &request).await?;
            match transport::upload(&gw.endpoint, &ticket, &held, size).await {
                Ok(_) => break ticket.file_id,
                Err(e) if e.is_retryable() && attempt < UPLOAD_ATTEMPTS => {
                    tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                }
                Err(e) => return Err(Failure::from(e)),
            }
        };
        let file: FileInfo = api.get(&format!("/api/files/{file_id}")).await?;
        Ok(Json(file))
    }
    .await;
    let _ = tokio::fs::remove_file(&held).await;
    result
}

/// Write the request body to `path`, returning its size and hash.
async fn receive(body: Body, path: &std::path::Path) -> Result<(u64, String), Failure> {
    let mut out = tokio::fs::File::create(path).await.map_err(|e| {
        Failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("can't hold the upload: {e}"),
        )
    })?;
    let mut hasher = blake3::Hasher::new();
    let mut size = 0u64;
    let mut stream = body.into_data_stream();
    while let Some(piece) = stream.next().await {
        let piece = piece.map_err(|e| {
            Failure(
                StatusCode::BAD_REQUEST,
                format!("the upload was interrupted: {e}"),
            )
        })?;
        hasher.update(&piece);
        size += piece.len() as u64;
        out.write_all(&piece).await.map_err(|e| {
            Failure(
                StatusCode::INSUFFICIENT_STORAGE,
                format!("can't hold the upload: {e}"),
            )
        })?;
    }
    out.flush().await.map_err(|e| {
        Failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("can't hold the upload: {e}"),
        )
    })?;
    Ok((size, hasher.finalize().to_hex().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=900-", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=-5000", 1000), Some((0, 999)));
        assert_eq!(parse_range("bytes=990-5000", 1000), Some((990, 999)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("bytes=5-4", 1000), None);
        assert_eq!(parse_range("bytes=0-1,5-6", 1000), None);
        assert_eq!(parse_range("bytes=-0", 1000), None);
        assert_eq!(parse_range("items=0-1", 1000), None);
        assert_eq!(parse_range("bytes=0-0", 0), None);
    }

    #[test]
    fn only_plain_media_is_shown_inline() {
        assert_eq!(media_type("IMG_2041.JPG"), ("image/jpeg", true));
        assert_eq!(media_type("clip.mov"), ("video/quicktime", true));
        for risky in ["page.html", "logo.svg", "x.js", "noext", "a.xhtml"] {
            assert_eq!(media_type(risky), ("application/octet-stream", false), "{risky}");
        }
    }

    #[test]
    fn file_names_in_headers() {
        assert_eq!(percent_encode("a b.jpg"), "a%20b.jpg");
        assert_eq!(percent_encode("été\".txt"), "%C3%A9t%C3%A9%22.txt");
    }
}
