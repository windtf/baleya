//! Asks a STUN server which public address and port a socket was given.

use crate::tunnel::Warp;
use anyhow::{Context, Result, bail};
use std::net::{Ipv4Addr, SocketAddrV4, ToSocketAddrs};
use std::time::Duration;

const COOKIE: u32 = 0x2112_A442;
pub const SERVER: &str = "stun.cloudflare.com:3478";
/// A second server on another network, to see whether a socket keeps the
/// same public IP and block toward different destinations.
pub const SECOND: &str = "stun.l.google.com:19302";

/// A STUN binding request with the given transaction id.
pub fn request(id: [u8; 12]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(20);
    packet.extend_from_slice(&1u16.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&COOKIE.to_be_bytes());
    packet.extend_from_slice(&id);
    packet
}

/// The IPv4 XOR-MAPPED-ADDRESS in a reply to request `id`.
pub fn mapped(reply: &[u8], id: [u8; 12]) -> Option<SocketAddrV4> {
    if reply.len() < 20 || reply[4..8] != COOKIE.to_be_bytes() || reply[8..20] != id {
        return None;
    }
    let mut at = 20;
    while at + 4 <= reply.len() {
        let kind = u16::from_be_bytes([reply[at], reply[at + 1]]);
        let size = u16::from_be_bytes([reply[at + 2], reply[at + 3]]) as usize;
        let value = reply.get(at + 4..at + 4 + size)?;
        if kind == 0x0020 && size >= 8 && value[1] == 1 {
            let port = u16::from_be_bytes([value[2], value[3]]) ^ (COOKIE >> 16) as u16;
            let c = COOKIE.to_be_bytes();
            let ip = Ipv4Addr::new(
                value[4] ^ c[0],
                value[5] ^ c[1],
                value[6] ^ c[2],
                value[7] ^ c[3],
            );
            return Some(SocketAddrV4::new(ip, port));
        }
        at += 4 + size.div_ceil(4) * 4;
    }
    None
}

/// Where inner socket 0 appears to the Cloudflare STUN server.
pub fn public_address(warp: &mut Warp) -> Result<SocketAddrV4> {
    public_address_on(warp, 0, SERVER)
}

/// Where inner socket `sock` appears to the STUN server `server`.
pub fn public_address_on(warp: &mut Warp, sock: usize, server: &str) -> Result<SocketAddrV4> {
    let server = server
        .to_socket_addrs()
        .context("resolving the STUN server")?
        .find_map(|a| match a {
            std::net::SocketAddr::V4(v4) => Some(v4),
            _ => None,
        })
        .context("the STUN server has no IPv4 address")?;
    for _ in 0..4 {
        let id: [u8; 12] = rand::random();
        warp.send_on(sock, server, &request(id))?;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while let Some((from, reply)) = warp.recv_timeout(
            sock,
            deadline.saturating_duration_since(std::time::Instant::now()),
        ) {
            if from == server
                && let Some(address) = mapped(&reply, id)
            {
                return Ok(address);
            }
        }
    }
    bail!("no STUN answer through the tunnel")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_mapped_address() {
        let id = [7u8; 12];
        let want = SocketAddrV4::new(Ipv4Addr::new(104, 28, 228, 10), 41_500);
        let c = COOKIE.to_be_bytes();
        let ip = want.ip().octets();
        let mut reply = vec![0x01, 0x01, 0, 12];
        reply.extend_from_slice(&c);
        reply.extend_from_slice(&id);
        reply.extend_from_slice(&[0, 0x20, 0, 8, 0, 1]);
        reply.extend_from_slice(&(want.port() ^ (COOKIE >> 16) as u16).to_be_bytes());
        reply.extend(ip.iter().zip(c).map(|(a, b)| a ^ b));
        assert_eq!(mapped(&reply, id), Some(want));
        assert_eq!(mapped(&reply, [8u8; 12]), None);
    }
}
