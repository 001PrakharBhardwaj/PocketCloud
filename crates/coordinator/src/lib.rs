//! PocketCloud coordinator: the control plane that ties a user's devices into one cloud.
//!
//! It stores metadata only (accounts, devices, the file index, presence and
//! queued work). File contents move directly between the user's devices.
//!
//! Devices reach it over iroh by its cloud address (see [`remote`]); a plain
//! HTTP listener serves this machine (and, later, the iPhone's web client).

pub mod api;
mod auth;
pub mod backup;
mod error;
mod limits;
pub mod remote;

pub use remote::{api_endpoint, cloud_address, load_or_create_key};

use anyhow::Context;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// Database migrations, embedded at compile time from `migrations/`.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Tunable behaviour. Production uses the defaults; tests shorten the timers.
#[derive(Debug, Clone)]
pub struct Settings {
    /// A device that has not sent a heartbeat for this long is offline.
    pub offline_after_secs: i64,
    /// A sign-in session not used for this long expires.
    pub session_idle_secs: i64,
    /// Window over which sign-in attempts are counted.
    pub auth_window_secs: u64,
    /// Failed sign-ins (or password checks) allowed per account in the window.
    pub max_failures_per_account: usize,
    /// Failed sign-ins allowed per source in the window, across all accounts. A
    /// source is an IP address for HTTP requests, and the connecting identity
    /// for encrypted (iroh) ones, which reveal no address when relayed.
    pub max_failures_per_ip: usize,
    /// New accounts allowed per source in the window.
    pub max_signups_per_ip: usize,
    /// How often to check whether the database changed and needs a new backup.
    pub backup_check: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            offline_after_secs: pocketcloud_proto::OFFLINE_AFTER_SECS,
            session_idle_secs: 30 * 24 * 3600,
            auth_window_secs: 15 * 60,
            max_failures_per_account: 5,
            max_failures_per_ip: 30,
            max_signups_per_ip: 5,
            backup_check: Duration::from_secs(5 * 60),
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub settings: Arc<Settings>,
    pub(crate) limiter: Arc<limits::Limiter>,
    /// Backups of the database for the owner's devices (off unless enabled).
    pub backups: Option<Arc<backup::Backups>>,
}

impl AppState {
    pub fn new(pool: SqlitePool, settings: Settings) -> Self {
        Self {
            pool,
            limiter: Arc::new(limits::Limiter::new(Duration::from_secs(
                settings.auth_window_secs,
            ))),
            settings: Arc::new(settings),
            backups: None,
        }
    }

    /// Take backups of the database (into `dir`, holding the coordinator's
    /// `key`) and offer them to the owner's devices.
    pub fn with_backups(mut self, dir: std::path::PathBuf, key: String) -> Self {
        self.backups = Some(Arc::new(backup::Backups::new(dir, key)));
        self
    }

    /// Whether a device counts as online right now.
    pub(crate) fn online(&self, last_seen: i64, signed_off: i64, now: i64) -> bool {
        signed_off == 0 && last_seen > 0 && now - last_seen <= self.settings.offline_after_secs
    }
}

/// Start a transaction that takes the write lock immediately.
///
/// Use it whenever a transaction reads and then writes: a plain `BEGIN` could
/// fail with "database is locked" if another write lands in between, while
/// `BEGIN IMMEDIATE` waits its turn (up to the busy timeout) instead.
pub(crate) async fn write_tx(
    pool: &SqlitePool,
) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>, sqlx::Error> {
    pool.begin_with("BEGIN IMMEDIATE").await
}

/// Open (creating if needed) the database and bring its schema up to date.
pub async fn open_db(path: &str) -> anyhow::Result<SqlitePool> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(10));

    // Migrations run on their own connection with foreign-key enforcement off,
    // as SQLite requires for rebuilding a table that others reference. Integrity
    // is then verified for the whole database before anything else touches it.
    {
        // A pool of one connection: the same as a single connection, and a
        // pool keeps the futures of callers provably `Send` (a plain
        // connection trips a compiler limitation in sqlx's migrator).
        let conn = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone().foreign_keys(false))
            .await
            .with_context(|| format!("opening database {path}"))?;
        MIGRATOR
            .run(&conn)
            .await
            .context("upgrading the database schema")?;
        let broken: Vec<(String,)> = sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
            .fetch_all(&conn)
            .await?;
        if !broken.is_empty() {
            anyhow::bail!(
                "database integrity check failed after upgrade: {} broken references",
                broken.len()
            );
        }
        conn.close().await;
    }

    SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(options.foreign_keys(true))
        .await
        .with_context(|| format!("opening database {path}"))
}

/// Where the coordinator takes requests.
#[derive(Default)]
pub struct Listeners {
    /// Plain HTTP: for this machine, or a network you trust.
    pub http: Option<tokio::net::TcpListener>,
    /// Encrypted connections from devices anywhere, by cloud address.
    pub iroh: Option<iroh::Endpoint>,
}

/// Serve the API until `shutdown` completes.
pub async fn serve(
    listeners: Listeners,
    state: AppState,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let janitor = tokio::spawn(api::janitor(state.clone()));
    let backups = tokio::spawn(backup::keep_backing_up(
        state.clone(),
        state.settings.backup_check,
    ));
    let router = api::router(state);
    let remote = listeners
        .iroh
        .clone()
        .map(|endpoint| tokio::spawn(remote::serve(endpoint, router.clone())));
    let result = match listeners.http {
        Some(listener) => {
            let app = router.into_make_service_with_connect_info::<SocketAddr>();
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await
                .context("server error")
        }
        None => {
            shutdown.await;
            Ok(())
        }
    };
    if let Some(endpoint) = listeners.iroh {
        endpoint.close().await;
    }
    // Wait for the background work to end too, so nothing (such as the network
    // port) is still held once this returns.
    for task in remote.into_iter().chain([janitor, backups]) {
        task.abort();
        let _ = task.await;
    }
    result
}
