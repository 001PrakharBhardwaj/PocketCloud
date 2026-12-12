use anyhow::Context;
use clap::Parser;
use pocketcloud_coordinator::{
    api_endpoint, cloud_address, load_or_create_key, open_db, serve, AppState, Listeners, Settings,
};
use pocketcloud_net::NetworkSettings;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "pocketcloud-coordinator",
    version,
    about = "PocketCloud coordination server"
)]
struct Args {
    /// SQLite database file for accounts, devices and the file index.
    #[arg(long, env = "PC_DB", default_value = "pocketcloud.db")]
    db: String,
    /// The coordinator's secret key: its identity in the cloud address. Created
    /// on first start. Default: next to the database, ending in .key.
    #[arg(long, env = "PC_KEY")]
    key: Option<PathBuf>,
    /// Relay that connects devices on other networks: "default" (free public
    /// relays), "none" (devices on this network only), or your own relay's URL.
    #[arg(long, env = "PC_RELAY", default_value = "default")]
    relay: String,
    /// Local UDP address for encrypted connections from devices. A fixed port
    /// keeps the cloud address the same across restarts.
    #[arg(long, env = "PC_BIND", default_value = "0.0.0.0:7070")]
    bind: String,
    /// Also answer plain HTTP here (unencrypted: keep it on this machine or a
    /// network you trust), or "none".
    #[arg(long, env = "PC_LISTEN", default_value = "127.0.0.1:8080")]
    listen: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| pocketcloud_net::DEFAULT_LOG_FILTER.into()),
        )
        .init();
    let args = Args::parse();
    let pool = open_db(&args.db).await?;

    let key_path = args
        .key
        .clone()
        .unwrap_or_else(|| PathBuf::from(&args.db).with_extension("key"));
    let key = load_or_create_key(&key_path)?;
    let network = NetworkSettings {
        relay: Some(args.relay.clone()),
        bind: Some(args.bind.clone()),
    };
    pocketcloud_net::check_settings(&network)?;
    let endpoint = api_endpoint(key, &network).await?;
    if network.uses_public_relays() {
        // The address should name the relay, so devices elsewhere can connect.
        println!("Connecting to the relay servers...");
        if tokio::time::timeout(Duration::from_secs(20), endpoint.online())
            .await
            .is_err()
        {
            println!(
                "Couldn't reach the relay servers yet. Until it can, the address below only works \
                 for devices on this network; restart once this machine is online."
            );
        }
    }

    let http = match args.listen.trim() {
        "none" | "off" | "" => None,
        listen => Some(
            tokio::net::TcpListener::bind(listen)
                .await
                .with_context(|| format!("can't listen on {listen}"))?,
        ),
    };

    println!("PocketCloud coordinator is running.");
    println!("  Cloud address (sign in and add devices with it):");
    println!("    {}", cloud_address(&endpoint));
    if let Some(listener) = &http {
        println!("  Local HTTP: http://{}", listener.local_addr()?);
    }
    println!("  Database: {}   Key: {}", args.db, key_path.display());
    println!("  Press Ctrl-C to stop.");

    let listeners = Listeners {
        http,
        iroh: Some(endpoint),
    };
    serve(listeners, AppState::new(pool, Settings::default()), async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}
