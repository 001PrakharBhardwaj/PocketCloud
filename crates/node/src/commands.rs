//! The user-facing commands. Each returns an error with a readable message.

use crate::api::{self, Coordinator};
use crate::config::{Config, DeviceConfig, Home};
use anyhow::{bail, Context};
use futures::StreamExt;
use pocketcloud_proto::*;
use std::path::{Path, PathBuf};
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
        None => rpassword::prompt_password("Password: ")?,
    };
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

/// The address of this machine on its local network.
pub fn local_ip() -> Option<std::net::IpAddr> {
    // Connecting a UDP socket sends nothing; it only picks the outgoing interface.
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    socket.local_addr().ok().map(|a| a.ip())
}

pub async fn register(
    home: &Home,
    name: String,
    platform: String,
    quota: String,
    listen: String,
    advertise: Option<String>,
) -> anyhow::Result<()> {
    let mut config = home.load()?;
    if let Some(d) = &config.device {
        bail!("this device is already registered as '{}'", d.name);
    }
    let quota_bytes =
        parse_size(&quota).with_context(|| format!("can't read size '{quota}' (try 50GB or 500MB)"))?;
    let addr: std::net::SocketAddr = listen
        .parse()
        .with_context(|| format!("invalid listen address '{listen}'"))?;
    let endpoint = match advertise {
        Some(a) => a.trim_end_matches('/').to_string(),
        None => {
            let ip = if addr.ip().is_unspecified() {
                local_ip().unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]))
            } else {
                addr.ip()
            };
            format!("http://{}", std::net::SocketAddr::new(ip, addr.port()))
        }
    };
    let api = user_client(&config)?;
    let resp: RegisterDeviceResponse = api
        .post(
            "/api/devices",
            &RegisterDeviceRequest {
                name: name.clone(),
                platform,
                quota_bytes,
                endpoint: endpoint.clone(),
            },
        )
        .await?;
    config.device = Some(DeviceConfig {
        id: resp.device_id,
        token: resp.device_token,
        name: name.clone(),
        listen,
        endpoint: endpoint.clone(),
    });
    home.save(&config)?;
    home.ensure_dirs()?;
    println!(
        "'{name}' joined your cloud, lending {} of storage.",
        human_bytes(quota_bytes)
    );
    println!("Other devices will reach it at {endpoint}.");
    println!("Start it with `pocketcloud serve`.");
    Ok(())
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

pub async fn list(home: &Home) -> anyhow::Result<()> {
    let config = home.load()?;
    let files: Vec<FileInfo> = user_client(&config)?.get("/api/files").await?;
    if files.is_empty() {
        println!("Your cloud is empty. Upload something with `pocketcloud put <file> --to <device>`.");
        return Ok(());
    }
    let rows: Vec<Vec<String>> = files
        .iter()
        .map(|f| {
            let status = match (f.state, f.host_online) {
                (FileState::Pending, _) => "uploading",
                (_, true) => "available",
                (_, false) => "unavailable (device offline)",
            };
            vec![
                f.name.clone(),
                human_bytes(f.size),
                f.host_device_name.clone(),
                status.to_string(),
                f.id[..8].to_string(),
            ]
        })
        .collect();
    print_table(&["NAME", "SIZE", "STORED ON", "STATUS", "ID"], &rows);
    let total: u64 = files.iter().map(|f| f.size).sum();
    println!("\n{} files, {}", files.len(), human_bytes(total));
    Ok(())
}

/// Find a file by exact id, unique id prefix, or unique name.
pub fn resolve_file<'a>(files: &'a [FileInfo], query: &str) -> anyhow::Result<&'a FileInfo> {
    if let Some(f) = files.iter().find(|f| f.id == query) {
        return Ok(f);
    }
    let by_name: Vec<&FileInfo> = files.iter().filter(|f| f.name == query).collect();
    let matches = if by_name.is_empty() {
        files
            .iter()
            .filter(|f| query.len() >= 4 && f.id.starts_with(query))
            .collect()
    } else {
        by_name
    };
    match matches.as_slice() {
        [one] => Ok(one),
        [] => bail!("no file called '{query}' in your cloud"),
        many => {
            let ids: Vec<String> = many
                .iter()
                .map(|f| format!("{} ({} on {})", &f.id[..8], f.name, f.host_device_name))
                .collect();
            bail!(
                "'{query}' matches several files; use an id instead: {}",
                ids.join(", ")
            )
        }
    }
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

pub async fn put(home: &Home, path: PathBuf, to: String, name: Option<String>) -> anyhow::Result<()> {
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

    let devices: Vec<DeviceInfo> = api.get("/api/devices").await?;
    let target = if to.eq_ignore_ascii_case("this") || to.eq_ignore_ascii_case("self") {
        let me = config
            .device
            .as_ref()
            .context("this device isn't registered, so it can't store files")?;
        devices.iter().find(|d| d.id == me.id)
    } else {
        devices.iter().find(|d| d.name.eq_ignore_ascii_case(&to))
    };
    let Some(target) = target else {
        let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
        bail!("no device named '{to}'. Your devices: {}", names.join(", "));
    };

    let (size, hash) = hash_file(&path).await?;
    let ticket: TransferTicket = api
        .post(
            "/api/uploads",
            &CreateUploadRequest {
                name: name.clone(),
                size,
                blake3: hash,
                target_device_id: target.id.clone(),
            },
        )
        .await?;

    println!(
        "Uploading {name} ({}) to '{}'...",
        human_bytes(size),
        ticket.device_name
    );
    let started = Instant::now();
    let file = tokio::fs::File::open(&path).await?;
    let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::with_capacity(file, 256 * 1024));
    let resp = api::http_client()
        .put(format!("{}/blobs/{}", ticket.endpoint, ticket.file_id))
        .header(TICKET_HEADER, &ticket.ticket)
        .header(reqwest::header::CONTENT_LENGTH, size)
        .body(body)
        .send()
        .await
        .with_context(|| format!("can't reach '{}' at {}", ticket.device_name, ticket.endpoint))?;
    api::check(resp).await?;
    println!(
        "Stored on '{}' and verified ({}). id {}",
        ticket.device_name,
        rate(size, started),
        &ticket.file_id[..8]
    );
    Ok(())
}

pub async fn get(home: &Home, query: String, out: Option<PathBuf>) -> anyhow::Result<()> {
    let config = home.load()?;
    let api = user_client(&config)?;
    let files: Vec<FileInfo> = api.get("/api/files").await?;
    let file = resolve_file(&files, &query)?;
    if file.state == FileState::Pending {
        bail!("'{}' is still uploading", file.name);
    }
    if !file.host_online {
        bail!(
            "'{}' is unavailable: it is stored on '{}', which is offline (last seen {}). It will be available again when that device reconnects.",
            file.name,
            file.host_device_name,
            human_ago(file.host_last_seen, now_secs())
        );
    }
    let out = out.unwrap_or_else(|| PathBuf::from(&file.name));
    let out = if out.is_dir() { out.join(&file.name) } else { out };
    let ticket: TransferTicket = api
        .post_empty(&format!("/api/files/{}/download", file.id))
        .await?;

    println!(
        "Downloading {} ({}) from '{}'...",
        file.name,
        human_bytes(file.size),
        ticket.device_name
    );
    let started = Instant::now();
    let resp = api::http_client()
        .get(format!("{}/blobs/{}", ticket.endpoint, ticket.file_id))
        .header(TICKET_HEADER, &ticket.ticket)
        .send()
        .await
        .with_context(|| format!("can't reach '{}' at {}", ticket.device_name, ticket.endpoint))?;
    let resp = api::check(resp).await?;

    // Write to a side file, check the hash, and only then put it in place.
    let part = out.with_file_name(format!(".{}.pocketcloud-part", file.name));
    let mut dest = tokio::fs::File::create(&part)
        .await
        .with_context(|| format!("can't write {}", part.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut received = 0u64;
    let mut stream = resp.bytes_stream();
    let result: anyhow::Result<()> = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("download interrupted")?;
            hasher.update(&chunk);
            dest.write_all(&chunk).await?;
            received += chunk.len() as u64;
        }
        dest.flush().await?;
        if received != file.size {
            bail!("download incomplete: got {received} of {} bytes", file.size);
        }
        if hasher.finalize().to_hex().as_str() != file.blake3 {
            bail!("downloaded data does not match the original's hash");
        }
        Ok(())
    }
    .await;
    drop(dest);
    if let Err(e) = result {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(e);
    }
    tokio::fs::rename(&part, &out).await?;
    println!(
        "Saved {} (original, verified, {}).",
        out.display(),
        rate(received, started)
    );
    Ok(())
}

pub async fn remove(home: &Home, query: String) -> anyhow::Result<()> {
    let config = home.load()?;
    let api = user_client(&config)?;
    let files: Vec<FileInfo> = api.get("/api/files").await?;
    let file = resolve_file(&files, &query)?;
    let _: OkResponse = api.delete(&format!("/api/files/{}", file.id)).await?;
    if file.host_online {
        println!(
            "Deleted '{}'. '{}' will remove it within a few seconds.",
            file.name, file.host_device_name
        );
    } else {
        println!(
            "Deleted '{}'. '{}' is offline and will remove it when it reconnects.",
            file.name, file.host_device_name
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(id: &str, name: &str) -> FileInfo {
        FileInfo {
            id: id.into(),
            name: name.into(),
            size: 1,
            blake3: String::new(),
            state: FileState::Available,
            host_device_id: "d".into(),
            host_device_name: "dev".into(),
            host_online: true,
            host_last_seen: 0,
            available: true,
            created_at: 0,
        }
    }

    #[test]
    fn resolves_files() {
        let files = vec![
            file("aaaa1111-x", "a.jpg"),
            file("bbbb2222-x", "b.jpg"),
            file("bbbb3333-x", "b.jpg"),
        ];
        assert_eq!(resolve_file(&files, "a.jpg").unwrap().id, "aaaa1111-x");
        assert_eq!(resolve_file(&files, "bbbb2").unwrap().id, "bbbb2222-x");
        assert!(resolve_file(&files, "b.jpg").is_err(), "ambiguous name");
        assert!(resolve_file(&files, "zzz.jpg").is_err());
    }
}
