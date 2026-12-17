//! An experiment: can two consumer Cloudflare WARP users open a direct UDP
//! path to each other, with nothing installed?
//!
//! WARP's exit NAT gives every destination its own public port, which on its
//! own defeats hole punching. But each WARP user's ports seem to come from one
//! aligned block of 512 on a shared address. If so, each side only has to
//! cover the other's 512 ports. Both sides send to every port of the other's
//! block at the same moment, and any packet that crosses a matching pair of
//! mappings opens the path.
//!
//! Everything runs in this process: [`register`] makes a fresh WARP identity,
//! [`tunnel`] runs WireGuard (boringtun) and an IP stack (smoltcp) in user
//! space, [`stun`] asks Cloudflare which public port a socket got, [`channel`]
//! lets the two peers swap addresses through an encrypted MQTT topic, and
//! [`punch`] sweeps, verifies a two-way path and measures it.

pub mod channel;
pub mod punch;
pub mod register;
pub mod stun;
pub mod tunnel;

/// The size of the port block a WARP user's mappings seem to come from.
pub const BLOCK: u16 = 512;

/// The first port of the block that holds `port`.
pub fn block_of(port: u16) -> u16 {
    port - port % BLOCK
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
