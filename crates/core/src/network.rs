//! How players reach a server: its port, this computer's address on the local
//! network, and its address on the internet.

use crate::Launcher;
use crate::properties::ServerProperties;
use anyhow::{Context, Result};
use std::net::{IpAddr, UdpSocket};
use std::path::Path;

/// Minecraft's port when `server.properties` does not set one.
pub const DEFAULT_PORT: u16 = 25565;

/// Answers with the caller's public IP address as plain text.
const PUBLIC_IP_URL: &str = "https://api.ipify.org";

/// The port the server listens on.
pub fn port(server_dir: &Path) -> u16 {
    ServerProperties::load(server_dir)
        .ok()
        .and_then(|p| p.get("server-port").and_then(|v| v.trim().parse().ok()))
        .unwrap_or(DEFAULT_PORT)
}

/// This computer's address on the local network (Wi-Fi or Ethernet), the one
/// other computers in the same home use to reach it.
///
/// Connecting a UDP socket sends nothing; it only makes the system pick the
/// network interface it would use, whose address is the one we want.
pub fn lan_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// This network's address on the internet, as other people see it.
pub async fn public_address(launcher: &Launcher) -> Result<IpAddr> {
    let text = launcher.http().text(PUBLIC_IP_URL).await?;
    text.trim()
        .parse()
        .with_context(|| format!("unexpected answer from {PUBLIC_IP_URL}: {text:?}"))
}

/// `host:port`, with brackets around IPv6 addresses.
pub fn join_address(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("{v4}:{port}"),
        IpAddr::V6(v6) => format!("[{v6}]:{port}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_port() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(port(dir.path()), DEFAULT_PORT);
        std::fs::write(dir.path().join("server.properties"), "server-port=25570\n").unwrap();
        assert_eq!(port(dir.path()), 25570);
    }

    #[test]
    fn formats_addresses() {
        assert_eq!(
            join_address("192.168.1.20".parse().unwrap(), 25565),
            "192.168.1.20:25565"
        );
        assert_eq!(join_address("::1".parse().unwrap(), 25565), "[::1]:25565");
    }
}
