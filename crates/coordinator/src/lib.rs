//! PocketCloud coordinator: the control plane that ties a user's devices into one cloud.
//!
//! It stores metadata only (accounts, devices, the file index, presence and
//! queued work). File contents move directly between the user's devices.

pub mod api;
mod auth;
mod error;

use anyhow::Context;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{ConnectOptions, Connection, SqlitePool};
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
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            offline_after_secs: pocketcloud_proto::OFFLINE_AFTER_SECS,
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub settings: Arc<Settings>,
}

impl AppState {
    pub fn new(pool: SqlitePool, settings: Settings) -> Self {
        Self {
            pool,
            settings: Arc::new(settings),
        }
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
        let mut conn = options
            .clone()
            .foreign_keys(false)
            .connect()
            .await
            .with_context(|| format!("opening database {path}"))?;
        MIGRATOR
            .run(&mut conn)
            .await
            .context("upgrading the database schema")?;
        let broken: Vec<(String,)> = sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
            .fetch_all(&mut conn)
            .await?;
        if !broken.is_empty() {
            anyhow::bail!(
                "database integrity check failed after upgrade: {} broken references",
                broken.len()
            );
        }
        conn.close().await?;
    }

    SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(options.foreign_keys(true))
        .await
        .with_context(|| format!("opening database {path}"))
}

/// Serve the API until `shutdown` completes.
pub async fn serve(
    listener: tokio::net::TcpListener,
    state: AppState,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let janitor = tokio::spawn(api::janitor(state.clone()));
    let app = api::router(state).into_make_service_with_connect_info::<SocketAddr>();
    let result = axum::serve(listener, app).with_graceful_shutdown(shutdown).await;
    janitor.abort();
    result.context("server error")
}
