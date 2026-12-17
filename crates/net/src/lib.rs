//! Networking shared by the coordinator and every device: iroh endpoints
//! (encrypted QUIC with NAT traversal) and the **cloud address**, the one
//! string a device needs to reach its coordinator.
//!
//! Every endpoint has a permanent key pair whose public half is its identity.
//! A connection proves the identity of both ends, so a device can't be fooled
//! into talking to anything but its own coordinator, and the coordinator knows
//! which key every request comes from.

use anyhow::Context;
use iroh::address_lookup::{DnsAddressLookup, PkarrPublisher, PkarrResolver};
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, TransportAddr};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::str::FromStr;

/// What the programs log unless RUST_LOG says otherwise: their own news, and
/// only errors from the networking library (its warnings are routine, such as
/// paths closing as connections end).
pub const DEFAULT_LOG_FILTER: &str =
    "info,iroh=error,iroh_relay=error,noq=error,noq_proto=error,noq_udp=error";

/// The protocol devices use to call the coordinator's API (HTTP/1.1, one
/// request per QUIC stream).
pub const API_ALPN: &[u8] = b"pocketcloud/api/1";

/// How an endpoint connects to others. The defaults suit almost everyone.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetworkSettings {
    /// Relay servers that help devices on different networks find each other and
    /// carry their (end-to-end encrypted) traffic when no direct path exists:
    /// unset or "default" for the free public relays, "none" for direct
    /// connections only (same network), or the URL of your own relay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    /// Local address to use, e.g. "0.0.0.0:7071" for a fixed port. Unset: any port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<String>,
}

impl NetworkSettings {
    /// Whether these settings use the free public relays.
    pub fn uses_public_relays(&self) -> bool {
        matches!(
            self.relay.as_deref().map(str::trim),
            None | Some("") | Some("default")
        )
    }
}

/// Check network settings without starting anything.
pub fn check_settings(settings: &NetworkSettings) -> anyhow::Result<()> {
    relay_mode(settings)?;
    bind_addr(settings)?;
    Ok(())
}

fn relay_mode(settings: &NetworkSettings) -> anyhow::Result<RelayMode> {
    Ok(match settings.relay.as_deref().map(str::trim) {
        None | Some("") | Some("default") => RelayMode::Default,
        Some("none") | Some("off") | Some("disabled") => RelayMode::Disabled,
        Some(url) => {
            let url = RelayUrl::from_str(url).with_context(|| format!("invalid relay URL '{url}'"))?;
            RelayMode::custom([url])
        }
    })
}

fn bind_addr(settings: &NetworkSettings) -> anyhow::Result<Option<SocketAddr>> {
    match settings.bind.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        None => Ok(None),
        Some(addr) => addr
            .parse()
            .map(Some)
            .with_context(|| format!("invalid network address '{addr}' (expected e.g. 0.0.0.0:7070)")),
    }
}

/// Whether an endpoint takes part in address lookup (through the free public
/// lookup service run alongside the public relays).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    /// Neither publishes nor looks up anything: addresses come from elsewhere.
    Off,
    /// Looks up the current relay of endpoints it connects to.
    Resolve,
    /// Publishes which relay it can be reached through (never its IP
    /// addresses), so others can still find it after that changes.
    Publish,
}

/// Start networking with these settings and identity, accepting the given protocols.
pub async fn bind(
    settings: &NetworkSettings,
    key: SecretKey,
    alpns: Vec<Vec<u8>>,
    lookup: Lookup,
) -> anyhow::Result<Endpoint> {
    bind_with(relay_mode(settings)?, bind_addr(settings)?, key, alpns, lookup).await
}

async fn bind_with(
    relay: RelayMode,
    local: Option<SocketAddr>,
    key: SecretKey,
    alpns: Vec<Vec<u8>>,
    lookup: Lookup,
) -> anyhow::Result<Endpoint> {
    let mut builder = Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .alpns(alpns)
        .relay_mode(relay);
    match lookup {
        Lookup::Off => {}
        Lookup::Resolve => {
            builder = builder
                .address_lookup(PkarrResolver::n0_dns())
                .address_lookup(DnsAddressLookup::n0_dns());
        }
        Lookup::Publish => builder = builder.address_lookup(PkarrPublisher::n0_dns()),
    }
    if let Some(addr) = local {
        builder = builder
            .bind_addr(addr)
            .map_err(|e| anyhow::anyhow!("can't use address {addr}: {e}"))?;
    }
    builder
        .bind()
        .await
        .map_err(|e| anyhow::anyhow!("can't start networking: {e}"))
}

/// An endpoint with a new, throwaway identity for calling the coordinator at
/// `addr`: it uses the relays the coordinator uses, and none if it uses none.
pub async fn coordinator_client(addr: &EndpointAddr) -> anyhow::Result<Endpoint> {
    let relays: Vec<RelayUrl> = addr.relay_urls().cloned().collect();
    let (relay, lookup) = if relays.is_empty() {
        (RelayMode::Disabled, Lookup::Off)
    } else {
        (RelayMode::custom(relays), Lookup::Resolve)
    };
    bind_with(relay, None, SecretKey::generate(), vec![], lookup).await
}

/// A new secret key, hex encoded.
pub fn new_key() -> String {
    SecretKey::generate()
        .to_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A secret key from its hex form.
pub fn parse_key(hex: &str) -> anyhow::Result<SecretKey> {
    SecretKey::from_str(hex.trim()).map_err(|e| anyhow::anyhow!("the network key is damaged: {e}"))
}

// ---------- cloud addresses ----------

/// How cloud addresses start.
pub const CLOUD_ADDRESS_SCHEME: &str = "pocketcloud";

/// A cloud address: the coordinator's identity plus where it can be reached,
/// for example
/// `pocketcloud://<identity>?relay=https%3A%2F%2Feuw1-1.relay.n0.iroh.link.%2F&addr=192.168.1.20%3A7070`.
///
/// The identity is permanent; the relay and addresses are hints. With the
/// public relays, devices look up the current relay if the hint is out of date.
pub fn format_cloud_address(addr: &EndpointAddr) -> String {
    let mut url = url::Url::parse(&format!("{CLOUD_ADDRESS_SCHEME}://{}", addr.id)).expect("valid url");
    {
        let mut query = url.query_pairs_mut();
        for relay in addr.relay_urls() {
            query.append_pair("relay", relay.as_str());
        }
        for ip in addr.ip_addrs() {
            query.append_pair("addr", &ip.to_string());
        }
    }
    let text = url.to_string();
    // No query at all reads better than a dangling '?'.
    text.strip_suffix('?').map(str::to_string).unwrap_or(text)
}

/// Whether `server` looks like a cloud address (as opposed to an HTTP URL).
pub fn is_cloud_address(server: &str) -> bool {
    server
        .trim()
        .to_ascii_lowercase()
        .starts_with(&format!("{CLOUD_ADDRESS_SCHEME}://"))
}

/// Read a cloud address.
pub fn parse_cloud_address(text: &str) -> anyhow::Result<EndpointAddr> {
    let bad = || format!("'{}' is not a valid PocketCloud address", text.trim());
    let url = url::Url::parse(text.trim()).with_context(bad)?;
    if url.scheme() != CLOUD_ADDRESS_SCHEME {
        anyhow::bail!("{} (it should start with {CLOUD_ADDRESS_SCHEME}://)", bad());
    }
    let id = url.host_str().with_context(bad)?;
    let id = EndpointId::from_str(id).map_err(|e| anyhow::anyhow!("{}: {e}", bad()))?;
    let mut addrs = Vec::new();
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "relay" => {
                let relay = RelayUrl::from_str(&value).with_context(|| format!("{}: bad relay", bad()))?;
                addrs.push(TransportAddr::Relay(relay));
            }
            "addr" => {
                let ip = SocketAddr::from_str(&value).with_context(|| format!("{}: bad address", bad()))?;
                addrs.push(TransportAddr::Ip(ip));
            }
            // Room for hints from newer versions.
            _ => {}
        }
    }
    Ok(EndpointAddr::from_parts(id, addrs))
}

/// An invitation link: a cloud address with `pair=<code>` added. Anything
/// that reads cloud addresses reads it as the cloud address alone.
pub fn format_pairing_link(addr: &EndpointAddr, code: &str) -> String {
    let address = format_cloud_address(addr);
    let mut url = url::Url::parse(&address).expect("valid url");
    url.query_pairs_mut().append_pair("pair", code);
    url.to_string()
}

/// Read an invitation link: the cloud address it names, and the code.
pub fn parse_pairing_link(text: &str) -> anyhow::Result<(EndpointAddr, String)> {
    let addr = parse_cloud_address(text)?;
    let url = url::Url::parse(text.trim()).context("not a valid link")?;
    let code = url
        .query_pairs()
        .find(|(key, _)| key == "pair")
        .map(|(_, code)| code.into_owned())
        .filter(|code| !code.is_empty())
        .context(
            "this is a cloud address, not an invitation: make an invitation on a device that's \
             signed in (`pocketcloud invite`, or Add a device in the web interface)",
        )?;
    Ok((addr, code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_links_round_trip() {
        let id = SecretKey::generate().public();
        let addr = EndpointAddr::from_parts(
            id,
            [
                TransportAddr::Relay(RelayUrl::from_str("https://euw1-1.relay.n0.iroh.link./").unwrap()),
                TransportAddr::Ip("192.168.1.20:7070".parse().unwrap()),
            ],
        );
        let link = format_pairing_link(&addr, "c0ffee");
        assert!(link.starts_with(&format_cloud_address(&addr)), "{link}");
        assert_eq!(
            parse_pairing_link(&link).unwrap(),
            (addr.clone(), "c0ffee".to_string())
        );
        // It still works as the cloud address.
        assert_eq!(parse_cloud_address(&link).unwrap(), addr);
        let bare = EndpointAddr::new(id);
        let link = format_pairing_link(&bare, "abc");
        assert_eq!(link, format!("pocketcloud://{id}?pair=abc"));
        assert_eq!(
            parse_pairing_link(&format!(" {link}\n")).unwrap(),
            (bare, "abc".into())
        );
        // A cloud address alone isn't an invitation.
        let msg = format!(
            "{:#}",
            parse_pairing_link(&format_cloud_address(&addr)).unwrap_err()
        );
        assert!(msg.contains("not an invitation"), "{msg}");
        assert!(parse_pairing_link(&format!("pocketcloud://{id}?pair=")).is_err());
        assert!(parse_pairing_link("http://example.com/?pair=abc").is_err());
    }

    #[test]
    fn cloud_addresses_round_trip() {
        let id = SecretKey::generate().public();
        let addr = EndpointAddr::from_parts(
            id,
            [
                TransportAddr::Relay(RelayUrl::from_str("https://euw1-1.relay.n0.iroh.link./").unwrap()),
                TransportAddr::Ip("192.168.1.20:7070".parse().unwrap()),
                TransportAddr::Ip("[fe80::1]:7070".parse().unwrap()),
            ],
        );
        let text = format_cloud_address(&addr);
        assert!(text.starts_with(&format!("pocketcloud://{id}?")), "{text}");
        assert!(is_cloud_address(&text));
        assert_eq!(parse_cloud_address(&text).unwrap(), addr);

        let bare = EndpointAddr::new(id);
        let text = format_cloud_address(&bare);
        assert_eq!(text, format!("pocketcloud://{id}"));
        assert_eq!(parse_cloud_address(&text).unwrap(), bare);
        // Pasted with stray spaces, or in capitals.
        assert_eq!(parse_cloud_address(&format!("  {text}\n")).unwrap(), bare);
        assert!(is_cloud_address(&text.to_uppercase()));
    }

    #[test]
    fn bad_cloud_addresses_are_refused() {
        let id = SecretKey::generate().public();
        for text in [
            "http://192.168.1.20:8080".to_string(),
            "pocketcloud://not-an-identity".to_string(),
            format!("pocketcloud://{id}?addr=nowhere"),
            format!("pocketcloud://{id}?relay=::"),
            "".to_string(),
        ] {
            assert!(parse_cloud_address(&text).is_err(), "{text}");
        }
        assert!(!is_cloud_address("http://192.168.1.20:8080"));
    }

    #[test]
    fn settings_are_checked() {
        let ok = |relay: Option<&str>, bind: Option<&str>| {
            check_settings(&NetworkSettings {
                relay: relay.map(Into::into),
                bind: bind.map(Into::into),
            })
        };
        assert!(ok(None, None).is_ok());
        assert!(ok(Some("none"), Some("127.0.0.1:0")).is_ok());
        assert!(ok(Some("https://relay.example.com"), Some("[::]:7070")).is_ok());
        assert!(ok(Some("::nonsense::"), None).is_err());
        assert!(ok(None, Some("7070")).is_err());
        assert!(NetworkSettings::default().uses_public_relays());
    }
}
