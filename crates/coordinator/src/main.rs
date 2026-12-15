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
    #[arg(long, env = "PC_DB", default_value = "pocketcloud.db", global = true)]
    db: String,
    /// The coordinator's secret key: its identity in the cloud address. Created
    /// on first start. Default: next to the database, ending in .key.
    #[arg(long, env = "PC_KEY", global = true)]
    key: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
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
    /// How often (in seconds) to check whether anything changed and the owner's
    /// devices need a new backup of the database.
    #[arg(long, env = "PC_BACKUP_CHECK_SECS", default_value_t = 300)]
    backup_check_secs: u64,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Write a backup of the database (and key) to a file now, e.g. to move the
    /// coordinator to another machine. The owner's devices also keep backups
    /// automatically.
    Backup {
        /// The file to write.
        #[arg(long)]
        out: PathBuf,
    },
    /// Rebuild the database and key from a backup (one a device kept, or one
    /// written with `backup`). Stop the coordinator first.
    Restore {
        /// The backup file.
        backup: PathBuf,
        /// Replace an existing database and key (they are kept, renamed).
        #[arg(long)]
        force: bool,
    },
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
    let key_path = args
        .key
        .clone()
        .unwrap_or_else(|| PathBuf::from(&args.db).with_extension("key"));
    match &args.command {
        Some(Command::Restore { backup, force }) => {
            let restored =
                pocketcloud_coordinator::backup::restore(backup, args.db.as_ref(), &key_path, *force).await?;
            for aside in &restored.replaced {
                println!("Kept the previous file as {}", aside.display());
            }
            println!(
                "Restored the backup taken {}: {} account(s), {} device(s), {} file(s).",
                pocketcloud_proto::human_ago(restored.created_at, pocketcloud_proto::now_secs()),
                restored.accounts,
                restored.devices,
                restored.files
            );
            println!("  Database: {}   Key: {}", args.db, key_path.display());
            println!("Start the coordinator as usual. Devices reconnect by themselves if this machine");
            println!("can be reached at the same address (with the public relays, from anywhere).");
            println!("Files added after the backup was taken aren't in it: their devices set them");
            println!("aside in their `orphaned` folder for 7 days. Copy them out and upload them again.");
            return Ok(());
        }
        Some(Command::Backup { out }) => {
            let pool = open_db(&args.db).await?;
            if !key_path.exists() {
                anyhow::bail!(
                    "there's no key at {}: is this the coordinator's database?",
                    key_path.display()
                );
            }
            let key = std::fs::read_to_string(&key_path)?;
            let tmp = out.with_extension("pcbackup.tmp");
            let info = pocketcloud_coordinator::backup::snapshot(&pool, &key, &tmp).await?;
            std::fs::rename(&tmp, out).with_context(|| format!("writing {}", out.display()))?;
            pool.close().await;
            println!(
                "Wrote a backup of {} ({}) to {}. It holds the coordinator's key: keep it private.",
                args.db,
                pocketcloud_proto::human_bytes(info.size),
                out.display()
            );
            return Ok(());
        }
        None => {}
    }
    let pool = open_db(&args.db).await?;
    let key = load_or_create_key(&key_path)?;
    let key_text = std::fs::read_to_string(&key_path)?;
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
    let backups = PathBuf::from(format!("{}-backups", args.db));
    let settings = Settings {
        backup_check: Duration::from_secs(args.backup_check_secs.max(1)),
        ..Settings::default()
    };
    let state = AppState::new(pool, settings).with_backups(backups, key_text);
    serve(listeners, state, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}
