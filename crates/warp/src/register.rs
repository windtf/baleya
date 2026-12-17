//! A fresh WARP identity, the way the 1.1.1.1 app makes one.
//!
//! The app registers a new WireGuard public key with Cloudflare's client API
//! and gets back the server's key, its endpoint, and this device's address
//! inside the tunnel. The request mirrors wgcf (github.com/ViRb3/wgcf).

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use std::net::Ipv4Addr;

const API: &str = "https://api.cloudflareclient.com/v0a5641/reg";
const USER_AGENT: &str = "1.1.1.1/6.38.9-5641 (Android 16.0.0)";
const CLIENT_VERSION: &str = "a-6.38.9-5641";

/// What a peer needs to bring its tunnel up. The private key never leaves
/// this process and is never printed.
pub struct Identity {
    pub private: [u8; 32],
    pub server_public: [u8; 32],
    /// Host and port of Cloudflare's WireGuard endpoint.
    pub endpoint: String,
    /// This device's IPv4 address inside the tunnel.
    pub address: Ipv4Addr,
}

#[derive(Deserialize)]
struct Reply {
    config: Config,
}

#[derive(Deserialize)]
struct Config {
    peers: Vec<Peer>,
    interface: Interface,
}

#[derive(Deserialize)]
struct Peer {
    public_key: String,
    endpoint: Endpoint,
}

#[derive(Deserialize)]
struct Endpoint {
    host: Option<String>,
}

#[derive(Deserialize)]
struct Interface {
    addresses: Addresses,
}

#[derive(Deserialize)]
struct Addresses {
    v4: Ipv4Addr,
}

/// Registers a new WARP device with a newly made key.
pub fn register() -> Result<Identity> {
    let private: [u8; 32] = rand::random();
    let secret = boringtun::x25519::StaticSecret::from(private);
    let public = boringtun::x25519::PublicKey::from(&secret);
    let body = serde_json::json!({
        "fcm_token": "",
        "install_id": "",
        "key": STANDARD.encode(public.as_bytes()),
        "locale": "en_US",
        "model": "PC",
        "tos": tos_time(),
        "serial_number": "",
        "os_version": "16.0.0",
        "key_type": "curve25519",
        "tunnel_type": "wireguard",
    });
    let mut response = ureq::post(API)
        .header("User-Agent", USER_AGENT)
        .header("CF-Client-Version", CLIENT_VERSION)
        .header("Content-Type", "application/json; charset=UTF-8")
        .send_json(&body)
        .context("registering with WARP")?;
    let reply: Reply = response
        .body_mut()
        .read_json()
        .context("reading WARP's reply")?;
    let Some(peer) = reply.config.peers.into_iter().next() else {
        bail!("WARP's reply named no server");
    };
    let server_public: [u8; 32] = STANDARD
        .decode(&peer.public_key)
        .context("server key is not base64")?
        .try_into()
        .map_err(|_| anyhow::anyhow!("server key is not 32 bytes"))?;
    let endpoint = peer
        .endpoint
        .host
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "engage.cloudflareclient.com:2408".into());
    Ok(Identity {
        private,
        server_public,
        endpoint,
        address: reply.config.interface.addresses.v4,
    })
}

/// The moment the terms were accepted, as RFC 3339 in UTC.
fn tos_time() -> String {
    let ms = crate::now_ms();
    let secs = ms / 1000;
    let (days, rest) = (secs / 86_400, secs % 86_400);
    let (y, m, d) = civil(days as i64);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60,
        ms % 1000
    )
}

/// Days since 1970-01-01 to a calendar date (Howard Hinnant's algorithm).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates() {
        assert_eq!(super::civil(0), (1970, 1, 1));
        assert_eq!(super::civil(20_804), (2026, 12, 17));
    }
}
