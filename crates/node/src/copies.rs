//! This device's copies of its account's library and device list.
//!
//! The storage node keeps them up to date: each heartbeat says which revision
//! is current, and a copy is fetched again only when it changed. While the
//! coordinator can't be reached they let this device show the library, read
//! files from the other devices, and check who may read files from it.

use crate::config::Home;
use pocketcloud_proto::{LibraryCopy, PeersCopy};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A copy as kept on disk, with when it was received.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Kept<T> {
    /// When this device received it (Unix seconds).
    pub kept_at: i64,
    pub copy: T,
}

/// What this device's storage node last found out about the coordinator.
/// Written when that changes (and once a minute while it can't be reached),
/// so other programs on the device needn't wait long for a coordinator that
/// is off.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Contact {
    /// Whether the node's last heartbeat got an answer.
    pub reachable: bool,
    /// When a heartbeat last got an answer (Unix seconds), if one ever did.
    pub last_answer: Option<i64>,
    /// When this was written.
    pub checked_at: i64,
}

impl Contact {
    /// The node found the coordinator unreachable a moment ago (and, as far
    /// as can be told, is still running and checking).
    pub fn recently_unreachable(&self, now: i64) -> bool {
        !self.reachable && now - self.checked_at <= CONTACT_FRESH_SECS
    }
}

/// While the coordinator is unreachable, the note is renewed this often.
pub const CONTACT_RENEW_SECS: i64 = 60;
/// A note older than this says nothing about now (the node may have stopped).
const CONTACT_FRESH_SECS: i64 = 2 * CONTACT_RENEW_SECS + 30;

pub fn contact_path(home: &Home) -> PathBuf {
    home.library_copies().join("contact.json")
}

/// What the storage node last found out about the coordinator, if anything.
pub fn read_contact(home: &Home) -> Option<Contact> {
    read(&contact_path(home))
}

pub fn library_path(home: &Home) -> PathBuf {
    home.library_copies().join("library.json")
}

pub fn peers_path(home: &Home) -> PathBuf {
    home.library_copies().join("peers.json")
}

/// The library as this device last received it, if it has a copy.
pub fn read_library(home: &Home) -> Option<Kept<LibraryCopy>> {
    read(&library_path(home))
}

/// The account's devices as this device last received them, if it has a copy.
pub fn read_peers(home: &Home) -> Option<Kept<PeersCopy>> {
    read(&peers_path(home))
}

fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = std::fs::read(path).ok()?;
    match serde_json::from_slice(&bytes) {
        Ok(copy) => Some(copy),
        Err(e) => {
            tracing::warn!("ignoring a damaged copy {}: {e}", path.display());
            None
        }
    }
}

/// Keep a copy, replacing the previous one only once it is completely written.
/// Readable by this user only: it names every file in the library.
pub(crate) async fn store<T: Serialize>(path: &Path, kept: &T) -> anyhow::Result<()> {
    let dir = path.parent().expect("copies are in a folder");
    tokio::fs::create_dir_all(dir).await?;
    restrict(dir, 0o700);
    let bytes = serde_json::to_vec(kept)?;
    let tmp = path.with_extension("tmp");
    tokio::fs::write(&tmp, &bytes).await?;
    restrict(&tmp, 0o600);
    if let Err(e) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e.into());
    }
    Ok(())
}

/// [`store`], for small files, from code that can't wait.
pub(crate) fn store_now<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    let dir = path.parent().expect("copies are in a folder");
    std::fs::create_dir_all(dir)?;
    restrict(dir, 0o700);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(value)?)?;
    restrict(&tmp, 0o600);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// Sign-ins a gateway on this device may serve the copies to (see
/// [`crate::gateway`]).
pub fn sign_ins_path(home: &Home) -> PathBuf {
    home.library_copies().join("sign-ins.json")
}

/// When the copies were last known to be current: when they were received,
/// or when the coordinator last answered this device's storage node since.
pub fn current_as_of(home: &Home, kept_at: i64) -> i64 {
    let last_answer = read_contact(home).and_then(|c| c.last_answer);
    last_answer.unwrap_or(0).max(kept_at)
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    read(path)
}

/// Delete the copies (the device left the cloud).
pub fn forget(home: &Home) {
    let _ = std::fs::remove_dir_all(home.library_copies());
}

fn restrict(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
}
