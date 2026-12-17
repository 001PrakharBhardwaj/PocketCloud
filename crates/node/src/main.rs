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
        /// Your cloud address (pocketcloud://…), as the coordinator shows it.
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
        /// Your cloud address (pocketcloud://…), as the coordinator shows it.
        #[arg(long)]
        server: String,
        #[arg(long)]
        email: String,
        #[arg(long, env = "PC_PASSWORD", hide_env_values = true)]
        password: Option<String>,
    },
    /// Sign out on this device.
    Logout,
    /// List your sign-in sessions, or end one.
    Sessions {
        #[command(subcommand)]
        cmd: Option<SessionsCmd>,
    },
    /// Change your account password (signs out your other sign-ins).
    Passwd {
        /// Prompted for if not given.
        #[arg(long, env = "PC_PASSWORD", hide_env_values = true)]
        current: Option<String>,
        /// Prompted for (twice) if not given.
        #[arg(long, env = "PC_NEW_PASSWORD", hide_env_values = true)]
        new: Option<String>,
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
    },
    /// Show an invitation (a QR code and a link) for adding another device to
    /// your cloud without typing its address or your password.
    Invite,
    /// Join a cloud with an invitation from one of its devices.
    Pair {
        /// The invitation link (pocketcloud://…pair=…), as `pocketcloud invite` shows it.
        link: String,
        /// A name you'll recognise, like "laptop" or "android".
        #[arg(long)]
        name: String,
        #[arg(long, default_value = std::env::consts::OS)]
        platform: String,
        /// How much of this device's storage to lend to the cloud (e.g. 50GB). Use 0 for browse-only.
        #[arg(long, default_value = "10GB")]
        quota: String,
    },
    /// Run this device's storage node so it can store and serve files.
    Serve,
    /// Open PocketCloud in a web browser: serve the web interface here, for
    /// this machine or (with --listen 0.0.0.0:8800) for phones on your network.
    Web {
        /// Where to serve it. Plain HTTP: only use a network you trust.
        #[arg(long, default_value = "127.0.0.1:8800")]
        listen: String,
    },
    /// Show or change how this device connects to your other devices.
    Network {
        /// Relay that connects devices on different networks: "default" (free
        /// public relays), "none" (same network only), or your own relay's URL.
        #[arg(long)]
        relay: Option<String>,
        /// Local address to use, e.g. 0.0.0.0:7071 for a fixed port, or "any".
        #[arg(long)]
        bind: Option<String>,
    },
    /// List the backups of the coordinator's database this device keeps, and
    /// how to restore one.
    Backups,
    /// Show your devices, whether they are online, and their free space.
    Devices,
    /// Check the health of your cloud: devices, files, and anything that needs attention.
    Status,
    /// Manage a device: rename it, change its storage, or remove it from your cloud.
    Device {
        #[command(subcommand)]
        cmd: DeviceCmd,
    },
    /// List a folder of your cloud (the top level by default), wherever its files are stored.
    Ls {
        /// Folder or file to show.
        path: Option<String>,
        /// List every file below the folder, with paths.
        #[arg(short, long)]
        recursive: bool,
    },
    /// Create a folder (and any missing folders above it).
    Mkdir { path: String },
    /// Move or rename a file or folder in your library. No data moves between devices.
    Mv {
        /// File or folder to move.
        from: String,
        /// An existing folder to move it into, or a new path (to rename it).
        to: String,
    },
    /// Upload a file and choose which device stores it.
    Put {
        path: PathBuf,
        /// Device to store it on: its name, or "this" for this device.
        #[arg(long)]
        to: String,
        /// Library folder to put it in [default: the top level].
        #[arg(long)]
        into: Option<String>,
        /// Name in the library [default: the file's name].
        #[arg(long)]
        name: Option<String>,
    },
    /// Download a file from whichever device holds it.
    Get {
        /// File path, name or id (an id prefix works too).
        file: String,
        /// Where to save it [default: its name, in the current folder].
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
    /// Move a file, or every file in a folder, to another device.
    /// Its place in the library stays the same. Both devices must be online.
    Relocate {
        /// File or folder to move.
        path: String,
        /// Device to move it to: its name, or "this" for this device.
        #[arg(long)]
        to: String,
        /// Start the move and return without waiting for it to finish.
        #[arg(long)]
        no_wait: bool,
    },
    /// Delete a file from the cloud (works even if its device is offline).
    Rm {
        /// File (or, with -r, folder) to delete.
        path: String,
        /// Delete a folder and everything in it.
        #[arg(short, long)]
        recursive: bool,
    },
}

#[derive(Subcommand)]
enum SessionsCmd {
    /// End a sign-in session, e.g. on a computer you no longer use.
    Revoke {
        /// Its id from `pocketcloud sessions` (the first few characters are enough).
        id: String,
    },
}

#[derive(Subcommand)]
enum DeviceCmd {
    /// Give a device a new name.
    Rename {
        /// Current name ("this" for this device).
        name: String,
        new_name: String,
    },
    /// Change how much storage a device lends to the cloud (e.g. 100GB).
    Quota { name: String, size: String },
    /// Remove a device from your cloud and revoke its access.
    Remove {
        name: String,
        /// The device is lost, stolen or broken: remove it even though it holds
        /// files, and mark those files lost.
        #[arg(long, conflicts_with = "move_files_to")]
        lost: bool,
        /// Move the device's files to this device first, then remove it.
        #[arg(long, value_name = "DEVICE")]
        move_files_to: Option<String>,
    },
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| pocketcloud_net::DEFAULT_LOG_FILTER.into()),
        )
        .with_target(false)
        .init();
    let cli = Cli::parse();
    let result = run(cli).await;
    // Close connections to the coordinator properly before exiting.
    pocketcloud::api::finish().await;
    if let Err(e) = result {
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
        Cmd::Logout => commands::logout(&home).await,
        Cmd::Sessions { cmd: None } => commands::sessions(&home).await,
        Cmd::Sessions {
            cmd: Some(SessionsCmd::Revoke { id }),
        } => commands::revoke_session(&home, id).await,
        Cmd::Passwd { current, new } => commands::change_password(&home, current, new).await,
        Cmd::Register {
            name,
            platform,
            quota,
        } => commands::register(&home, name, platform, quota).await,
        Cmd::Invite => commands::invite(&home).await,
        Cmd::Pair {
            link,
            name,
            platform,
            quota,
        } => commands::pair(&home, link, name, platform, quota).await,
        Cmd::Serve => node::run(home.clone(), home.load()?, NodeOptions::default()).await,
        Cmd::Web { listen } => commands::web(&home, listen).await,
        Cmd::Network { relay, bind } => commands::network(&home, relay, bind),
        Cmd::Backups => commands::backups(&home),
        Cmd::Devices => commands::devices(&home).await,
        Cmd::Status => commands::status(&home).await,
        Cmd::Device { cmd } => match cmd {
            DeviceCmd::Rename { name, new_name } => commands::device_rename(&home, name, new_name).await,
            DeviceCmd::Quota { name, size } => commands::device_quota(&home, name, size).await,
            DeviceCmd::Remove {
                name,
                lost,
                move_files_to,
            } => commands::device_remove(&home, name, lost, move_files_to).await,
        },
        Cmd::Ls { path, recursive } => commands::list(&home, path, recursive).await,
        Cmd::Mkdir { path } => commands::mkdir(&home, path).await,
        Cmd::Mv { from, to } => commands::mv(&home, from, to).await,
        Cmd::Put { path, to, into, name } => commands::put(&home, path, to, into, name).await,
        Cmd::Get { file, out } => commands::get(&home, file, out).await,
        Cmd::Relocate { path, to, no_wait } => commands::relocate(&home, path, to, !no_wait).await,
        Cmd::Rm { path, recursive } => commands::remove(&home, path, recursive).await,
    }
}
