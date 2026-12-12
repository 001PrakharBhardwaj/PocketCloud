//! `pocketcloud`: the app every device runs.

use clap::{Parser, Subcommand};
use pocketcloud::commands;
use pocketcloud::config::Home;
use pocketcloud::node::{self, NodeOptions};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "pocketcloud",
    version,
    about = "PocketCloud: turn your own devices into one private cloud"
)]
struct Cli {
    /// Folder holding this device's settings and stored files [default: ~/.pocketcloud]
    #[arg(long, env = "PC_HOME", global = true)]
    home: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a PocketCloud account.
    Signup {
        /// Coordinator URL, e.g. http://192.168.1.10:8080
        #[arg(long)]
        server: String,
        #[arg(long)]
        email: String,
        /// Prompted for if not given.
        #[arg(long, env = "PC_PASSWORD", hide_env_values = true)]
        password: Option<String>,
    },
    /// Sign in to an existing account on this device.
    Login {
        #[arg(long)]
        server: String,
        #[arg(long)]
        email: String,
        #[arg(long, env = "PC_PASSWORD", hide_env_values = true)]
        password: Option<String>,
    },
    /// Add this device to your cloud.
    Register {
        /// A name you'll recognise, like "laptop" or "android".
        #[arg(long)]
        name: String,
        #[arg(long, default_value = std::env::consts::OS)]
        platform: String,
        /// How much of this device's storage to lend to the cloud (e.g. 50GB). Use 0 for browse-only.
        #[arg(long, default_value = "10GB")]
        quota: String,
        /// Local address for the storage node.
        #[arg(long, default_value = "0.0.0.0:7070")]
        listen: String,
        /// URL other devices use to reach this one [default: http://<LAN IP>:<port>].
        /// With Tailscale, use the device's Tailscale IP.
        #[arg(long)]
        advertise: Option<String>,
    },
    /// Run this device's storage node so it can store and serve files.
    Serve,
    /// Show your devices, whether they are online, and their free space.
    Devices,
    /// List every file in your cloud, wherever it is stored.
    Ls,
    /// Upload a file and choose which device stores it.
    Put {
        path: PathBuf,
        /// Device to store it on: its name, or "this" for this device.
        #[arg(long)]
        to: String,
        /// Name in the library [default: the file's name].
        #[arg(long)]
        name: Option<String>,
    },
    /// Download a file from whichever device holds it.
    Get {
        /// File name or id (an id prefix works too).
        file: String,
        /// Where to save it [default: its name, in the current folder].
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
    /// Delete a file from the cloud (works even if its device is offline).
    Rm { file: String },
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .init();
    let cli = Cli::parse();
    if let Err(e) = run(cli).await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let home = Home::new(cli.home)?;
    match cli.cmd {
        Cmd::Signup {
            server,
            email,
            password,
        } => commands::auth(&home, server, email, password, true).await,
        Cmd::Login {
            server,
            email,
            password,
        } => commands::auth(&home, server, email, password, false).await,
        Cmd::Register {
            name,
            platform,
            quota,
            listen,
            advertise,
        } => commands::register(&home, name, platform, quota, listen, advertise).await,
        Cmd::Serve => node::run(home.clone(), home.load()?, NodeOptions::default()).await,
        Cmd::Devices => commands::devices(&home).await,
        Cmd::Ls => commands::list(&home).await,
        Cmd::Put { path, to, name } => commands::put(&home, path, to, name).await,
        Cmd::Get { file, out } => commands::get(&home, file, out).await,
        Cmd::Rm { file } => commands::remove(&home, file).await,
    }
}
