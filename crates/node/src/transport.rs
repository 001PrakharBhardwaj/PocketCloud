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
//!
//! A download or preview needs a ticket from the coordinator, or, for when the
//! coordinator can't be reached, a [`ReadPass`]: one of the account's devices
//! vouches, with a signature by its own key, for the endpoint that connects.
//! The storage device checks it against its copy of the account's devices.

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
    /// From the coordinator. Empty when `pass` is used instead.
    pub ticket: String,
    /// Download: how many bytes the requester already has.
    #[serde(default)]
    pub offset: u64,
    /// Download and preview without the coordinator: see [`ReadPass`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass: Option<ReadPass>,
}

impl TransferRequest {
    pub fn new(kind: RequestKind, file_id: &str, grant: &Grant, offset: u64) -> Self {
        let (ticket, pass) = match grant {
            Grant::Ticket(t) => (t.clone(), None),
            Grant::Pass(p) => (String::new(), Some(p.clone())),
        };
        Self {
            kind,
            file_id: file_id.to_string(),
            ticket,
            offset,
            pass,
        }
    }
}

/// What lets a transfer happen.
#[derive(Debug, Clone)]
pub enum Grant {
    /// A ticket from the coordinator.
    Ticket(String),
    /// A pass from one of the account's devices (downloads and previews only).
    Pass(ReadPass),
}

impl From<&str> for Grant {
    fn from(ticket: &str) -> Self {
        Grant::Ticket(ticket.to_string())
    }
}

impl From<&String> for Grant {
    fn from(ticket: &String) -> Self {
        Grant::Ticket(ticket.clone())
    }
}

impl From<ReadPass> for Grant {
    fn from(pass: ReadPass) -> Self {
        Grant::Pass(pass)
    }
}

/// Permission to read files and previews from the account's storage devices
/// without asking the coordinator: a device of the account (`device`) vouches,
/// with its own key, for the endpoint `holder`, until `expires_at`.
///
/// It only works over a connection from `holder` (whose identity the
/// connection proves), so a pass that leaks is of no use to anyone else. A
/// storage device accepts it if `device` is in its copy of the account's
/// devices: a device removed from the cloud drops out of that copy, and its
/// passes stop working, as soon as the storage devices hear of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadPass {
    /// The network identity of the device that gives the pass.
    pub device: String,
    /// The network identity of the endpoint that may use it.
    pub holder: String,
    /// Unix seconds.
    pub expires_at: i64,
    /// `device`'s Ed25519 signature of the above (hex).
    pub signature: String,
}

/// Passes last a day: the holder is a short-lived endpoint, and a generous
/// lifetime keeps clocks that are a little off from mattering.
pub const READ_PASS_SECS: i64 = 24 * 3600;
/// Passes that claim to last longer than this are refused.
const READ_PASS_MAX_SECS: i64 = 7 * 24 * 3600;

impl ReadPass {
    /// A pass from the device whose key is `key`, for the endpoint `holder`.
    pub fn issue(key: &SecretKey, holder: EndpointId, now: i64) -> Self {
        let device = key.public().to_string();
        let holder = holder.to_string();
        let expires_at = now + READ_PASS_SECS;
        let signature = key.sign(&Self::message(&device, &holder, expires_at));
        Self {
            device,
            holder,
            expires_at,
            signature: to_hex(&signature.to_bytes()),
        }
    }

    fn message(device: &str, holder: &str, expires_at: i64) -> Vec<u8> {
        format!("pocketcloud read pass v1\n{device}\n{holder}\n{expires_at}").into_bytes()
    }

    /// Check that the pass is genuine, current, and meant for `peer` (the
    /// verified identity of whoever presents it). Says why not, for the requester.
    pub fn check(&self, peer: &str, now: i64) -> Result<(), String> {
        if self.holder != peer {
            return Err("this pass was given to someone else".into());
        }
        if self.expires_at <= now {
            return Err("this pass has expired (is this device's clock right?)".into());
        }
        if self.expires_at > now + READ_PASS_MAX_SECS {
            return Err("this pass claims to last too long (is the other device's clock right?)".into());
        }
        let key =
            iroh::PublicKey::from_str(&self.device).map_err(|_| "this pass names no device".to_string())?;
        let signature = from_hex(&self.signature)
            .and_then(|b| <[u8; 64]>::try_from(b).ok())
            .map(|b| iroh::Signature::from_bytes(&b))
            .ok_or_else(|| "this pass has no valid signature".to_string())?;
        key.verify(
            &Self::message(&self.device, &self.holder, self.expires_at),
            &signature,
        )
        .map_err(|_| "this pass's signature isn't genuine".to_string())
    }
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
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
        let request = TransferRequest::new(
            RequestKind::Upload,
            &ticket.file_id,
            &Grant::Ticket(ticket.ticket.clone()),
            0,
        );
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
    grant: impl Into<Grant>,
    offset: u64,
) -> Result<IncomingFile, TransferError> {
    let request = TransferRequest::new(RequestKind::Download, file_id, &grant.into(), offset);
    let conn = connect(endpoint, node_id, node_addr).await?;
    let opened = async {
        let (mut send, mut recv) = conn.open_bi().await.map_err(interrupted)?;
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
    grant: impl Into<Grant>,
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
    let mut incoming = open_download(endpoint, node_id, node_addr, file_id, grant, have).await?;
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
/// that stores it). A [`crate::node::PREVIEW_NONE_STATUS`] refusal means the
/// file has no preview.
pub async fn fetch_preview(
    conn: &Connection,
    file_id: &str,
    grant: impl Into<Grant>,
) -> Result<Vec<u8>, TransferError> {
    let request = TransferRequest::new(RequestKind::Preview, file_id, &grant.into(), 0);
    let (mut send, mut recv) = conn.open_bi().await.map_err(interrupted)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips_and_rejects_junk() {
        let bytes = [0u8, 1, 0xab, 0xff];
        assert_eq!(to_hex(&bytes), "0001abff");
        assert_eq!(from_hex("0001abff"), Some(bytes.to_vec()));
        assert_eq!(from_hex("0001ABFF"), Some(bytes.to_vec()));
        assert_eq!(from_hex(""), Some(vec![]));
        for junk in ["0", "0g", "zz", "é0", "0é", " 0"] {
            assert_eq!(from_hex(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn passes_are_bound_to_their_holder_and_time() {
        let device = SecretKey::generate();
        let holder = SecretKey::generate().public();
        let now = 1_000_000;
        let pass = ReadPass::issue(&device, holder, now);
        let peer = holder.to_string();
        assert_eq!(pass.check(&peer, now), Ok(()));
        assert_eq!(pass.check(&peer, now + READ_PASS_SECS - 1), Ok(()));
        assert!(pass.check(&peer, now + READ_PASS_SECS).is_err(), "expired");
        assert!(pass
            .check(&SecretKey::generate().public().to_string(), now)
            .is_err());
        // A clock far behind sees a pass lasting too long.
        assert!(pass.check(&peer, now - READ_PASS_MAX_SECS).is_err());
        // Any change to what was signed breaks the signature.
        let mut changed = pass.clone();
        changed.expires_at -= 1;
        assert!(changed.check(&peer, now).is_err());
        let mut changed = pass.clone();
        changed.device = SecretKey::generate().public().to_string();
        assert!(changed.check(&peer, now).is_err());
        let mut changed = pass;
        changed.device = "not a key".into();
        assert!(changed.check(&peer, now).is_err());
    }
}
