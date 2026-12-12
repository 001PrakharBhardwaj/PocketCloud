//! Serving the API to devices anywhere, over iroh (encrypted QUIC with NAT
//! traversal).
//!
//! The coordinator has a permanent key, stored next to its database; its
//! public half is the identity in the cloud address devices use. Each request
//! is plain HTTP/1.1 on its own QUIC stream, so the API is exactly the same as
//! over a local HTTP connection.

use anyhow::Context;
use axum::Router;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use iroh::endpoint::Connection;
use iroh::{Endpoint, SecretKey};
use pocketcloud_net::{Lookup, NetworkSettings, API_ALPN};
use std::path::Path;
use std::time::Duration;

/// The identity of the device that sent a request over iroh. Added to every
/// such request, for per-source limits.
#[derive(Debug, Clone)]
pub(crate) struct Peer(pub String);

/// The coordinator's permanent network key, created on first use.
pub fn load_or_create_key(path: &Path) -> anyhow::Result<SecretKey> {
    match std::fs::read_to_string(path) {
        Ok(text) => pocketcloud_net::parse_key(&text)
            .with_context(|| format!("reading the coordinator's key from {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let text = pocketcloud_net::new_key();
            let tmp = path.with_extension("key.tmp");
            std::fs::write(&tmp, &text).with_context(|| format!("writing {}", tmp.display()))?;
            restrict_permissions(&tmp);
            std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
            pocketcloud_net::parse_key(&text)
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// The key is the coordinator's identity: keep it readable by this user only.
fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Start the coordinator's network endpoint. With the public relays it also
/// publishes which relay it can be reached through (not its IP addresses), so
/// devices find it even after that changes.
pub async fn api_endpoint(key: SecretKey, settings: &NetworkSettings) -> anyhow::Result<Endpoint> {
    let lookup = if settings.uses_public_relays() {
        Lookup::Publish
    } else {
        Lookup::Off
    };
    pocketcloud_net::bind(settings, key, vec![API_ALPN.to_vec()], lookup).await
}

/// The address devices use to reach this coordinator.
pub fn cloud_address(endpoint: &Endpoint) -> String {
    pocketcloud_net::format_cloud_address(&endpoint.addr())
}

/// Answer API requests arriving over `endpoint` until it is closed.
pub(crate) async fn serve(endpoint: Endpoint, router: Router) {
    while let Some(incoming) = endpoint.accept().await {
        let router = router.clone();
        tokio::spawn(async move {
            match incoming.await {
                Ok(conn) => serve_connection(conn, router).await,
                Err(e) => tracing::debug!("incoming connection failed: {e}"),
            }
        });
    }
}

async fn serve_connection(conn: Connection, router: Router) {
    let peer = Peer(conn.remote_id().to_string());
    let router = router.layer(axum::Extension(peer));
    while let Ok((send, recv)) = conn.accept_bi().await {
        let service = TowerToHyperService::new(router.clone());
        tokio::spawn(async move {
            let io = TokioIo::new(tokio::io::join(recv, send));
            let served = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(30))
                .keep_alive(false)
                .serve_connection(io, service)
                .await;
            if let Err(e) = served {
                tracing::debug!("request over iroh failed: {e}");
            }
        });
    }
}
