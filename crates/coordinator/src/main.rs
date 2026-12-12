use anyhow::Context;
use clap::Parser;
use pocketcloud_coordinator::{open_db, serve, AppState, Settings};

#[derive(Parser)]
#[command(
    name = "pocketcloud-coordinator",
    version,
    about = "PocketCloud coordination server"
)]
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
    let pool = open_db(&args.db).await?;
    let listener = tokio::net::TcpListener::bind(&args.listen)
        .await
        .with_context(|| format!("binding {}", args.listen))?;
    tracing::info!("coordinator listening on {}", args.listen);
    serve(listener, AppState::new(pool, Settings::default()), async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}
