//! Per-device configuration, stored in the PocketCloud home folder.

use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Base URL of the coordinator, e.g. `https://cloud.example.com`.
    pub server: String,
    /// Session token for the signed-in account.
    pub user_token: Option<String>,
    /// Set once this device has joined the cloud.
    pub device: Option<DeviceConfig>,
    /// How this device connects to the others.
    #[serde(default)]
    pub network: NetworkSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceConfig {
    pub id: String,
    pub token: String,
    pub name: String,
    /// The device's secret network key (hex). Its public half is the device's
    /// identity: other devices only accept connections that prove it. Created at
    /// registration (or on first start for devices registered before Phase 2).
    #[serde(default)]
    pub node_key: Option<String>,
}

/// Networking options. The defaults suit almost everyone.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetworkSettings {
    /// Relay servers that help devices on different networks find each other and
    /// carry their (end-to-end encrypted) traffic when no direct path exists:
    /// unset or "default" for the free public relays, "none" for direct
    /// connections only (same network), or the URL of your own relay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    /// Local address to use, e.g. "0.0.0.0:7070" for a fixed port. Unset: any port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<String>,
}

/// Paths inside the home folder. Each device (or test instance) has its own.
#[derive(Debug, Clone)]
pub struct Home {
    pub root: PathBuf,
}

impl Home {
    pub fn new(root: Option<PathBuf>) -> anyhow::Result<Self> {
        let root = match root {
            Some(p) => p,
            None => {
                let base = std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .context("cannot find your home folder; pass --home")?;
                PathBuf::from(base).join(".pocketcloud")
            }
        };
        Ok(Self { root })
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join("config.json")
    }
    /// Finished, verified files this device stores for the cloud.
    pub fn blobs(&self) -> PathBuf {
        self.root.join("blobs")
    }
    /// Uploads still arriving.
    pub fn incoming(&self) -> PathBuf {
        self.root.join("incoming")
    }
    /// Stored files the library didn't expect on this device, set aside for a
    /// while before they are deleted.
    pub fn orphaned(&self) -> PathBuf {
        self.root.join("orphaned")
    }

    /// Set stored files aside after this device left the cloud. Nothing is deleted:
    /// if the device was written off by mistake, its data is still on disk.
    /// Returns the folder they were moved to, if there were any.
    pub fn quarantine_blobs(&self) -> anyhow::Result<Option<PathBuf>> {
        let blobs = self.blobs();
        let has_files = std::fs::read_dir(&blobs)
            .map(|mut d| d.next().is_some())
            .unwrap_or(false);
        if !has_files {
            return Ok(None);
        }
        let stamp = pocketcloud_proto::now_secs();
        let mut dest = self.root.join(format!("removed-{stamp}"));
        let mut n = 1;
        while dest.exists() {
            dest = self.root.join(format!("removed-{stamp}-{n}"));
            n += 1;
        }
        std::fs::rename(&blobs, &dest).with_context(|| format!("moving {} aside", blobs.display()))?;
        std::fs::create_dir_all(&blobs)?;
        Ok(Some(dest))
    }

    pub fn ensure_dirs(&self) -> anyhow::Result<()> {
        for dir in [self.root.clone(), self.blobs(), self.incoming()] {
            std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        Ok(())
    }

    pub fn load(&self) -> anyhow::Result<Config> {
        let path = self.config_path();
        let text = std::fs::read_to_string(&path).with_context(|| {
            format!(
                "no PocketCloud setup in {} (run `pocketcloud signup` or `login` first)",
                self.root.display()
            )
        })?;
        serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))
    }

    pub fn save(&self, config: &Config) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        let path = self.config_path();
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(config)?)?;
        restrict_permissions(&tmp);
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }
}

/// The config holds secrets, so keep it readable by this user only.
fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}
