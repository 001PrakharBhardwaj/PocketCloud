//! Shared wire types for PocketCloud.
//!
//! Everything that travels between a device and the coordinator (or between
//! two devices) is defined here, so both sides always agree on the contract.

mod library;

pub use library::*;

use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

/// How often a device tells the coordinator it is alive.
pub const HEARTBEAT_INTERVAL_SECS: u64 = 5;
/// A device that has not sent a heartbeat for this long is shown as offline.
pub const OFFLINE_AFTER_SECS: i64 = 15;
/// Most bytes accepted for a device's network address description.
pub const MAX_NODE_ADDR_BYTES: usize = 4096;

// ---------- accounts ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthRequest {
    pub email: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenResponse {
    pub token: String,
    pub user_id: String,
}

pub const MIN_PASSWORD_LEN: usize = 8;
pub const MAX_PASSWORD_LEN: usize = 1024;

/// Check a new password.
pub fn validate_password(password: &str) -> Result<(), String> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(format!("password must be at least {MIN_PASSWORD_LEN} characters"));
    }
    if password.len() > MAX_PASSWORD_LEN {
        return Err(format!("password must be at most {MAX_PASSWORD_LEN} bytes"));
    }
    Ok(())
}

/// A sign-in session (devices have their own credentials and are not sessions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    /// The app that signed in, as it described itself.
    pub client: String,
    pub created_at: i64,
    pub last_used_at: i64,
    /// This is the session making the request.
    pub current: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangePasswordResponse {
    /// Other sign-in sessions that were signed out.
    pub signed_out_sessions: u64,
}

// ---------- devices ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterDeviceRequest {
    pub name: String,
    pub platform: String,
    /// How much of this device's storage the user lends to the cloud.
    pub quota_bytes: u64,
    /// The device's permanent network identity (its public key, 64 hex characters).
    pub node_id: String,
}

/// How long an invitation to add a device works.
pub const PAIRING_SECS: u64 = 10 * 60;

/// An invitation to add a device to the account: a single-use code. Shown on
/// the inviting device as a link (the cloud address plus `pair=<code>`, see
/// `pocketcloud_net::format_pairing_link`) and as a QR code of that link.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingCode {
    pub code: String,
    /// Seconds until it stops working.
    pub expires_in: u64,
}

/// Join the account an invitation is from (no sign-in needed: the code is
/// the permission). Answered like [`RegisterDeviceRequest`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairRequest {
    pub code: String,
    pub name: String,
    pub platform: String,
    pub quota_bytes: u64,
    pub node_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterDeviceResponse {
    pub device_id: String,
    pub device_token: String,
}

/// Changes to a device's settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateDeviceRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoveDeviceResponse {
    /// Files that were on the device and are now marked lost (only when removed as lost).
    pub lost_files: u64,
}

/// Longest allowed device name, in bytes.
pub const MAX_DEVICE_NAME_BYTES: usize = 64;

/// Check a device name. "this" and "self" are reserved: they mean "the device I'm using".
pub fn validate_device_name(name: &str) -> Result<(), String> {
    validate_name(name)?;
    if name.len() > MAX_DEVICE_NAME_BYTES {
        return Err(format!(
            "device names can be at most {MAX_DEVICE_NAME_BYTES} bytes long"
        ));
    }
    if name.eq_ignore_ascii_case("this") || name.eq_ignore_ascii_case("self") {
        return Err(format!("'{name}' is reserved; it means \"the device I'm using\""));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    /// Must match the identity the device registered with.
    pub node_id: String,
    /// How to reach the device right now (relay and direct addresses), as the
    /// device's networking layer describes it. Opaque to the coordinator.
    pub node_addr: String,
    /// Free space actually left on the device's disk.
    pub disk_free_bytes: u64,
    /// Files (by id) the device is receiving right now. Keeps their uploads and
    /// moves from timing out while the bytes are still flowing.
    #[serde(default)]
    pub receiving: Vec<String>,
}

/// At most this many files are listed in [`HeartbeatRequest::receiving`].
pub const MAX_RECEIVING: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatResponse {
    /// Work the coordinator queued for this device while it was away.
    pub ops: Vec<PendingOp>,
    /// The latest backup of the coordinator's database, offered to the devices
    /// of the cloud's owner (fetch it from `/api/backup` if it's new).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<BackupInfo>,
    /// Which version of the account's library and device list is current. A
    /// device whose copy has another revision fetches a new one
    /// (`/api/devices/library-copy`, `/api/devices/peers`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copies: Option<CopyRevisions>,
}

/// Tokens that change whenever the library or the device list changes. Only
/// compare them for equality: they are random, not counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyRevisions {
    pub library: String,
    pub peers: String,
}

/// A device's copy of its account's library, kept so it can be browsed while
/// the coordinator is unreachable.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LibraryCopy {
    /// [`CopyRevisions::library`] at the moment this was read.
    pub revision: String,
    /// Presence in it (`host_online`, `available`, `host_last_seen`) is as of
    /// when it was taken: it doesn't change the revision.
    pub library: Library,
}

/// Another device of the same account, as a device needs to know it to read
/// files from it (and to let it read) without the coordinator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerDevice {
    pub id: String,
    pub name: String,
    pub platform: String,
    /// Its network identity (public key); `None` until it has one.
    pub node_id: Option<String>,
    /// Its last known address (see [`HeartbeatRequest::node_addr`]).
    pub node_addr: String,
}

/// A device's copy of its account's devices.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PeersCopy {
    /// [`CopyRevisions::peers`] at the moment this was read.
    pub revision: String,
    /// Every device of the account, the one asking included (not removed ones).
    pub devices: Vec<PeerDevice>,
}

/// A snapshot of the coordinator's database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupInfo {
    /// When it was taken (Unix seconds).
    pub created_at: i64,
    pub size: u64,
    pub blake3: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpKind {
    /// Delete the local copy of a file.
    Delete,
    /// Fetch a file from another device as part of moving it here.
    Fetch,
    /// Work this version doesn't know about. Ignored (and not acknowledged).
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingOp {
    pub id: i64,
    pub kind: OpKind,
    pub file_id: String,
    /// For [`OpKind::Fetch`]: the move this fetch belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relocation_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AckOpsRequest {
    pub op_ids: Vec<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub online: bool,
    pub last_seen: i64,
    /// The device's network identity, once it has one.
    pub node_id: Option<String>,
    pub quota_bytes: u64,
    /// Bytes of cloud files stored on this device.
    pub used_bytes: u64,
    /// Bytes reserved by uploads that are in progress.
    pub reserved_bytes: u64,
    /// Space a new upload can use right now (quota and real disk both respected).
    pub free_bytes: u64,
}

// ---------- files ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileState {
    /// Space reserved, bytes still travelling to the storage device.
    Pending,
    /// Stored and verified on its device.
    Available,
    /// Deleted by the user; waiting for the device to remove the bytes.
    Deleting,
    /// Its device was removed from the cloud as lost, so the data is gone.
    Lost,
    /// A storage check found its device no longer has the bytes (or they
    /// changed size). It becomes available again if they reappear.
    Missing,
}

impl FileState {
    pub fn as_str(self) -> &'static str {
        match self {
            FileState::Pending => "pending",
            FileState::Available => "available",
            FileState::Deleting => "deleting",
            FileState::Lost => "lost",
            FileState::Missing => "missing",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(FileState::Pending),
            "available" => Some(FileState::Available),
            "deleting" => Some(FileState::Deleting),
            "lost" => Some(FileState::Lost),
            "missing" => Some(FileState::Missing),
            _ => None,
        }
    }
}

/// A device checks its stored files against the library this often.
pub const INVENTORY_INTERVAL_SECS: u64 = 60;

/// One file a device has on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InventoryEntry {
    pub id: String,
    pub size: u64,
}

/// Every file a device has on disk, sent so the coordinator can compare it with the library.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InventoryRequest {
    pub files: Vec<InventoryEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InventoryResponse {
    /// Files on the device that the library doesn't expect there. The device
    /// sets them aside (it does not delete them outright).
    pub orphans: Vec<String>,
    /// Files newly found missing from the device.
    pub missing: u64,
    /// Missing files that are back.
    pub restored: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub blake3: String,
    pub state: FileState,
    /// Folder the file is in; [`ROOT_FOLDER`] for the top level.
    pub folder_id: String,
    pub host_device_id: String,
    pub host_device_name: String,
    pub host_online: bool,
    pub host_last_seen: i64,
    /// True when the file can be downloaded right now.
    pub available: bool,
    /// Name of the device the file is being moved to, while a move is under way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moving_to: Option<String>,
    pub created_at: i64,
}

/// Changes to a file's place in the library. Only the index changes; no bytes move.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateFileRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
}

/// Ask for a file to be moved to another device (keeping exactly one copy).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelocateRequest {
    pub target_device_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RelocationState {
    /// Waiting for, or in the middle of, the transfer.
    Pending,
    /// The file now lives on the target device.
    Done,
    /// The move didn't happen; the file is still where it was.
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelocationInfo {
    pub id: String,
    pub file_id: String,
    pub file_name: String,
    pub size: u64,
    pub source_device_name: String,
    pub target_device_name: String,
    pub state: RelocationState,
    /// Why it failed, for [`RelocationState::Failed`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at: i64,
}

/// Where the target device fetches a file from during a move.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelocationSource {
    pub file_id: String,
    pub node_id: String,
    pub node_addr: String,
    pub ticket: String,
    pub size: u64,
    pub blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelocationFailure {
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateUploadRequest {
    pub name: String,
    pub size: u64,
    pub blake3: String,
    pub target_device_id: String,
    /// Folder to put the file in; [`ROOT_FOLDER`] (the default) for the top level.
    #[serde(default)]
    pub folder_id: String,
    /// Network identity of the device that will send the bytes; the ticket works for it only.
    pub client_node_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateDownloadRequest {
    /// Network identity of the device that will fetch the bytes; the ticket works for it only.
    pub client_node_id: String,
}

/// Permission to move one file to or from one storage device.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferTicket {
    pub file_id: String,
    pub ticket: String,
    pub device_name: String,
    /// The storage device's network identity and current address.
    pub node_id: String,
    pub node_addr: String,
}

/// Ask for permission to fetch previews from one storage device.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreatePreviewTicketRequest {
    /// Network identity of the device that will fetch the previews; the ticket works for it only.
    pub client_node_id: String,
}

/// Permission to fetch the previews of every file stored on one device, for a while.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewTicket {
    pub device_id: String,
    pub ticket: String,
    /// The storage device's network identity and current address.
    pub node_id: String,
    pub node_addr: String,
    /// Seconds until the ticket stops working.
    pub expires_in: u64,
}

/// A storage device checks a preview ticket presented to it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedeemPreviewTicketRequest {
    pub ticket: String,
    /// The verified network identity of the device presenting the ticket.
    pub peer_node_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedeemPreviewTicketResponse {
    /// Seconds the ticket remains valid; the storage device may remember it until then.
    pub expires_in: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TicketKind {
    Upload,
    Download,
}

impl TicketKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TicketKind::Upload => "upload",
            TicketKind::Download => "download",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedeemTicketRequest {
    pub ticket: String,
    /// The verified network identity of the device presenting the ticket.
    pub peer_node_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedeemTicketResponse {
    pub file_id: String,
    pub kind: TicketKind,
    pub size: u64,
    pub blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitRequest {
    pub blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OkResponse {
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
}

// ---------- helpers ----------

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn is_online(last_seen: i64, now: i64) -> bool {
    last_seen > 0 && now - last_seen <= OFFLINE_AFTER_SECS
}

/// A BLAKE3 digest written as 64 lowercase hex characters.
pub fn is_valid_hash(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Parse sizes like `500MB`, `1.5GB`, `2TB` or plain bytes. Units are powers of 1024.
pub fn parse_size(input: &str) -> Option<u64> {
    let s = input.trim().to_ascii_uppercase().replace(' ', "");
    let split = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let value: f64 = num.parse().ok()?;
    let mult: u64 = match unit {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1 << 10,
        "M" | "MB" | "MIB" => 1 << 20,
        "G" | "GB" | "GIB" => 1 << 30,
        "T" | "TB" | "TIB" => 1 << 40,
        _ => return None,
    };
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some((value * mult as f64).round() as u64)
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

pub fn human_ago(ts: i64, now: i64) -> String {
    if ts <= 0 {
        return "never".into();
    }
    let d = (now - ts).max(0);
    match d {
        0..=59 => format!("{d}s ago"),
        60..=3599 => format!("{}m ago", d / 60),
        3600..=86399 => format!("{}h ago", d / 3600),
        _ => format!("{}d ago", d / 86400),
    }
}

/// A length of time for people: "30 days", "1 hour", "45 seconds".
pub fn human_duration(secs: i64) -> String {
    let secs = secs.max(0);
    let (n, unit) = match secs {
        0..=59 => (secs, "second"),
        60..=3599 => (secs / 60, "minute"),
        3600..=86399 => (secs / 3600, "hour"),
        _ => (secs / 86400, "day"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_naturally() {
        assert_eq!(human_duration(1), "1 second");
        assert_eq!(human_duration(2), "2 seconds");
        assert_eq!(human_duration(3600), "1 hour");
        assert_eq!(human_duration(30 * 24 * 3600), "30 days");
    }

    #[test]
    fn passwords_are_checked() {
        assert!(validate_password("short").is_err());
        assert!(validate_password("long enough").is_ok());
        assert!(validate_password(&"x".repeat(MAX_PASSWORD_LEN + 1)).is_err());
        // Length counts characters, not bytes.
        assert!(validate_password("пароль12").is_ok());
    }

    #[test]
    fn sizes_parse() {
        assert_eq!(parse_size("1024"), Some(1024));
        assert_eq!(parse_size("10GB"), Some(10 << 30));
        assert_eq!(parse_size("1.5 kb"), Some(1536));
        assert_eq!(parse_size("5PB"), None);
        assert_eq!(parse_size("-1MB"), None);
    }

    #[test]
    fn sizes_format() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(10 << 30), "10.0 GB");
    }

    #[test]
    fn hashes_validate() {
        assert!(is_valid_hash(&"a".repeat(64)));
        assert!(!is_valid_hash(&"A".repeat(64)));
        assert!(!is_valid_hash("abc"));
    }

    #[test]
    fn online_window() {
        assert!(is_online(100, 110));
        assert!(!is_online(100, 100 + OFFLINE_AFTER_SECS + 1));
        assert!(!is_online(0, 5));
    }
}
