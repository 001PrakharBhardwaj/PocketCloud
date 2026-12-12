//! PocketCloud coordinator: the control plane that ties a user's devices into one cloud.

mod api;
mod auth;
mod error;

use anyhow::Context;
use clap::Parser;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::str::FromStr;

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
}

#[derive(Parser)]
#[command(name = "pocketcloud-coordinator", version, about = "PocketCloud coordination server")]
struct Args {
    /// Address to listen on.
    #[arg(long, env = "PC_LISTEN", default_value = "0.0.0.0:8080")]
    listen: String,
    /// SQLite database file for accounts, devices and the file index.
    #[arg(long, env = "PC_DB", default_value = "pocketcloud.db")]
    db: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();

    let options = SqliteConnectOptions::from_str(&format!("sqlite://{}", args.db))?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await
        .with_context(|| format!("opening database {}", args.db))?;
    sqlx::raw_sql(include_str!("schema.sql")).execute(&pool).await?;

    tokio::spawn(api::janitor(pool.clone()));

    let app = api::router(AppState { pool });
    let listener = tokio::net::TcpListener::bind(&args.listen)
        .await
        .with_context(|| format!("binding {}", args.listen))?;
    tracing::info!("coordinator listening on {}", args.listen);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
