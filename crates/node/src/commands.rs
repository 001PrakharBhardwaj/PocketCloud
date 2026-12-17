//! The user-facing commands. Each returns an error with a readable message.

use crate::api::{self, Coordinator};
use crate::config::{Config, DeviceConfig, Home};
use crate::copies;
use crate::transport::{self, Grant, ReadPass, TransferError};
use anyhow::{bail, Context};
use pocketcloud_proto::*;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;

/// Coordinator client acting as the signed-in user.
pub fn user_client(config: &Config) -> anyhow::Result<Coordinator> {
    let token = config
        .user_token
        .clone()
        .or_else(|| config.device.as_ref().map(|d| d.token.clone()))
        .context("not signed in (run `pocketcloud login`)")?;
    Ok(Coordinator::new(&config.server, Some(token)))
}

pub async fn auth(
    home: &Home,
    server: String,
    email: String,
    password: Option<String>,
    signup: bool,
) -> anyhow::Result<()> {
    let password = match password {
        Some(p) => p,
        None if signup => new_password_prompt("Choose a password: ")?,
        None => rpassword::prompt_password("Password: ")?,
    };
    if signup {
        validate_password(&password).map_err(anyhow::Error::msg)?;
    }
    let api = Coordinator::new(&server, None);
    let path = if signup { "/api/signup" } else { "/api/login" };
    let resp: TokenResponse = api
        .post(
            path,
            &AuthRequest {
                email: email.clone(),
                password,
            },
        )
        .await?;

    let mut config = home.load().unwrap_or_default();
    // Replacing an earlier sign-in here: end it rather than leave it active.
    if let Some(old) = config.user_token.take() {
        if !config.server.is_empty() {
            let _: anyhow::Result<OkResponse> = Coordinator::new(&config.server, Some(old))
                .post_empty("/api/logout")
                .await;
        }
    }
    if !config.server.is_empty() && config.server != server {
        // A different cloud: the old device registration doesn't apply.
        config.device = None;
    }
    config.server = server;
    config.user_token = Some(resp.token);
    home.save(&config)?;
    println!(
        "{} as {email}.",
        if signup {
            "Account created, signed in"
        } else {
            "Signed in"
        }
    );
    if config.device.is_none() {
        println!("Next: add this device with `pocketcloud register --name <name> --quota <size>`.");
    }
    Ok(())
}

/// Ask for a new password twice and check it.
fn new_password_prompt(prompt: &str) -> anyhow::Result<String> {
    let password = rpassword::prompt_password(prompt)?;
    validate_password(&password).map_err(anyhow::Error::msg)?;
    if rpassword::prompt_password("Type it again: ")? != password {
        bail!("the passwords don't match");
    }
    Ok(password)
}

/// Sign out on this device: end the sign-in session and forget its token.
pub async fn logout(home: &Home) -> anyhow::Result<()> {
    let mut config = home.load()?;
    let Some(token) = config.user_token.take() else {
        if let Some(device) = &config.device {
            bail!(
                "there's no sign-in to end here: this device ('{}') is a member of your cloud with its own key. \
                 To take it out of your cloud, run `pocketcloud device remove this`",
                device.name
            );
        }
        bail!("you're not signed in here");
    };
    let result: anyhow::Result<OkResponse> = Coordinator::new(&config.server, Some(token))
        .post_empty("/api/logout")
        .await;
    home.save(&config)?;
    match result {
        Ok(_) => println!("Signed out."),
        // Already ended (revoked, expired, or the password changed): nothing left to do.
        Err(e) if api::failure_status(&e) == Some(401) => println!("Signed out."),
        Err(e) => println!(
            "Signed out on this device, but the server couldn't be told ({e:#}). \
             That sign-in stops working by itself after 30 days without use, \
             or end it now from another device with `pocketcloud sessions revoke`."
        ),
    }
    Ok(())
}

/// List the account's sign-in sessions.
pub async fn sessions(home: &Home) -> anyhow::Result<()> {
    let config = home.load()?;
    let list: Vec<SessionInfo> = user_client(&config)?.get("/api/sessions").await?;
    let now = now_secs();
    if list.is_empty() {
        println!("No sign-in sessions are active.");
    } else {
        let rows: Vec<Vec<String>> = list
            .iter()
            .map(|s| {
                vec![
                    if s.current {
                        format!("{} (this one)", s.id)
                    } else {
                        s.id.clone()
                    },
                    s.client.clone(),
                    human_ago(s.created_at, now),
                    human_ago(s.last_used_at, now),
                ]
            })
            .collect();
        print_table(&["SESSION", "APP", "SIGNED IN", "LAST USED"], &rows);
    }
    println!("Devices in your cloud connect with their own keys; see `pocketcloud devices`.");
    Ok(())
}

/// End a sign-in session (by id, or a unique prefix of it).
pub async fn revoke_session(home: &Home, id: String) -> anyhow::Result<()> {
    let config = home.load()?;
    let api = user_client(&config)?;
    let list: Vec<SessionInfo> = api.get("/api/sessions").await?;
    let matches: Vec<&SessionInfo> = list
        .iter()
        .filter(|s| !id.is_empty() && s.id.starts_with(&id))
        .collect();
    let session = match matches.as_slice() {
        [one] => *one,
        [] => bail!("no sign-in session '{id}' (see `pocketcloud sessions`)"),
        _ => bail!("'{id}' matches several sessions; type more of its id"),
    };
    let _: OkResponse = api.delete(&format!("/api/sessions/{}", session.id)).await?;
    if session.current {
        let mut config = config.clone();
        config.user_token = None;
        home.save(&config)?;
        println!("Ended this sign-in; you're signed out here.");
    } else {
        println!("Ended sign-in session {} ({}).", session.id, session.client);
    }
    Ok(())
}

/// Change the account password. Other sign-ins are signed out; devices stay connected.
pub async fn change_password(
    home: &Home,
    current: Option<String>,
    new: Option<String>,
) -> anyhow::Result<()> {
    let config = home.load()?;
    let api = user_client(&config)?;
    let current = match current {
        Some(p) => p,
        None => rpassword::prompt_password("Current password: ")?,
    };
    let new = match new {
        Some(p) => p,
        None => new_password_prompt("New password: ")?,
    };
    validate_password(&new).map_err(anyhow::Error::msg)?;
    if new == current {
        bail!("the new password is the same as the current one");
    }
    let resp: ChangePasswordResponse = api
        .post(
            "/api/account/password",
            &ChangePasswordRequest {
                current_password: current,
                new_password: new,
            },
        )
        .await?;
    println!("Password changed.");
    if resp.signed_out_sessions > 0 {
        println!(
            "Signed out {} elsewhere. Your devices stay connected.",
            plural(resp.signed_out_sessions as usize, "other sign-in")
        );
    }
    Ok(())
}

/// An invitation for a new device: a link (shown as a QR code too).
#[derive(Debug, Clone)]
pub struct Invitation {
    pub link: String,
    pub expires_in: u64,
}

/// Ask the coordinator for an invitation, as `api` (a signed-in browser or
/// device) of the cloud at `server`.
pub async fn make_invitation(api: &Coordinator, server: &str) -> anyhow::Result<Invitation> {
    if !pocketcloud_net::is_cloud_address(server) {
        bail!(
            "invitations need your cloud address (pocketcloud://…), but this device reaches the \
             coordinator at {server}. Sign in with the cloud address the coordinator shows"
        );
    }
    let addr = pocketcloud_net::parse_cloud_address(server)?;
    let code: PairingCode = api.post_empty("/api/pairings").await?;
    Ok(Invitation {
        link: pocketcloud_net::format_pairing_link(&addr, &code.code),
        expires_in: code.expires_in,
    })
}

/// Show an invitation for a new device to join this cloud.
pub async fn invite(home: &Home) -> anyhow::Result<()> {
    let config = home.load()?;
    let invitation = make_invitation(&user_client(&config)?, &config.server).await?;
    println!("{}", crate::qr::terminal(&invitation.link)?);
    println!("To add a device to your cloud, scan this code with it, or run this on it:\n");
    println!(
        "  pocketcloud pair '{}' --name <a name for it>\n",
        invitation.link
    );
    println!(
        "It works once, for the next {}. Anyone who has it can add a device to your cloud \
         until then, so only show it to your own devices.",
        human_duration(invitation.expires_in as i64)
    );
    Ok(())
}

/// Join a cloud with an invitation from one of its devices.
pub async fn pair(
    home: &Home,
    link: String,
    name: String,
    platform: String,
    quota: String,
) -> anyhow::Result<()> {
    // A first start on this device has no settings yet; damaged ones aren't replaced.
    let mut config = match home.config_path().exists() {
        true => home.load()?,
        false => Config::default(),
    };
    if let Some(d) = &config.device {
        bail!(
            "this device has already joined a cloud, as '{}'. To join another, remove it from \
             that one first (`pocketcloud device remove this`)",
            d.name
        );
    }
    let (addr, code) = pocketcloud_net::parse_pairing_link(&link)?;
    let server = pocketcloud_net::format_cloud_address(&addr);
    validate_device_name(&name).map_err(anyhow::Error::msg)?;
    let quota_bytes = parse_quota(&quota)?;
    let node_key = transport::new_node_key();
    let node_id = transport::node_id_of(&transport::parse_key(&node_key)?);
    let resp: RegisterDeviceResponse = Coordinator::new(&server, None)
        .post(
            "/api/pairings/redeem",
            &PairRequest {
                code,
                name: name.clone(),
                platform,
                quota_bytes,
                node_id,
            },
        )
        .await?;
    if config.server != server {
        // A sign-in for some other cloud is no use here.
        config.user_token = None;
    }
    config.server = server;
    config.device = Some(DeviceConfig {
        id: resp.device_id,
        token: resp.device_token,
        name: name.clone(),
        node_key: Some(node_key),
    });
    joined(home, &mut config, &name, quota_bytes)
}

/// Save a device that just joined, and tell the user.
fn joined(home: &Home, config: &mut Config, name: &str, quota_bytes: u64) -> anyhow::Result<()> {
    home.save(config)?;
    // Files left from an earlier registration don't belong to this one: set them aside.
    if let Some(dir) = home.quarantine_blobs()? {
        println!(
            "Files left from an earlier registration were moved to {}.",
            dir.display()
        );
    }
    home.ensure_dirs()?;
    println!(
        "'{name}' joined your cloud, lending {} of storage.",
        human_bytes(quota_bytes)
    );
    println!("Start it with `pocketcloud serve`.");
    Ok(())
}

pub async fn register(home: &Home, name: String, platform: String, quota: String) -> anyhow::Result<()> {
    let mut config = home.load()?;
    if let Some(d) = &config.device {
        bail!("this device is already registered as '{}'", d.name);
    }
    validate_device_name(&name).map_err(anyhow::Error::msg)?;
    let quota_bytes = parse_quota(&quota)?;
    // The device's permanent network identity.
    let node_key = transport::new_node_key();
    let node_id = transport::node_id_of(&transport::parse_key(&node_key)?);
    let api = user_client(&config)?;
    let resp: RegisterDeviceResponse = api
        .post(
            "/api/devices",
            &RegisterDeviceRequest {
                name: name.clone(),
                platform,
                quota_bytes,
                node_id,
            },
        )
        .await?;
    config.device = Some(DeviceConfig {
        id: resp.device_id,
        token: resp.device_token,
        name: name.clone(),
        node_key: Some(node_key),
    });
    // The device now signs in with its own token; the coordinator retired the session.
    config.user_token = None;
    joined(home, &mut config, &name, quota_bytes)
}

pub fn parse_quota(quota: &str) -> anyhow::Result<u64> {
    parse_size(quota).with_context(|| format!("can't read size '{quota}' (try 50GB or 500MB)"))
}

/// A device by name (any letter case), or "this"/"self" for the device in use.
pub fn find_device<'a>(
    config: &Config,
    devices: &'a [DeviceInfo],
    name: &str,
) -> anyhow::Result<&'a DeviceInfo> {
    let found = if name.eq_ignore_ascii_case("this") || name.eq_ignore_ascii_case("self") {
        let me = config
            .device
            .as_ref()
            .context("this device isn't registered in your cloud")?;
        devices.iter().find(|d| d.id == me.id)
    } else {
        devices
            .iter()
            .find(|d| d.name == name)
            .or_else(|| devices.iter().find(|d| d.name.eq_ignore_ascii_case(name)))
    };
    match found {
        Some(d) => Ok(d),
        None => {
            let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
            bail!("no device named '{name}'. Your devices: {}", names.join(", "))
        }
    }
}

pub fn print_table(headers: &[&str], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let line = |cells: Vec<String>| {
        let parts: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{c:<w$}", w = widths[i]))
            .collect();
        println!("{}", parts.join("  ").trim_end());
    };
    line(headers.iter().map(|h| h.to_string()).collect());
    for row in rows {
        line(row.clone());
    }
}

pub async fn devices(home: &Home) -> anyhow::Result<()> {
    let config = home.load()?;
    let devices: Vec<DeviceInfo> = user_client(&config)?.get("/api/devices").await?;
    if devices.is_empty() {
        println!("No devices yet. Add this one with `pocketcloud register`.");
        return Ok(());
    }
    let me = config.device.as_ref().map(|d| d.id.as_str());
    let now = now_secs();
    let rows: Vec<Vec<String>> = devices
        .iter()
        .map(|d| {
            let name = if Some(d.id.as_str()) == me {
                format!("{} (this device)", d.name)
            } else {
                d.name.clone()
            };
            let status = if d.online {
                "online".to_string()
            } else {
                format!("offline, seen {}", human_ago(d.last_seen, now))
            };
            vec![
                name,
                d.platform.clone(),
                status,
                human_bytes(d.free_bytes),
                human_bytes(d.used_bytes),
                human_bytes(d.quota_bytes),
            ]
        })
        .collect();
    print_table(&["DEVICE", "PLATFORM", "STATUS", "FREE", "USED", "QUOTA"], &rows);
    Ok(())
}

/// Load the whole library: every folder and file.
pub async fn library(api: &Coordinator) -> anyhow::Result<Library> {
    api.get("/api/library").await
}

/// Find what the user means: an exact path, then a file id (or a prefix of at
/// least 4 characters), then a file or folder name that is unique in the library.
pub fn find<'a>(lib: &'a Library, query: &str) -> anyhow::Result<Entry<'a>> {
    if let Ok(Some(entry)) = lib.resolve(query) {
        return Ok(entry);
    }
    if let Some(f) = lib.files.iter().find(|f| f.id == query) {
        return Ok(Entry::File(f));
    }
    if query.len() >= 4 && !query.contains('/') {
        let by_id: Vec<&FileInfo> = lib.files.iter().filter(|f| f.id.starts_with(query)).collect();
        if let [one] = by_id.as_slice() {
            return Ok(Entry::File(one));
        }
    }
    if !query.contains('/') {
        let mut matches: Vec<(String, Entry)> = lib
            .files
            .iter()
            .filter(|f| f.name == query)
            .map(|f| (lib.file_path(f), Entry::File(f)))
            .collect();
        matches.extend(
            lib.folders
                .iter()
                .filter(|f| f.name == query)
                .map(|f| (lib.folder_path(&f.id), Entry::Folder(f))),
        );
        match matches.len() {
            0 => {}
            1 => return Ok(matches.remove(0).1),
            _ => {
                let mut paths: Vec<String> = matches.into_iter().map(|(p, _)| p).collect();
                paths.sort();
                bail!(
                    "'{query}' matches several items; use the full path: {}",
                    paths.join(", ")
                );
            }
        }
    }
    bail!("nothing called '{query}' in your cloud")
}

pub fn find_file<'a>(lib: &'a Library, query: &str) -> anyhow::Result<&'a FileInfo> {
    match find(lib, query)? {
        Entry::File(f) => Ok(f),
        Entry::Folder(f) => bail!("'{}' is a folder, not a file", lib.folder_path(&f.id)),
        Entry::Root => bail!("that's the top level of your cloud, not a file"),
    }
}

/// A folder given by its exact path. Returns its id (`""` for the top level).
pub fn find_folder(lib: &Library, path: &str) -> anyhow::Result<String> {
    match lib.resolve(path).map_err(anyhow::Error::msg)? {
        Some(Entry::Root) => Ok(ROOT_FOLDER.to_string()),
        Some(Entry::Folder(f)) => Ok(f.id.clone()),
        Some(Entry::File(_)) => bail!("'{path}' is a file, not a folder"),
        None => bail!("there's no folder '{path}' (create it with `pocketcloud mkdir {path}`)"),
    }
}

/// How a file's state reads in listings.
pub fn status_text(f: &FileInfo) -> String {
    match (f.state, &f.moving_to) {
        (FileState::Pending, _) => "uploading".into(),
        (FileState::Deleting, _) => "deleting".into(),
        (FileState::Available, Some(to)) if f.host_online => format!("available, moving to {to}"),
        (FileState::Available, None) if f.host_online => "available".into(),
        (FileState::Available, _) => "unavailable (device offline)".into(),
        (FileState::Lost, _) => "lost (device removed)".into(),
        (FileState::Missing, _) => "missing from device".into(),
    }
}

/// How a file's state reads in a listing made from this device's copy of the
/// library: whether its device is on can't be checked.
pub fn offline_status_text(f: &FileInfo, this_device: &str) -> String {
    match f.state {
        FileState::Available if f.host_device_id == this_device => "available (on this device)".into(),
        FileState::Available => "not checked".into(),
        _ => status_text(f),
    }
}

/// Whether a listing is live, or made from this device's copy of the library
/// (then holding this device's id).
#[derive(Clone, Copy)]
enum Source<'a> {
    Live,
    Copy(&'a str),
}

fn file_row(name: String, f: &FileInfo, source: Source) -> Vec<String> {
    vec![
        name,
        human_bytes(f.size),
        f.host_device_name.clone(),
        match source {
            Source::Live => status_text(f),
            Source::Copy(this_device) => offline_status_text(f, this_device),
        },
        f.id[..8].to_string(),
    ]
}

/// The coordinator didn't answer at all (as opposed to answering with a refusal).
pub fn unreachable(e: &anyhow::Error) -> bool {
    api::failure_status(e).is_none()
}

/// How long a command that can fall back on this device's copy of the
/// library waits for a coordinator that was unreachable a moment ago.
const QUICK_PATIENCE: Duration = Duration::from_secs(3);

/// The coordinator, for a command that can fall back on this device's copy
/// of the library: if this device's storage node found it unreachable a
/// moment ago, don't wait long for it.
fn client_for_reading(home: &Home, config: &Config) -> anyhow::Result<Coordinator> {
    let api = user_client(config)?;
    Ok(match copies::read_contact(home) {
        Some(contact) if contact.recently_unreachable(now_secs()) => api.with_patience(QUICK_PATIENCE),
        _ => api,
    })
}

/// This device's copy of the library, for when the coordinator can't be
/// reached (`why`). Fails with `why` if there is none.
fn library_copy(
    home: &Home,
    config: &Config,
    why: anyhow::Error,
    listing: bool,
) -> anyhow::Result<(Library, String)> {
    let (kept, this_device) = match (&config.device, copies::read_library(home)) {
        (Some(device), Some(kept)) => (kept, device.id.clone()),
        (Some(_), None) => {
            return Err(why.context(
                "this device has no copy of the library to show meanwhile (it keeps one while \
                 `pocketcloud serve` runs and the coordinator can be reached)",
            ))
        }
        (None, _) => {
            return Err(why.context(
                "this computer isn't one of your cloud's devices, so it keeps no copy of the \
                 library to show meanwhile",
            ))
        }
    };
    let as_of = human_ago(copies::current_as_of(home, kept.kept_at), now_secs());
    if listing {
        println!(
            "Can't reach the coordinator, so this is the copy of your library kept on this \
             device (up to date as of {as_of}). Whether your other devices are on can't be \
             checked from here.\n"
        );
    } else {
        println!(
            "Can't reach the coordinator, so using the copy of your library kept on this device \
             (up to date as of {as_of})."
        );
    }
    Ok((kept.copy.library, this_device))
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// Show a folder's contents (or, with `recursive`, every file below it).
pub async fn list(home: &Home, path: Option<String>, recursive: bool) -> anyhow::Result<()> {
    let config = home.load()?;
    let (lib, this_device) = match library(&client_for_reading(home, &config)?).await {
        Ok(lib) => (lib, None),
        Err(e) if unreachable(&e) => {
            let (lib, this_device) = library_copy(home, &config, e, true)?;
            (lib, Some(this_device))
        }
        Err(e) => return Err(e),
    };
    let source = match &this_device {
        Some(id) => Source::Copy(id),
        None => Source::Live,
    };
    let path = path.unwrap_or_default();
    let folder_id = match find(&lib, &path)? {
        Entry::File(f) => {
            print_table(
                &["NAME", "SIZE", "STORED ON", "STATUS", "ID"],
                &[file_row(lib.file_path(f), f, source)],
            );
            return Ok(());
        }
        Entry::Folder(f) => f.id.clone(),
        Entry::Root => ROOT_FOLDER.to_string(),
    };
    let base = lib.folder_path(&folder_id);
    let headers = ["NAME", "SIZE", "STORED ON", "STATUS", "ID"];

    if recursive {
        let files = lib.files_under(&folder_id);
        if files.is_empty() {
            println!("No files here.");
            return Ok(());
        }
        let rows: Vec<Vec<String>> = files
            .iter()
            .map(|f| {
                let full = lib.file_path(f);
                let rel = full
                    .strip_prefix(&format!("{base}/"))
                    .unwrap_or(&full)
                    .to_string();
                file_row(rel, f, source)
            })
            .collect();
        print_table(&headers, &rows);
        let total: u64 = files.iter().map(|f| f.size).sum();
        println!("\n{}, {}", plural(files.len(), "file"), human_bytes(total));
        return Ok(());
    }

    let folders = lib.subfolders(&folder_id);
    let files = lib.files_in(&folder_id);
    if folders.is_empty() && files.is_empty() {
        if folder_id == ROOT_FOLDER {
            println!("Your cloud is empty. Upload something with `pocketcloud put <file> --to <device>`.");
        } else {
            println!("'{base}' is empty.");
        }
        return Ok(());
    }
    let mut rows: Vec<Vec<String>> = folders
        .iter()
        .map(|f| {
            let inside = lib.files_under(&f.id);
            let size: u64 = inside.iter().map(|f| f.size).sum();
            vec![
                format!("{}/", f.name),
                human_bytes(size),
                String::new(),
                format!("folder, {}", plural(inside.len(), "file")),
                String::new(),
            ]
        })
        .collect();
    rows.extend(files.iter().map(|f| file_row(f.name.clone(), f, source)));
    print_table(&headers, &rows);
    let total: u64 = files.iter().map(|f| f.size).sum();
    println!(
        "\n{}, {} ({})",
        plural(folders.len(), "folder"),
        plural(files.len(), "file"),
        human_bytes(total)
    );
    Ok(())
}

/// Create a folder, and any missing folders above it.
pub async fn mkdir(home: &Home, path: String) -> anyhow::Result<()> {
    let config = home.load()?;
    let api = user_client(&config)?;
    let mut lib = library(&api).await?;
    let parts = split_path(&path).map_err(anyhow::Error::msg)?;
    if parts.is_empty() {
        bail!("give the folder a name, e.g. `pocketcloud mkdir Photos`");
    }
    let mut parent = ROOT_FOLDER.to_string();
    let mut created = false;
    for name in parts {
        if let Some(f) = lib
            .folders
            .iter()
            .find(|f| f.parent_id == parent && f.name == name)
        {
            parent = f.id.clone();
            continue;
        }
        if lib.files.iter().any(|f| f.folder_id == parent && f.name == name) {
            bail!(
                "'{}' is a file, so it can't hold folders",
                join_path(&lib.folder_path(&parent), name)
            );
        }
        let folder: FolderInfo = api
            .post(
                "/api/folders",
                &CreateFolderRequest {
                    parent_id: parent.clone(),
                    name: name.to_string(),
                },
            )
            .await?;
        parent = folder.id.clone();
        lib.folders.push(folder);
        created = true;
    }
    let full = lib.folder_path(&parent);
    if created {
        println!("Created folder '{full}'.");
    } else {
        println!("Folder '{full}' already exists.");
    }
    Ok(())
}

/// Move and/or rename a file or folder inside the library. No bytes move between devices.
pub async fn mv(home: &Home, from: String, to: String) -> anyhow::Result<()> {
    let config = home.load()?;
    let api = user_client(&config)?;
    let lib = library(&api).await?;
    let source = find(&lib, &from)?;
    let (old_path, old_name, old_parent) = match source {
        Entry::Root => bail!("the top level of your cloud can't be moved"),
        Entry::File(f) => (lib.file_path(f), f.name.clone(), f.folder_id.clone()),
        Entry::Folder(f) => (lib.folder_path(&f.id), f.name.clone(), f.parent_id.clone()),
    };

    // Into an existing folder (keeping the name), or to a new path (renaming).
    let (parent, name) = match lib.resolve(&to).map_err(anyhow::Error::msg)? {
        Some(Entry::Root) => (ROOT_FOLDER.to_string(), old_name.clone()),
        Some(Entry::Folder(f)) => (f.id.clone(), old_name.clone()),
        Some(Entry::File(f)) => bail!("there's already a file at '{}'", lib.file_path(f)),
        None if to.ends_with('/') => bail!("there's no folder '{}'", to.trim_end_matches('/')),
        None => {
            let parts = split_path(&to).map_err(anyhow::Error::msg)?;
            let (name, parents) = parts.split_last().context("give a destination")?;
            (find_folder(&lib, &parents.join("/"))?, name.to_string())
        }
    };
    if parent == old_parent && name == old_name {
        println!("'{old_path}' is already there.");
        return Ok(());
    }
    let new_path = join_path(&lib.folder_path(&parent), &name);
    let changed_name = (name != old_name).then(|| name.clone());
    let changed_parent = (parent != old_parent).then(|| parent.clone());
    match source {
        Entry::File(f) => {
            let req = UpdateFileRequest {
                name: changed_name,
                folder_id: changed_parent,
            };
            let _: FileInfo = api.patch(&format!("/api/files/{}", f.id), &req).await?;
        }
        Entry::Folder(f) => {
            let req = UpdateFolderRequest {
                name: changed_name,
                parent_id: changed_parent,
            };
            let _: FolderInfo = api.patch(&format!("/api/folders/{}", f.id), &req).await?;
        }
        Entry::Root => unreachable!(),
    }
    println!("Moved '{old_path}' to '{new_path}'.");
    Ok(())
}

pub async fn hash_file(path: &Path) -> anyhow::Result<(u64, String)> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hasher.finalize().to_hex().to_string()))
}

pub fn rate(bytes: u64, started: Instant) -> String {
    let secs = started.elapsed().as_secs_f64().max(0.001);
    format!("{}/s", human_bytes((bytes as f64 / secs) as u64))
}

/// Upload a file to the device the user picked, into a folder of the library.
/// Upload a file to the chosen device. If the connection drops, it tries again,
/// continuing from what the device already has; after the last attempt, running
/// the same command again continues too.
pub async fn put(
    home: &Home,
    path: PathBuf,
    to: String,
    into: Option<String>,
    name: Option<String>,
) -> anyhow::Result<()> {
    let config = home.load()?;
    let api = user_client(&config)?;
    let meta = tokio::fs::metadata(&path)
        .await
        .with_context(|| format!("can't open {}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a file", path.display());
    }
    let name = match name {
        Some(n) => n,
        None => path
            .file_name()
            .and_then(|n| n.to_str())
            .context("file name is not valid text; pass --name")?
            .to_string(),
    };

    validate_name(&name).map_err(|e| anyhow::anyhow!("{e} (choose another with --name)"))?;
    let lib = library(&api).await?;
    let folder_id = match &into {
        Some(folder) => find_folder(&lib, folder)?,
        None => ROOT_FOLDER.to_string(),
    };
    let lib_path = join_path(&lib.folder_path(&folder_id), &name);

    let devices: Vec<DeviceInfo> = api.get("/api/devices").await?;
    let target = find_device(&config, &devices, &to)?;

    let (size, hash) = hash_file(&path).await?;
    let endpoint = transport::client_endpoint(&config.network).await?;
    let request = CreateUploadRequest {
        name,
        size,
        blake3: hash,
        target_device_id: target.id.clone(),
        folder_id,
        client_node_id: endpoint.id().to_string(),
    };
    let result = upload_with_retries(&api, &endpoint, &path, &lib_path, &request).await;
    endpoint.close().await;
    result
}

/// Attempts per transfer before giving up (each one continues where the last stopped).
const TRANSFER_ATTEMPTS: u32 = 5;

/// The wait after failed attempt `attempt` (1, 2, ...): 2, 4, 8, 16 seconds.
/// Long enough in total for a device to notice that a broken connection is gone.
fn retry_delay(attempt: u32) -> Duration {
    Duration::from_secs(1 << attempt.min(4))
}

async fn upload_with_retries(
    api: &Coordinator,
    endpoint: &iroh::Endpoint,
    path: &Path,
    lib_path: &str,
    request: &CreateUploadRequest,
) -> anyhow::Result<()> {
    let started = Instant::now();
    let mut earlier: Option<(String, String)> = None; // file id, device name
    let mut attempt = 0;
    loop {
        attempt += 1;
        // The previous attempt may have finished even though its confirmation was lost.
        if let Some((id, device)) = &earlier {
            if is_available(api, id).await {
                println!("Stored '{lib_path}' on '{device}' and verified. id {}", &id[..8]);
                return Ok(());
            }
        }
        // Asking again continues the same unfinished upload, with a fresh ticket
        // and the device's current address.
        let ticket: TransferTicket = api.post("/api/uploads", request).await?;
        if earlier.is_none() {
            println!(
                "Uploading {lib_path} ({}) to '{}'...",
                human_bytes(request.size),
                ticket.device_name
            );
        }
        earlier = Some((ticket.file_id.clone(), ticket.device_name.clone()));
        let e = match transport::upload(endpoint, &ticket, path, request.size).await {
            Ok(resumed) => {
                println!(
                    "Stored '{lib_path}' on '{}' and verified ({}{}). id {}",
                    ticket.device_name,
                    rate(request.size - resumed.min(request.size), started),
                    continued_from(resumed),
                    &ticket.file_id[..8]
                );
                return Ok(());
            }
            Err(e) => e,
        };
        // A 409 "already being received" right after an interruption: the device
        // hasn't yet noticed that the broken connection is gone.
        let busy = matches!(&e, TransferError::Refused { status: 409, message }
            if message.contains("already being received"));
        if !(e.is_retryable() || busy) {
            bail!("couldn't upload to '{}': {e}", ticket.device_name);
        }
        if attempt == TRANSFER_ATTEMPTS {
            bail!(
                "couldn't upload to '{}': {e}. Run the same command again to continue where it stopped",
                ticket.device_name
            );
        }
        let wait = retry_delay(attempt);
        println!("Connection lost ({e}); trying again in {}s...", wait.as_secs());
        tokio::time::sleep(wait).await;
    }
}

/// ", continued from 4.0 MB" after a resumed transfer, otherwise nothing.
fn continued_from(resumed: u64) -> String {
    if resumed > 0 {
        format!(", continued from {}", human_bytes(resumed))
    } else {
        String::new()
    }
}

/// Whether the library has this file, complete.
async fn is_available(api: &Coordinator, file_id: &str) -> bool {
    match library(api).await {
        Ok(lib) => lib
            .files
            .iter()
            .any(|f| f.id == file_id && f.state == FileState::Available),
        Err(_) => false,
    }
}

/// Where a download is assembled before it is verified and put in place. Named
/// after the file, so running the same download again continues it.
pub fn partial_download_path(out: &Path, file: &FileInfo) -> PathBuf {
    out.with_file_name(format!(".{}.{}.pocketcloud-part", file.name, &file.id[..8]))
}

/// Download a file. If the connection drops, it tries again, continuing from
/// what has arrived; after the last attempt, running the same command again
/// continues too.
pub async fn get(home: &Home, query: String, out: Option<PathBuf>) -> anyhow::Result<()> {
    let config = home.load()?;
    let api = client_for_reading(home, &config)?;
    let lib = match library(&api).await {
        Ok(lib) => lib,
        Err(e) if unreachable(&e) => return get_from_copy(home, &config, &query, out, e).await,
        Err(e) => return Err(e),
    };
    let file = find_file(&lib, &query)?;
    check_downloadable(&lib, file)?;
    if !file.host_online {
        bail!(
            "'{}' is unavailable: it is stored on '{}', which is offline (last seen {}). It will be available again when that device reconnects.",
            file.name,
            file.host_device_name,
            human_ago(file.host_last_seen, now_secs())
        );
    }
    let out = output_path(out, file);
    // Written to a side file, checked against the hash, and only then put in place.
    let part = partial_download_path(&out, file);
    let endpoint = transport::client_endpoint(&config.network).await?;
    let started = Instant::now();
    let result = download_with_retries(Via::Coordinator(&api), &endpoint, file, &part).await;
    endpoint.close().await;
    let resumed = result?;
    tokio::fs::rename(&part, &out).await?;
    println!(
        "Saved {} (original, verified, {}{}).",
        out.display(),
        rate(file.size - resumed.min(file.size), started),
        continued_from(resumed)
    );
    Ok(())
}

/// Where to save `file`: `out` (or into it, if it's a folder), else its name here.
fn output_path(out: Option<PathBuf>, file: &FileInfo) -> PathBuf {
    let out = out.unwrap_or_else(|| PathBuf::from(&file.name));
    if out.is_dir() {
        out.join(&file.name)
    } else {
        out
    }
}

/// Refuse files that can't be downloaded whatever their device's state.
fn check_downloadable(lib: &Library, file: &FileInfo) -> anyhow::Result<()> {
    match file.state {
        FileState::Pending => bail!("'{}' is still uploading", lib.file_path(file)),
        FileState::Lost => bail!(
            "'{}' was stored on '{}', which was removed from your cloud as lost, so it can't be downloaded",
            lib.file_path(file),
            file.host_device_name
        ),
        FileState::Missing => bail!(
            "'{}' is missing from '{}': the device no longer has it. If its storage was disconnected or restored from a backup, put the file back and it will be found again",
            lib.file_path(file),
            file.host_device_name
        ),
        FileState::Available | FileState::Deleting => {}
    }
    Ok(())
}

/// [`get`] while the coordinator can't be reached (`why`): find the file in
/// this device's copy of the library, then read it from this device's own
/// storage, or from the device that stores it with a pass from this device.
async fn get_from_copy(
    home: &Home,
    config: &Config,
    query: &str,
    out: Option<PathBuf>,
    why: anyhow::Error,
) -> anyhow::Result<()> {
    let (lib, this_device) = library_copy(home, config, why, false)?;
    let device = config.device.as_ref().expect("checked by library_copy");
    let file = find_file(&lib, query)?;
    check_downloadable(&lib, file)?;
    let out = output_path(out, file);
    let part = partial_download_path(&out, file);
    let started = Instant::now();
    if file.host_device_id == this_device {
        copy_stored(&home.blobs().join(&file.id), &part, file).await?;
        tokio::fs::rename(&part, &out).await?;
        println!(
            "Saved {} (original, verified, from this device's own storage).",
            out.display()
        );
        return Ok(());
    }
    let peers = copies::read_peers(home).context("this device has no list of your devices yet")?;
    let host = peers
        .copy
        .devices
        .iter()
        .find(|d| d.id == file.host_device_id && d.node_id.is_some())
        .with_context(|| {
            format!(
                "'{}' is stored on '{}', which this device doesn't know how to reach",
                file.name, file.host_device_name
            )
        })?;
    let key = transport::device_key(device)?;
    let endpoint = transport::client_endpoint(&config.network).await?;
    // Whether the device is on can't be asked: find out by trying, once,
    // rather than retrying a device that's off for minutes.
    let node_id = host.node_id.as_deref().unwrap_or_default();
    let reached = tokio::time::timeout(
        DEVICE_PATIENCE,
        transport::connect(&endpoint, node_id, &host.node_addr),
    )
    .await
    .unwrap_or_else(|_| Err(TransferError::Interrupted("it didn't answer".into())));
    match reached {
        Ok(conn) => conn.close(0u32.into(), b"done"),
        Err(e) => {
            endpoint.close().await;
            let why = match e {
                TransferError::Interrupted(why) => why,
                other => other.to_string(),
            };
            bail!(
                "'{}' is stored on '{}', which can't be reached right now ({why}). It may be off or \
             asleep; try again once it's on",
                file.name,
                host.name
            );
        }
    }
    let pass = ReadPass::issue(&key, endpoint.id(), now_secs());
    let result = download_with_retries(Via::Pass(host, pass), &endpoint, file, &part).await;
    endpoint.close().await;
    let resumed = result?;
    tokio::fs::rename(&part, &out).await?;
    println!(
        "Saved {} (original, verified, {}{}).",
        out.display(),
        rate(file.size - resumed.min(file.size), started),
        continued_from(resumed)
    );
    Ok(())
}

/// How long to wait for a device whose presence can't be checked first.
const DEVICE_PATIENCE: Duration = Duration::from_secs(10);

/// Copy a file this device stores into `part`, checking it on the way.
async fn copy_stored(stored: &Path, part: &Path, file: &FileInfo) -> anyhow::Result<()> {
    let mut from = match tokio::fs::File::open(stored).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(
            "'{}' should be on this device, but isn't in its storage (it may have just been moved \
             or deleted)",
            file.name
        ),
        Err(e) => return Err(e).with_context(|| format!("reading {}", stored.display())),
    };
    let result = async {
        let mut to = tokio::fs::File::create(part)
            .await
            .with_context(|| format!("can't write {}", part.display()))?;
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut size = 0u64;
        loop {
            let n = from.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            tokio::io::AsyncWriteExt::write_all(&mut to, &buf[..n]).await?;
            size += n as u64;
        }
        tokio::io::AsyncWriteExt::flush(&mut to).await?;
        to.sync_all().await?;
        if size != file.size || hasher.finalize().to_hex().as_str() != file.blake3 {
            bail!(
                "the copy of '{}' stored on this device doesn't match the file: it's damaged",
                file.name
            );
        }
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(part).await;
    }
    result
}

/// How a download gets permission and finds the storing device.
enum Via<'a> {
    /// A ticket from the coordinator (which also says where the device is).
    Coordinator(&'a Coordinator),
    /// This device's pass, at the address in its copy of the devices.
    Pass(&'a PeerDevice, ReadPass),
}

/// Fetch `file` into `part`. Returns how much of it was there from earlier.
async fn download_with_retries(
    via: Via<'_>,
    endpoint: &iroh::Endpoint,
    file: &FileInfo,
    part: &Path,
) -> anyhow::Result<u64> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let (node_id, node_addr, grant, device_name) = match &via {
            Via::Coordinator(api) => {
                let ticket: anyhow::Result<TransferTicket> = api
                    .post(
                        &format!("/api/files/{}/download", file.id),
                        &CreateDownloadRequest {
                            client_node_id: endpoint.id().to_string(),
                        },
                    )
                    .await;
                match ticket {
                    Ok(t) => (t.node_id, t.node_addr, Grant::Ticket(t.ticket), t.device_name),
                    Err(e) => {
                        // The file is gone, so what arrived of it is of no use.
                        if api::failure_status(&e) == Some(404) {
                            let _ = tokio::fs::remove_file(part).await;
                        }
                        return Err(e);
                    }
                }
            }
            Via::Pass(host, pass) => (
                host.node_id.clone().unwrap_or_default(),
                host.node_addr.clone(),
                Grant::Pass(pass.clone()),
                host.name.clone(),
            ),
        };
        if attempt == 1 {
            println!(
                "Downloading {} ({}) from '{}'...",
                file.name,
                human_bytes(file.size),
                device_name
            );
        }
        let had = tokio::fs::metadata(part).await.map(|m| m.len()).unwrap_or(0);
        let fetched = transport::download(
            endpoint,
            &node_id,
            &node_addr,
            &file.id,
            grant,
            part,
            file.size,
            &file.blake3,
        )
        .await;
        let e = match fetched {
            Ok(resumed) => return Ok(resumed),
            Err(e) => e,
        };
        let last = attempt == TRANSFER_ATTEMPTS;
        match &e {
            // What was kept from an earlier attempt was bad (download deleted it):
            // start over.
            TransferError::Corrupt(_) if had > 0 && !last => {
                println!("The part downloaded earlier didn't match the file; starting over...");
            }
            TransferError::Interrupted(_) if !last => {
                let wait = retry_delay(attempt);
                println!("Connection lost ({e}); trying again in {}s...", wait.as_secs());
                tokio::time::sleep(wait).await;
            }
            // Keep what arrived for the next run.
            TransferError::Interrupted(_) => bail!(
                "couldn't download from '{}': {e}. Run the same command again to continue where it stopped",
                device_name
            ),
            TransferError::Refused { .. } | TransferError::Corrupt(_) => {
                let _ = tokio::fs::remove_file(part).await;
                bail!("couldn't download from '{}': {e}", device_name)
            }
        }
    }
}

/// Delete a file, or with `recursive` a folder and everything in it.
pub async fn remove(home: &Home, query: String, recursive: bool) -> anyhow::Result<()> {
    let config = home.load()?;
    let api = user_client(&config)?;
    let lib = library(&api).await?;
    match find(&lib, &query)? {
        Entry::Root => bail!("the top level of your cloud can't be deleted"),
        Entry::Folder(folder) => {
            let path = lib.folder_path(&folder.id);
            if !recursive {
                bail!(
                    "'{path}' is a folder; use `pocketcloud rm -r {path}` to delete it and everything in it"
                );
            }
            let files = lib.files_under(&folder.id);
            let _: OkResponse = api
                .delete(&format!("/api/folders/{}?recursive=true", folder.id))
                .await?;
            let waiting: Vec<&str> = {
                let mut v: Vec<&str> = files
                    .iter()
                    .filter(|f| !f.host_online)
                    .map(|f| f.host_device_name.as_str())
                    .collect();
                v.sort();
                v.dedup();
                v
            };
            println!("Deleted folder '{path}' and {}.", plural(files.len(), "file"));
            if !waiting.is_empty() {
                println!(
                    "Offline devices will remove their copies when they reconnect: {}.",
                    waiting.join(", ")
                );
            }
        }
        Entry::File(file) => {
            let path = lib.file_path(file);
            let _: OkResponse = api.delete(&format!("/api/files/{}", file.id)).await?;
            if file.host_online {
                println!(
                    "Deleted '{path}'. '{}' will remove it within a few seconds.",
                    file.host_device_name
                );
            } else {
                println!(
                    "Deleted '{path}'. '{}' is offline and will remove it when it reconnects.",
                    file.host_device_name
                );
            }
        }
    }
    Ok(())
}

/// Serve the web interface until Ctrl-C.
pub async fn web(home: &Home, listen: String) -> anyhow::Result<()> {
    let config = home.load()?;
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("can't listen on {listen}"))?;
    let gateway = crate::gateway::Gateway::new(home, &config).await?;
    let addr = listener.local_addr()?;
    println!("PocketCloud web is running: open http://{addr} in a browser.");
    if addr.ip().is_unspecified() {
        println!(
            "  From another device on your network, use this machine's address instead of {}.",
            addr.ip()
        );
        println!("  It's plain HTTP: only do this on a network you trust.");
    }
    println!("  Press Ctrl-C to stop.");
    crate::gateway::serve(gateway, listener, crate::node::shutdown_signal()).await
}

/// List the backups of the coordinator kept here.
pub fn backups(home: &Home) -> anyhow::Result<()> {
    let held = crate::node::held_backups(&home.backups());
    if held.is_empty() {
        println!("This device keeps no backups of the coordinator yet.");
        println!(
            "The devices of the cloud's owner (the first account) fetch one while they're running, \
             a few minutes after anything changes."
        );
        return Ok(());
    }
    let now = now_secs();
    println!("Backups of the coordinator kept on this device (newest first):");
    for b in &held {
        println!(
            "  {:>10}  {:>9}  {}",
            human_ago(b.created_at, now),
            human_bytes(b.size),
            b.path.display()
        );
    }
    println!();
    println!("If the coordinator's machine is lost, copy the newest one to the new machine and run:");
    println!("  pocketcloud-coordinator restore <backup file> --db pocketcloud.db");
    println!("Each backup holds the coordinator's key: keep these files private.");
    Ok(())
}

/// Show this device's network settings, changing them first if asked.
///
/// `relay`: "default" (the free public relays), "none" (same network only) or
/// the URL of your own relay. `bind`: a local address like 0.0.0.0:7071, or
/// "any" for any port.
pub fn network(home: &Home, relay: Option<String>, bind: Option<String>) -> anyhow::Result<()> {
    // Without a setup yet, start one; never overwrite a setup that can't be read.
    let mut config = if home.config_path().exists() {
        home.load()?
    } else {
        Config::default()
    };
    let changing = relay.is_some() || bind.is_some();
    if changing {
        let mut settings = config.network.clone();
        if let Some(relay) = relay {
            let relay = relay.trim().to_string();
            settings.relay = (relay != "default" && !relay.is_empty()).then_some(relay);
        }
        if let Some(bind) = bind {
            let bind = bind.trim().to_string();
            settings.bind = (bind != "any" && !bind.is_empty()).then_some(bind);
        }
        transport::check_settings(&settings)?;
        config.network = settings;
        home.save(&config)?;
    }
    let relay = match config.network.relay.as_deref() {
        None => "default (free public relays)".to_string(),
        Some("none" | "off" | "disabled") => "none (devices on the same network only)".to_string(),
        Some(url) => url.to_string(),
    };
    println!("relay:   {relay}");
    println!("address: {}", config.network.bind.as_deref().unwrap_or("any"));
    if changing && config.device.is_some() {
        println!("Restart `pocketcloud serve` on this device for the change to take effect.");
    }
    Ok(())
}

/// A health summary: devices, how many files are reachable, and any problems.
pub async fn status(home: &Home) -> anyhow::Result<()> {
    let config = home.load()?;
    let api = user_client(&config)?;
    let devices: Vec<DeviceInfo> = api.get("/api/devices").await?;
    let lib = library(&api).await?;
    print!("{}", status_report(&devices, &lib, now_secs()));
    Ok(())
}

/// The text `pocketcloud status` prints.
pub fn status_report(devices: &[DeviceInfo], lib: &Library, now: i64) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let online = devices.iter().filter(|d| d.online).count();
    let _ = writeln!(out, "Devices: {online} of {} online", devices.len());
    for d in devices {
        let status = if d.online {
            "online".to_string()
        } else {
            format!("offline, seen {}", human_ago(d.last_seen, now))
        };
        let _ = writeln!(
            out,
            "  {:<20} {:<24} {} used, {} free",
            d.name,
            status,
            human_bytes(d.used_bytes),
            human_bytes(d.free_bytes)
        );
    }

    let files: Vec<&FileInfo> = lib
        .files
        .iter()
        .filter(|f| f.state != FileState::Deleting)
        .collect();
    let total: u64 = files.iter().map(|f| f.size).sum();
    let _ = writeln!(
        out,
        "\nLibrary: {}, {}, {}",
        plural(files.len(), "file"),
        plural(lib.folders.len(), "folder"),
        human_bytes(total)
    );
    let count = |pred: &dyn Fn(&FileInfo) -> bool| files.iter().filter(|f| pred(f)).count();
    let lines = [
        (count(&|f| f.available), "available"),
        (
            count(&|f| f.state == FileState::Available && !f.host_online),
            "unavailable (device offline)",
        ),
        (count(&|f| f.moving_to.is_some()), "moving to another device"),
        (count(&|f| f.state == FileState::Pending), "uploading"),
        (
            count(&|f| f.state == FileState::Missing),
            "missing from their device",
        ),
        (count(&|f| f.state == FileState::Lost), "lost (device removed)"),
    ];
    for (n, what) in lines {
        if n > 0 {
            let _ = writeln!(out, "  {n:>6}  {what}");
        }
    }

    let mut problems: Vec<String> = files
        .iter()
        .filter_map(|f| match f.state {
            FileState::Missing => Some(format!(
                "  {}: missing from '{}'. Put the file back on that device, or delete it with `pocketcloud rm`",
                lib.file_path(f),
                f.host_device_name
            )),
            FileState::Lost => Some(format!(
                "  {}: lost with '{}'. Delete it with `pocketcloud rm`, or keep it listed as a record",
                lib.file_path(f),
                f.host_device_name
            )),
            _ => None,
        })
        .collect();
    problems.sort();
    if problems.is_empty() {
        let _ = writeln!(
            out,
            "\nNo problems found: every file is where your cloud expects it."
        );
    } else {
        let _ = writeln!(out, "\nNeeds attention:");
        for p in problems {
            let _ = writeln!(out, "{p}");
        }
    }
    out
}

/// Rename a device.
pub async fn device_rename(home: &Home, name: String, new_name: String) -> anyhow::Result<()> {
    let config = home.load()?;
    let api = user_client(&config)?;
    validate_device_name(&new_name).map_err(anyhow::Error::msg)?;
    let devices: Vec<DeviceInfo> = api.get("/api/devices").await?;
    let device = find_device(&config, &devices, &name)?;
    let req = UpdateDeviceRequest {
        name: Some(new_name.clone()),
        quota_bytes: None,
    };
    let _: DeviceInfo = api.patch(&format!("/api/devices/{}", device.id), &req).await?;
    if let Some(mut mine) = config.device.clone().filter(|d| d.id == device.id) {
        mine.name = new_name.clone();
        let mut config = config.clone();
        config.device = Some(mine);
        home.save(&config)?;
    }
    println!("Renamed '{}' to '{new_name}'.", device.name);
    Ok(())
}

/// Change how much storage a device lends to the cloud.
pub async fn device_quota(home: &Home, name: String, quota: String) -> anyhow::Result<()> {
    let config = home.load()?;
    let api = user_client(&config)?;
    let quota_bytes = parse_quota(&quota)?;
    let devices: Vec<DeviceInfo> = api.get("/api/devices").await?;
    let device = find_device(&config, &devices, &name)?;
    let req = UpdateDeviceRequest {
        name: None,
        quota_bytes: Some(quota_bytes),
    };
    let updated: DeviceInfo = api.patch(&format!("/api/devices/{}", device.id), &req).await?;
    println!(
        "'{}' now lends {} to the cloud ({} used, {} free).",
        updated.name,
        human_bytes(updated.quota_bytes),
        human_bytes(updated.used_bytes),
        human_bytes(updated.free_bytes)
    );
    if updated.used_bytes > updated.quota_bytes {
        println!("It already stores more than that. Nothing is deleted, but it won't accept new files until it has room.");
    }
    Ok(())
}

/// How often to check on moves while waiting for them.
const MOVE_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// Start moving each file to `target`, then (if `wait`) wait for every move to
/// finish. Returns how many files ended up on `target`, and the failures.
async fn move_files(
    api: &Coordinator,
    lib: &Library,
    files: &[&FileInfo],
    target: &DeviceInfo,
    wait: bool,
) -> anyhow::Result<(usize, Vec<String>)> {
    let mut failures = Vec::new();
    let mut started: Vec<(String, RelocationInfo)> = Vec::new();
    for file in files {
        let path = lib.file_path(file);
        let req = RelocateRequest {
            target_device_id: target.id.clone(),
        };
        match api
            .post::<_, RelocationInfo>(&format!("/api/files/{}/relocate", file.id), &req)
            .await
        {
            Ok(r) => started.push((path, r)),
            Err(e) => failures.push(format!("{path}: {e:#}")),
        }
    }
    if !wait {
        for (path, _) in &started {
            println!("Moving '{path}' to '{}'.", target.name);
        }
        return Ok((0, failures));
    }
    let mut moved = 0;
    let mut waiting = started;
    while !waiting.is_empty() {
        tokio::time::sleep(MOVE_POLL).await;
        let mut still = Vec::new();
        for (path, r) in waiting {
            let now: RelocationInfo = api.get(&format!("/api/relocations/{}", r.id)).await?;
            match now.state {
                RelocationState::Pending => still.push((path, now)),
                RelocationState::Done => {
                    moved += 1;
                    println!("Moved '{path}' ({}) to '{}'.", human_bytes(now.size), target.name);
                }
                RelocationState::Failed => failures.push(format!(
                    "{path}: {}",
                    now.error.unwrap_or_else(|| "the move failed".into())
                )),
            }
        }
        waiting = still;
    }
    Ok((moved, failures))
}

fn print_failures(failures: &[String]) {
    if !failures.is_empty() {
        println!("Not moved (each file is still where it was):");
        for f in failures {
            println!("  {f}");
        }
    }
}

/// Move a file, or every file in a folder, to another device. The library
/// doesn't change; only where the bytes are stored.
pub async fn relocate(home: &Home, query: String, to: String, wait: bool) -> anyhow::Result<()> {
    let config = home.load()?;
    let api = user_client(&config)?;
    let devices: Vec<DeviceInfo> = api.get("/api/devices").await?;
    let target = find_device(&config, &devices, &to)?;
    let lib = library(&api).await?;
    let candidates: Vec<&FileInfo> = match find(&lib, &query)? {
        Entry::File(f) => {
            if f.host_device_id == target.id {
                bail!("'{}' is already on '{}'", lib.file_path(f), target.name);
            }
            vec![f]
        }
        Entry::Root => lib.files.iter().collect(),
        Entry::Folder(folder) => lib.files_under(&folder.id),
    };
    let files: Vec<&FileInfo> = candidates
        .into_iter()
        .filter(|f| f.host_device_id != target.id)
        .collect();
    if files.is_empty() {
        println!("Everything there is already on '{}'.", target.name);
        return Ok(());
    }
    let total: u64 = files.iter().map(|f| f.size).sum();
    if files.len() > 1 && total > target.free_bytes {
        bail!(
            "not enough space on '{}': these {} need {}, but only {} is free for PocketCloud",
            target.name,
            plural(files.len(), "file"),
            human_bytes(total),
            human_bytes(target.free_bytes)
        );
    }
    let (moved, failures) = move_files(&api, &lib, &files, target, wait).await?;
    if files.len() == 1 && !failures.is_empty() {
        bail!("couldn't move {}", failures[0]);
    }
    if wait && files.len() > 1 {
        println!("Moved {} to '{}'.", plural(moved, "file"), target.name);
    }
    print_failures(&failures);
    if !failures.is_empty() {
        bail!("{} could not be moved", plural(failures.len(), "file"));
    }
    if !wait {
        println!("Check progress with `pocketcloud ls`.");
    }
    Ok(())
}

/// Take a device out of the cloud and revoke its access.
pub async fn device_remove(
    home: &Home,
    name: String,
    lost: bool,
    move_files_to: Option<String>,
) -> anyhow::Result<()> {
    let config = home.load()?;
    let api = user_client(&config)?;
    let devices: Vec<DeviceInfo> = api.get("/api/devices").await?;
    let device = find_device(&config, &devices, &name)?;
    if let Some(to) = move_files_to {
        if lost {
            bail!("use either --lost or --move-files-to, not both");
        }
        let target = find_device(&config, &devices, &to)?;
        if target.id == device.id {
            bail!("pick a different device to move '{}'s files to", device.name);
        }
        let lib = library(&api).await?;
        let files: Vec<&FileInfo> = lib
            .files
            .iter()
            .filter(|f| f.host_device_id == device.id)
            .collect();
        let missing = files.iter().filter(|f| f.state == FileState::Missing).count();
        if missing > 0 {
            bail!(
                "{} on '{}' {} missing, so {} be moved. Delete {} with `pocketcloud rm`, or remove the device with --lost",
                plural(missing, "file"),
                device.name,
                if missing == 1 { "is" } else { "are" },
                if missing == 1 { "it can't" } else { "they can't" },
                if missing == 1 { "it" } else { "them" },
            );
        }
        if files.iter().any(|f| f.state == FileState::Pending) {
            bail!(
                "a file is still uploading to '{}'; wait for it to finish and try again",
                device.name
            );
        }
        let files: Vec<&FileInfo> = files
            .into_iter()
            .filter(|f| f.state == FileState::Available)
            .collect();
        if !files.is_empty() {
            let total: u64 = files.iter().map(|f| f.size).sum();
            if total > target.free_bytes {
                bail!(
                    "not enough space on '{}': the {} on '{}' need {}, but only {} is free for PocketCloud",
                    target.name,
                    plural(files.len(), "file"),
                    device.name,
                    human_bytes(total),
                    human_bytes(target.free_bytes)
                );
            }
            println!(
                "Moving {} from '{}' to '{}'...",
                plural(files.len(), "file"),
                device.name,
                target.name
            );
            let (_, failures) = move_files(&api, &lib, &files, target, true).await?;
            if !failures.is_empty() {
                print_failures(&failures);
                bail!(
                    "'{}' was not removed, because some of its files could not be moved",
                    device.name
                );
            }
        }
    }
    let query = if lost { "?lost=true" } else { "" };
    let resp: RemoveDeviceResponse = api.delete(&format!("/api/devices/{}{query}", device.id)).await?;
    println!(
        "Removed '{}' from your cloud. It can no longer connect.",
        device.name
    );
    if resp.lost_files > 0 {
        println!(
            "{} it stored {} now marked lost. Delete them with `pocketcloud rm`, or keep them listed as a record.",
            if resp.lost_files == 1 { "The file" } else { "The files" },
            plural(resp.lost_files as usize, "file")
        );
    }
    // Removing the device we're running on: forget the registration here too.
    if config.device.as_ref().is_some_and(|d| d.id == device.id) {
        let mut config = config.clone();
        config.device = None;
        home.save(&config)?;
        if let Some(dir) = home.quarantine_blobs()? {
            println!(
                "Files this device was storing were moved to {} (nothing was deleted).",
                dir.display()
            );
        }
        println!("To use your cloud from here again, run `pocketcloud login`.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(id: &str, folder: &str, name: &str) -> FileInfo {
        FileInfo {
            id: id.into(),
            name: name.into(),
            size: 1,
            blake3: String::new(),
            state: FileState::Available,
            folder_id: folder.into(),
            host_device_id: "d".into(),
            host_device_name: "dev".into(),
            host_online: true,
            host_last_seen: 0,
            available: true,
            moving_to: None,
            created_at: 0,
        }
    }

    fn lib() -> Library {
        Library {
            folders: vec![
                FolderInfo {
                    id: "p".into(),
                    parent_id: "".into(),
                    name: "Photos".into(),
                    created_at: 0,
                },
                FolderInfo {
                    id: "q".into(),
                    parent_id: "p".into(),
                    name: "b.jpg".into(),
                    created_at: 0,
                },
            ],
            files: vec![
                file("aaaa1111-x", "", "a.jpg"),
                file("bbbb2222-x", "", "b.jpg"),
                file("cccc3333-x", "p", "c.jpg"),
            ],
        }
    }

    #[test]
    fn finds_by_path_id_and_unique_name() {
        let l = lib();
        assert!(matches!(find(&l, "a.jpg").unwrap(), Entry::File(f) if f.id == "aaaa1111-x"));
        assert!(matches!(find(&l, "Photos/c.jpg").unwrap(), Entry::File(f) if f.id == "cccc3333-x"));
        assert!(
            matches!(find(&l, "c.jpg").unwrap(), Entry::File(f) if f.id == "cccc3333-x"),
            "unique name"
        );
        assert!(
            matches!(find(&l, "cccc3").unwrap(), Entry::File(f) if f.id == "cccc3333-x"),
            "id prefix"
        );
        assert!(matches!(find(&l, "/").unwrap(), Entry::Root));
        assert!(matches!(find(&l, "Photos").unwrap(), Entry::Folder(f) if f.id == "p"));
        assert!(find(&l, "zzz.jpg").is_err());
        assert!(find(&l, "aaa").is_err(), "prefix too short");
    }

    #[test]
    fn exact_path_wins_over_ambiguous_name() {
        let l = lib();
        // "b.jpg" is a file at the top level and a folder inside Photos: the exact path wins.
        assert!(matches!(find(&l, "b.jpg").unwrap(), Entry::File(f) if f.id == "bbbb2222-x"));
        assert!(matches!(find(&l, "Photos/b.jpg").unwrap(), Entry::Folder(f) if f.id == "q"));
    }

    #[test]
    fn ambiguous_names_are_refused() {
        let mut l = lib();
        l.files.push(file("dddd4444-x", "p", "a.jpg"));
        // "a.jpg" resolves as an exact top-level path, so it is not ambiguous...
        assert!(matches!(find(&l, "a.jpg").unwrap(), Entry::File(f) if f.id == "aaaa1111-x"));
        // ...but a name that only exists in two subfolders is.
        l.folders.push(FolderInfo {
            id: "r".into(),
            parent_id: "".into(),
            name: "Other".into(),
            created_at: 0,
        });
        l.files.push(file("eeee5555-x", "r", "c.jpg"));
        let msg = format!("{:#}", find(&l, "c.jpg").unwrap_err());
        assert!(
            msg.contains("Other/c.jpg") && msg.contains("Photos/c.jpg"),
            "{msg}"
        );
    }

    #[test]
    fn folders_resolve_by_exact_path_only() {
        let l = lib();
        assert_eq!(find_folder(&l, "").unwrap(), "");
        assert_eq!(find_folder(&l, "Photos").unwrap(), "p");
        assert!(find_folder(&l, "a.jpg").is_err());
        assert!(find_folder(&l, "Nope").is_err());
    }
}
