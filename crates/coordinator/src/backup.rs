//! Backups of the coordinator's database, kept by the owner's devices.
//!
//! The coordinator is the cloud's single source of truth: which files exist,
//! where they are, which devices belong to whom. If the machine running it is
//! lost, the files are still on the devices but nobody knows what they are. So
//! the coordinator regularly takes a snapshot of its database, and the devices
//! of the cloud's owner fetch it (see heartbeats) and keep the latest few.
//!
//! A snapshot is a complete SQLite database plus one extra table,
//! `pocketcloud_backup`, holding the coordinator's key, so a restored
//! coordinator has the same identity and devices find it again.
//! [`restore`] turns a snapshot back into a database and key file.

use crate::AppState;
use anyhow::Context;
use pocketcloud_proto::{now_secs, BackupInfo};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{ConnectOptions, Connection, SqliteConnection, SqlitePool};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The snapshot the owner's devices are offered, kept next to the database.
const LATEST: &str = "latest.pcbackup";

/// Snapshots of this format (or older) can be restored by this version.
const FORMAT: i64 = 1;

/// Tables that only hold short-lived permissions: not backed up.
const SKIPPED_TABLES: &[&str] = &["tickets", "preview_tickets", "pairings", "sqlite_sequence"];

/// Columns that change all the time without changing anything that matters
/// for a restore (presence, activity times). They don't trigger a new snapshot.
const RESTLESS_COLUMNS: &[(&str, &str)] = &[
    ("devices", "last_seen"),
    ("devices", "disk_free_bytes"),
    ("devices", "signed_off"),
    ("devices", "node_addr"),
    ("files", "touched_at"),
    // Changes with every new device address (see migration 0009).
    ("library_revisions", "peers"),
    ("relocations", "touched_at"),
    ("sessions", "last_used_at"),
];

/// Taking and offering snapshots.
pub struct Backups {
    dir: PathBuf,
    /// The coordinator's key, as stored in its key file.
    key: String,
    latest: Mutex<Option<Latest>>,
}

#[derive(Clone)]
struct Latest {
    info: BackupInfo,
    /// Fingerprint of what the snapshot holds, table by table, to tell
    /// whether (and where) anything changed since.
    content: Vec<(String, String)>,
}

impl Backups {
    /// Snapshots go in `dir`; `key` is the coordinator's key file content.
    pub fn new(dir: PathBuf, key: String) -> Self {
        Self {
            dir,
            key,
            latest: Mutex::new(None),
        }
    }

    /// The snapshot on offer, if one has been taken.
    pub fn latest(&self) -> Option<BackupInfo> {
        self.latest.lock().unwrap().as_ref().map(|l| l.info.clone())
    }

    /// Where the snapshot on offer is.
    pub fn latest_path(&self) -> PathBuf {
        self.dir.join(LATEST)
    }

    /// Take a new snapshot if the database changed since the last one.
    /// Returns whether one was taken.
    pub async fn refresh(&self, pool: &SqlitePool) -> anyhow::Result<bool> {
        let content = {
            let mut conn = pool.acquire().await?;
            fingerprint(&mut conn).await?
        };
        let changed: Vec<String> = {
            let latest = self.latest.lock().unwrap();
            let before = latest.as_ref().map(|l| l.content.as_slice()).unwrap_or(&[]);
            content
                .iter()
                .filter(|table| !before.contains(table))
                .map(|(name, _)| name.clone())
                .collect()
        };
        let same_tables =
            self.latest.lock().unwrap().as_ref().map(|l| l.content.len()) == Some(content.len());
        if changed.is_empty() && same_tables {
            return Ok(false);
        }
        tokio::fs::create_dir_all(&self.dir).await?;
        let tmp = self.dir.join(format!("{LATEST}.tmp"));
        let info = snapshot(pool, &self.key, &tmp).await?;
        // What the snapshot holds, which can be newer than what was looked at
        // a moment ago: changes keep landing while it's taken.
        let content = {
            let mut conn = SqliteConnectOptions::new()
                .filename(&tmp)
                .read_only(true)
                .connect()
                .await?;
            let content = fingerprint(&mut conn).await;
            conn.close().await?;
            content?
        };
        tokio::fs::rename(&tmp, self.latest_path()).await?;
        tracing::info!(size = info.size, changed = %changed.join(", "), "took a backup of the coordinator's database");
        *self.latest.lock().unwrap() = Some(Latest { info, content });
        Ok(true)
    }
}

/// Take snapshots for as long as the coordinator runs: at start, then every
/// `every`, when something changed.
pub async fn keep_backing_up(state: AppState, every: std::time::Duration) {
    let Some(backups) = state.backups.clone() else {
        return;
    };
    loop {
        if let Err(e) = backups.refresh(&state.pool).await {
            tracing::warn!("couldn't back up the coordinator's database: {e:#}");
        }
        tokio::time::sleep(every).await;
    }
}

/// Write a snapshot of the database to `out` (which must not exist yet).
pub async fn snapshot(pool: &SqlitePool, key: &str, out: &Path) -> anyhow::Result<BackupInfo> {
    let _ = tokio::fs::remove_file(out).await;
    let target = out.to_str().context("the backup path isn't valid text")?;
    // A consistent copy, taken while the coordinator keeps working.
    sqlx::query("VACUUM INTO ?")
        .bind(target)
        .execute(pool)
        .await
        .context("copying the database")?;
    let created_at = now_secs();
    let mut conn = open_file(out).await?;
    for table in SKIPPED_TABLES {
        if *table != "sqlite_sequence" {
            sqlx::query(&format!("DELETE FROM {table}"))
                .execute(&mut conn)
                .await?;
        }
    }
    sqlx::query("CREATE TABLE pocketcloud_backup (format INTEGER NOT NULL, created_at INTEGER NOT NULL, coordinator_key TEXT NOT NULL)")
        .execute(&mut conn)
        .await?;
    sqlx::query("INSERT INTO pocketcloud_backup VALUES (?, ?, ?)")
        .bind(FORMAT)
        .bind(created_at)
        .bind(key.trim())
        .execute(&mut conn)
        .await?;
    sqlx::query("VACUUM").execute(&mut conn).await?;
    conn.close().await?;
    restrict_permissions(out);
    let (size, blake3) = hash_file(out).await?;
    Ok(BackupInfo {
        created_at,
        size,
        blake3,
    })
}

/// What a restore brought back.
#[derive(Debug)]
pub struct Restored {
    /// When the snapshot was taken.
    pub created_at: i64,
    pub accounts: i64,
    pub devices: i64,
    pub files: i64,
    /// Where an existing database or key was moved to make room, if anything was.
    pub replaced: Vec<PathBuf>,
}

/// Turn a snapshot back into a database at `db` and a key file at `key`.
/// Existing files are only replaced with `force`, and then moved aside rather
/// than deleted.
pub async fn restore(backup: &Path, db: &Path, key: &Path, force: bool) -> anyhow::Result<Restored> {
    let (created_at, key_text) = read_backup(backup)
        .await
        .with_context(|| format!("{} is not a PocketCloud backup", backup.display()))?;
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    let existing: Vec<&Path> = [db, key].into_iter().filter(|p| p.exists()).collect();
    if !existing.is_empty() && !force {
        anyhow::bail!(
            "{} already exists; to replace it with the backup, run the restore again with --force \
             (the current files are kept, renamed)",
            existing[0].display()
        );
    }
    let mut replaced = Vec::new();
    let stamp = now_secs();
    let db_aside = PathBuf::from(format!("{}.replaced-{stamp}", db.display()));
    for path in existing.iter().copied() {
        let aside = PathBuf::from(format!("{}.replaced-{stamp}", path.display()));
        std::fs::rename(path, &aside).with_context(|| format!("moving {} aside", path.display()))?;
        replaced.push(aside);
    }
    // The database's write-ahead log holds its latest changes: it goes with
    // the database, under the name SQLite looks for next to it.
    if wal.exists() {
        let aside = PathBuf::from(format!("{}-wal", db_aside.display()));
        std::fs::rename(&wal, &aside).with_context(|| format!("moving {} aside", wal.display()))?;
    }
    let _ = std::fs::remove_file(format!("{}-shm", db.display()));

    let tmp = PathBuf::from(format!("{}.restoring", db.display()));
    std::fs::copy(backup, &tmp).with_context(|| format!("copying to {}", tmp.display()))?;
    let mut conn = open_file(&tmp).await?;
    sqlx::query("DROP TABLE pocketcloud_backup")
        .execute(&mut conn)
        .await?;
    // Nothing was online at the moment of the backup that is still known to be.
    sqlx::query("UPDATE devices SET signed_off = 1")
        .execute(&mut conn)
        .await?;
    conn.close().await?;
    std::fs::rename(&tmp, db).with_context(|| format!("writing {}", db.display()))?;

    let key_tmp = key.with_extension("key.tmp");
    std::fs::write(&key_tmp, &key_text).with_context(|| format!("writing {}", key_tmp.display()))?;
    restrict_permissions(&key_tmp);
    std::fs::rename(&key_tmp, key).with_context(|| format!("writing {}", key.display()))?;

    // Bring the schema up to date (the backup may come from an older version).
    let pool = crate::open_db(db.to_str().context("the database path isn't valid text")?).await?;
    let count = |table: &'static str| {
        let pool = pool.clone();
        async move {
            let (n,): (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&pool)
                .await?;
            Ok::<_, anyhow::Error>(n)
        }
    };
    let restored = Restored {
        created_at,
        accounts: count("users").await?,
        devices: count("devices").await?,
        files: count("files").await?,
        replaced,
    };
    pool.close().await;
    Ok(restored)
}

/// The snapshot's time and the key it holds.
async fn read_backup(path: &Path) -> anyhow::Result<(i64, String)> {
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .connect()
        .await?;
    let row: (i64, i64, String) =
        sqlx::query_as("SELECT format, created_at, coordinator_key FROM pocketcloud_backup")
            .fetch_one(&mut conn)
            .await?;
    conn.close().await?;
    let (format, created_at, key) = row;
    if format > FORMAT {
        anyhow::bail!("it was made by a newer version of PocketCloud; update this one first");
    }
    pocketcloud_net::parse_key(&key).context("the key in it is damaged")?;
    Ok((created_at, key))
}

/// A database file opened on its own, without a write-ahead log, so that it
/// stays one self-contained file.
async fn open_file(path: &Path) -> anyhow::Result<SqliteConnection> {
    SqliteConnectOptions::new()
        .filename(path)
        .journal_mode(SqliteJournalMode::Delete)
        .connect()
        .await
        .with_context(|| format!("opening {}", path.display()))
}

/// A fingerprint of everything a restore would bring back, ignoring presence
/// and activity times.
async fn fingerprint(conn: &mut SqliteConnection) -> anyhow::Result<Vec<(String, String)>> {
    let mut tables_seen = Vec::new();
    let tables: Vec<(String,)> =
        sqlx::query_as("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .fetch_all(&mut *conn)
            .await?;
    for (table,) in tables {
        if SKIPPED_TABLES.contains(&table.as_str()) || table == "pocketcloud_backup" {
            continue;
        }
        let columns: Vec<(String,)> = sqlx::query_as("SELECT name FROM pragma_table_info(?) ORDER BY cid")
            .bind(&table)
            .fetch_all(&mut *conn)
            .await?;
        let columns: Vec<String> = columns
            .into_iter()
            .map(|(c,)| c)
            .filter(|c| !RESTLESS_COLUMNS.contains(&(table.as_str(), c.as_str())))
            .map(|c| format!("quote(\"{}\")", c.replace('"', "\"\"")))
            .collect();
        if columns.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT {} FROM \"{}\" ORDER BY rowid",
            columns.join(" || ',' || "),
            table.replace('"', "\"\"")
        );
        let mut hasher = blake3::Hasher::new();
        let rows: Vec<(String,)> = sqlx::query_as(&sql).fetch_all(&mut *conn).await?;
        for (row,) in rows {
            hasher.update(row.as_bytes());
            hasher.update(b"\n");
        }
        tables_seen.push((table, hasher.finalize().to_hex().to_string()));
    }
    Ok(tables_seen)
}

async fn hash_file(path: &Path) -> anyhow::Result<(u64, String)> {
    let bytes = tokio::fs::read(path).await?;
    Ok((bytes.len() as u64, blake3::hash(&bytes).to_hex().to_string()))
}

/// Backups hold the coordinator's key: readable by this user only.
fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}
