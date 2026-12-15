//! Encrypted device-to-device transfers over iroh (QUIC).
//!
//! Every device has a permanent key pair. Its public key is its identity, and
//! every connection proves the identity of both ends, so a device always knows
//! who it is talking to. Connections go direct where possible (with NAT hole
//! punching) and through a relay otherwise; relays only see encrypted traffic.
//!
//! One transfer is one QUIC stream:
//!
//! ```text
//! requester                                   storage device
//!   TransferRequest {kind, file_id, ticket, offset}  ──►
//!                                              ◄── TransferReply {status, offset|size}
//!   upload:   file bytes from `offset`, then end ──►
//!                                              ◄── TransferReply {status}   (stored and confirmed)
//!   download:                                  ◄── file bytes from `offset`, then end
//!   preview:                                   ◄── the preview's bytes (`size` of them), then end
//! ```
//!
//! Messages are a 4-byte big-endian length followed by JSON. A transfer can
//! resume: an upload continues from what the storage device already has, and a
//! download from what the requester already has. The whole file is still
//! verified against its BLAKE3 hash at the end.

use crate::config::{DeviceConfig, NetworkSettings};
use anyhow::Context;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
use pocketcloud_proto::TicketKind;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

/// The protocol devices speak to move files.
pub const BLOBS_ALPN: &[u8] = b"pocketcloud/blobs/1";
/// Largest control message accepted.
const MAX_MESSAGE: usize = 64 * 1024;
/// Data is read and written in pieces of this size.
const CHUNK: usize = 256 * 1024;
/// How long to wait for a device to answer before giving up on it.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long to wait for a control message.
pub const MESSAGE_TIMEOUT: Duration = Duration::from_secs(60);

/// What a transfer does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestKind {
    /// Send a file to the storage device (with an upload ticket).
    Upload,
    /// Fetch a file from the storage device (with a download ticket).
    Download,
    /// Fetch a stored file's preview (with a preview ticket for the device).
    Preview,
}

impl RequestKind {
    /// The kind of per-file ticket this transfer needs, if it needs one.
    pub fn ticket_kind(self) -> Option<TicketKind> {
        match self {
            RequestKind::Upload => Some(TicketKind::Upload),
            RequestKind::Download => Some(TicketKind::Download),
            RequestKind::Preview => None,
        }
    }
}

/// The opening message of a transfer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferRequest {
    pub kind: RequestKind,
    pub file_id: String,
    pub ticket: String,
    /// Download: how many bytes the requester already has.
    #[serde(default)]
    pub offset: u64,
}

/// The storage device's answer. `status` follows HTTP: 200 is success, 4xx
/// means the request is refused for good, anything else may succeed later.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferReply {
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Upload: how many bytes the storage device already has (send from here).
    #[serde(default)]
    pub offset: u64,
    /// Download: the size of the stored file. Preview: the size of the preview.
    #[serde(default)]
    pub size: u64,
}

impl TransferReply {
    pub fn ok() -> Self {
        Self {
            status: 200,
            error: None,
            offset: 0,
            size: 0,
        }
    }
    pub fn error(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            error: Some(message.into()),
            offset: 0,
            size: 0,
        }
    }
}

/// Why a transfer didn't complete.
#[derive(Debug)]
pub enum TransferError {
    /// The storage device refused for good (no ticket, file gone, wrong size, ...).
    Refused { status: u16, message: String },
    /// The data arrived but doesn't match the file's hash. Nothing was kept.
    Corrupt(String),
    /// The connection failed or dropped. Trying again resumes where it stopped.
    Interrupted(String),
}

impl std::fmt::Display for TransferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransferError::Refused { message, .. } => write!(f, "{message}"),
            TransferError::Corrupt(m) => write!(f, "{m}"),
            TransferError::Interrupted(m) => write!(f, "transfer interrupted: {m}"),
        }
    }
}

impl std::error::Error for TransferError {}

impl TransferError {
    fn from_reply(reply: TransferReply) -> Self {
        let message = reply
            .error
            .unwrap_or_else(|| format!("refused ({})", reply.status));
        if (400..500).contains(&reply.status) {
            TransferError::Refused {
                status: reply.status,
                message,
            }
        } else {
            TransferError::Interrupted(message)
        }
    }

    /// Worth trying again (resuming), as opposed to a definite refusal.
    pub fn is_retryable(&self) -> bool {
        matches!(self, TransferError::Interrupted(_))
    }
}

fn interrupted(e: impl std::fmt::Display) -> TransferError {
    TransferError::Interrupted(e.to_string())
}

// ---------- endpoints and addresses ----------

pub use pocketcloud_net::check_settings;

/// Start networking with the given identity, accepting the given protocols.
///
/// Devices exchange addresses through the coordinator, so nothing is published
/// to lookup services.
pub async fn bind(
    settings: &NetworkSettings,
    key: SecretKey,
    alpns: Vec<Vec<u8>>,
) -> anyhow::Result<Endpoint> {
    pocketcloud_net::bind(settings, key, alpns, pocketcloud_net::Lookup::Off).await
}

/// A short-lived endpoint for commands that only fetch or send (not a storage node).
pub async fn client_endpoint(settings: &NetworkSettings) -> anyhow::Result<Endpoint> {
    bind(settings, SecretKey::generate(), vec![]).await
}

/// A new secret network key, hex encoded.
pub fn new_node_key() -> String {
    pocketcloud_net::new_key()
}

/// The device's secret network key.
pub fn device_key(device: &DeviceConfig) -> anyhow::Result<SecretKey> {
    parse_key(
        device
            .node_key
            .as_deref()
            .context("this device has no network key")?,
    )
}

/// A secret network key from its hex form.
pub fn parse_key(hex: &str) -> anyhow::Result<SecretKey> {
    pocketcloud_net::parse_key(hex).context("this device's network key can't be used")
}

/// The public identity of a secret key, as text (64 hex characters).
pub fn node_id_of(key: &SecretKey) -> String {
    key.public().to_string()
}

/// How others can reach `endpoint` right now, as text for the coordinator.
pub fn describe(endpoint: &Endpoint) -> String {
    serde_json::to_string(&endpoint.addr()).unwrap_or_default()
}

/// Rebuild a device's address from what the coordinator handed out, checking
/// that it really belongs to the expected identity.
pub fn parse_addr(node_id: &str, node_addr: &str) -> anyhow::Result<EndpointAddr> {
    let id = EndpointId::from_str(node_id).map_err(|e| anyhow::anyhow!("invalid device identity: {e}"))?;
    if node_addr.is_empty() {
        return Ok(EndpointAddr::new(id));
    }
    let addr: EndpointAddr = serde_json::from_str(node_addr).context("invalid device address")?;
    if addr.id != id {
        anyhow::bail!("the device's address doesn't match its identity");
    }
    Ok(addr)
}

/// Connect to a storage device. One connection can carry many requests.
pub async fn connect(
    endpoint: &Endpoint,
    node_id: &str,
    node_addr: &str,
) -> Result<Connection, TransferError> {
    let addr = parse_addr(node_id, node_addr).map_err(|e| TransferError::Refused {
        status: 400,
        message: format!("{e:#}"),
    })?;
    match tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(addr, BLOBS_ALPN)).await {
        Ok(Ok(conn)) => Ok(conn),
        Ok(Err(e)) => Err(TransferError::Interrupted(format!("couldn't connect: {e}"))),
        Err(_) => Err(TransferError::Interrupted("the device didn't answer".into())),
    }
}

// ---------- messages ----------

pub(crate) async fn write_message<T: Serialize>(send: &mut SendStream, msg: &T) -> anyhow::Result<()> {
    let body = serde_json::to_vec(msg)?;
    send.write_all(&(body.len() as u32).to_be_bytes()).await?;
    send.write_all(&body).await?;
    Ok(())
}

pub(crate) async fn read_message<T: DeserializeOwned>(recv: &mut RecvStream) -> anyhow::Result<T> {
    let read = async {
        let mut len = [0u8; 4];
        recv.read_exact(&mut len).await?;
        let len = u32::from_be_bytes(len) as usize;
        if len > MAX_MESSAGE {
            anyhow::bail!("message too large");
        }
        let mut body = vec![0u8; len];
        recv.read_exact(&mut body).await?;
        Ok::<_, anyhow::Error>(serde_json::from_slice(&body)?)
    };
    tokio::time::timeout(MESSAGE_TIMEOUT, read)
        .await
        .map_err(|_| anyhow::anyhow!("no answer in time"))?
}

/// Hash the first part of a file (what an interrupted transfer already moved).
pub(crate) async fn hash_prefix(path: &Path) -> std::io::Result<(blake3::Hasher, u64)> {
    let mut hasher = blake3::Hasher::new();
    let mut total = 0u64;
    let mut file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((hasher, 0)),
        Err(e) => return Err(e),
    };
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hasher, total))
}

// ---------- requesting side ----------

/// Send `path` (of `size` bytes) to the storage device named in `ticket`.
/// Returns how many bytes the device already had from an earlier attempt.
pub async fn upload(
    endpoint: &Endpoint,
    ticket: &pocketcloud_proto::TransferTicket,
    path: &Path,
    size: u64,
) -> Result<u64, TransferError> {
    let conn = connect(endpoint, &ticket.node_id, &ticket.node_addr).await?;
    let result = async {
        let (mut send, mut recv) = conn.open_bi().await.map_err(interrupted)?;
        let request = TransferRequest {
            kind: RequestKind::Upload,
            file_id: ticket.file_id.clone(),
            ticket: ticket.ticket.clone(),
            offset: 0,
        };
        write_message(&mut send, &request).await.map_err(interrupted)?;
        let reply: TransferReply = read_message(&mut recv).await.map_err(interrupted)?;
        if reply.status != 200 {
            return Err(TransferError::from_reply(reply));
        }
        let offset = reply.offset;
        if offset > size {
            return Err(TransferError::Refused {
                status: 409,
                message: "the device has more data than the file holds".into(),
            });
        }
        let mut file = tokio::fs::File::open(path)
            .await
            .map_err(|e| TransferError::Refused {
                status: 400,
                message: format!("can't read {}: {e}", path.display()),
            })?;
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(interrupted)?;
        let mut buf = vec![0u8; CHUNK];
        let mut left = size - offset;
        while left > 0 {
            let want = (left as usize).min(CHUNK);
            let n = file.read(&mut buf[..want]).await.map_err(interrupted)?;
            if n == 0 {
                return Err(TransferError::Refused {
                    status: 400,
                    message: format!("{} got shorter while it was being sent", path.display()),
                });
            }
            send.write_all(&buf[..n]).await.map_err(interrupted)?;
            left -= n as u64;
        }
        send.finish().map_err(interrupted)?;
        let done: TransferReply = read_message(&mut recv).await.map_err(interrupted)?;
        if done.status != 200 {
            return Err(TransferError::from_reply(done));
        }
        Ok(offset)
    }
    .await;
    conn.close(0u32.into(), b"done");
    result
}

/// A file arriving from a storage device, from some offset.
pub struct IncomingFile {
    /// The file's whole size, as the device holds it.
    pub size: u64,
    /// The bytes from the requested offset to the end.
    pub recv: RecvStream,
    conn: Connection,
}

impl IncomingFile {
    /// Read the next piece into `buf`; `None` at the end of the file.
    pub async fn read(&mut self, buf: &mut [u8]) -> Result<Option<usize>, TransferError> {
        self.recv.read(buf).await.map_err(interrupted)
    }

    /// Done with it (whether or not everything was read).
    pub fn close(self) {
        self.conn.close(0u32.into(), b"done");
    }
}

/// Ask a storage device for a file, starting `offset` bytes in. The bytes are
/// not verified here: the caller reads them, and checks the hash if it reads
/// the whole file.
pub async fn open_download(
    endpoint: &Endpoint,
    node_id: &str,
    node_addr: &str,
    file_id: &str,
    ticket: &str,
    offset: u64,
) -> Result<IncomingFile, TransferError> {
    let conn = connect(endpoint, node_id, node_addr).await?;
    let opened = async {
        let (mut send, mut recv) = conn.open_bi().await.map_err(interrupted)?;
        let request = TransferRequest {
            kind: RequestKind::Download,
            file_id: file_id.to_string(),
            ticket: ticket.to_string(),
            offset,
        };
        write_message(&mut send, &request).await.map_err(interrupted)?;
        send.finish().map_err(interrupted)?;
        let reply: TransferReply = read_message(&mut recv).await.map_err(interrupted)?;
        if reply.status != 200 {
            return Err(TransferError::from_reply(reply));
        }
        Ok((reply.size, recv))
    }
    .await;
    match opened {
        Ok((size, recv)) => Ok(IncomingFile { size, recv, conn }),
        Err(e) => {
            conn.close(0u32.into(), b"done");
            Err(e)
        }
    }
}

/// Fetch a file into `part`, continuing from whatever `part` already holds,
/// and verify it. Returns how many bytes were already there. On a hash
/// mismatch `part` is deleted; after an interruption it is kept for resuming.
#[allow(clippy::too_many_arguments)]
pub async fn download(
    endpoint: &Endpoint,
    node_id: &str,
    node_addr: &str,
    file_id: &str,
    ticket: &str,
    part: &Path,
    size: u64,
    blake3: &str,
) -> Result<u64, TransferError> {
    let local = |e: std::io::Error| TransferError::Refused {
        status: 400,
        message: format!("can't write {}: {e}", part.display()),
    };
    let (mut hasher, mut have) = hash_prefix(part).await.map_err(local)?;
    if have > size {
        tokio::fs::remove_file(part).await.map_err(local)?;
        hasher = blake3::Hasher::new();
        have = 0;
    }
    let resumed_from = have;
    let mut incoming = open_download(endpoint, node_id, node_addr, file_id, ticket, have).await?;
    let result = async {
        if incoming.size != size {
            return Err(TransferError::Refused {
                status: 409,
                message: "the stored copy has the wrong size".into(),
            });
        }
        let recv = &mut incoming.recv;
        let mut out = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(part)
            .await
            .map_err(local)?;
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = match recv.read(&mut buf).await {
                Ok(Some(n)) => n,
                Ok(None) => break,
                Err(e) => {
                    let _ = out.flush().await;
                    return Err(interrupted(e));
                }
            };
            if have + n as u64 > size {
                return Err(TransferError::Corrupt("more data than the file holds".into()));
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n]).await.map_err(local)?;
            have += n as u64;
        }
        out.flush().await.map_err(local)?;
        out.sync_all().await.map_err(local)?;
        if have != size {
            return Err(TransferError::Interrupted(format!("got {have} of {size} bytes")));
        }
        if hasher.finalize().to_hex().as_str() != blake3 {
            return Err(TransferError::Corrupt("content does not match its hash".into()));
        }
        Ok(resumed_from)
    }
    .await;
    incoming.close();
    if matches!(result, Err(TransferError::Corrupt(_))) {
        let _ = tokio::fs::remove_file(part).await;
    }
    result
}

/// Fetch the preview of `file_id` over `conn` (a connection to the device
/// that stores it). A 404 refusal means the file has no preview.
pub async fn fetch_preview(conn: &Connection, file_id: &str, ticket: &str) -> Result<Vec<u8>, TransferError> {
    let (mut send, mut recv) = conn.open_bi().await.map_err(interrupted)?;
    let request = TransferRequest {
        kind: RequestKind::Preview,
        file_id: file_id.to_string(),
        ticket: ticket.to_string(),
        offset: 0,
    };
    write_message(&mut send, &request).await.map_err(interrupted)?;
    send.finish().map_err(interrupted)?;
    let reply: TransferReply = read_message(&mut recv).await.map_err(interrupted)?;
    if reply.status != 200 {
        return Err(TransferError::from_reply(reply));
    }
    if reply.size > crate::preview::MAX_PREVIEW_BYTES {
        return Err(TransferError::Corrupt("the preview is too large".into()));
    }
    let mut bytes = vec![0u8; reply.size as usize];
    let read = tokio::time::timeout(MESSAGE_TIMEOUT, recv.read_exact(&mut bytes)).await;
    match read {
        Ok(Ok(())) => Ok(bytes),
        Ok(Err(e)) => Err(TransferError::Interrupted(format!(
            "the preview was cut short: {e}"
        ))),
        Err(_) => Err(TransferError::Interrupted(
            "the preview didn't arrive in time".into(),
        )),
    }
}

/// Send just a request and read the first reply. For checking how a storage
/// device answers (e.g. to a forged ticket).
pub async fn probe(
    endpoint: &Endpoint,
    node_id: &str,
    node_addr: &str,
    request: &TransferRequest,
) -> anyhow::Result<TransferReply> {
    let conn = connect(endpoint, node_id, node_addr)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let result = async {
        let (mut send, mut recv) = conn.open_bi().await?;
        write_message(&mut send, request).await?;
        send.finish()?;
        read_message(&mut recv).await
    }
    .await;
    conn.close(0u32.into(), b"done");
    result
}
