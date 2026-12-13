//! Reads the host name a Minecraft client puts in its first packet.
//!
//! Every Minecraft version since 1.2 sends the address the player typed (or
//! the one an SRV record pointed to) before anything else. The join proxy
//! reads it to learn which tunnel to use. Formats, oldest first:
//!
//! - 1.2.x join: `0x02`, then one string `"name;host:port"`.
//! - 1.3 to 1.6 join: `0x02`, protocol byte, name, host, port (an int).
//! - 1.6 server list ping: `FE 01 FA`, the string `MC|PingHost`, a length,
//!   protocol byte, host, port.
//! - 1.4 and 1.5 server list ping: `FE 01`, with no host. Such pings cannot
//!   be routed.
//! - 1.7 and later: a packet framed by a VarInt length, with id `0x00`, a
//!   VarInt protocol, the host as a VarInt-prefixed UTF-8 string, a port
//!   (u16) and the next state.
//!
//! Strings before 1.7 are UTF-16BE, prefixed by their length in code units as
//! a big-endian short. Forge adds markers after a NUL (`host\0FML\0`), which
//! are cut off.

/// What the client is doing, which decides how to answer it with a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// 1.7+, asking for the server list entry.
    Status,
    /// 1.7+, joining (or being transferred).
    Login,
    /// 1.6 and older, asking for the server list entry.
    LegacyPing,
    /// 1.6 and older, joining.
    LegacyLogin,
}

/// The outcome of reading the start of a connection.
#[derive(Debug, PartialEq, Eq)]
pub enum Parsed {
    /// More bytes are needed.
    Incomplete,
    /// The host the client asked for, and what it wants.
    Host(String, Kind),
    /// A valid first packet that names no host (pings from 1.5 and older).
    NoHost(Kind),
    /// Not a Minecraft handshake.
    Invalid,
}

/// The longest first packet worth waiting for. Real ones are far smaller.
pub const MAX_HANDSHAKE: usize = 2048;

/// Reads the host from the bytes received so far.
pub fn parse(buf: &[u8]) -> Parsed {
    match buf.first() {
        None => Parsed::Incomplete,
        Some(0xFE) => legacy_ping(buf),
        // 0x02 could also start a modern packet (a length of 2), but one that
        // short cannot be a handshake.
        Some(0x02) => legacy_join(buf).unwrap_or(Parsed::Invalid),
        Some(_) => modern(buf),
    }
}

fn legacy_ping(buf: &[u8]) -> Parsed {
    let mut r = Reader::new(buf);
    let (Some(_), payload) = (r.u8(), r.u8()) else {
        return Parsed::Incomplete;
    };
    if payload != Some(0x01) {
        // `FE` alone (1.3 and older) or `FE 01` (1.4, 1.5): wait briefly in
        // case `FA` follows; the caller gives up after a timeout.
        return if payload.is_none() {
            Parsed::Incomplete
        } else {
            Parsed::NoHost(Kind::LegacyPing)
        };
    }
    match r.u8() {
        None => return Parsed::Incomplete,
        Some(0xFA) => {}
        Some(_) => return Parsed::NoHost(Kind::LegacyPing),
    }
    let Some(channel) = r.utf16() else {
        return r.incomplete_or_invalid();
    };
    if channel != "MC|PingHost" {
        return Parsed::NoHost(Kind::LegacyPing);
    }
    let (Some(_len), Some(_protocol)) = (r.u16(), r.u8()) else {
        return Parsed::Incomplete;
    };
    match r.utf16() {
        Some(host) => Parsed::Host(clean(&host), Kind::LegacyPing),
        None => r.incomplete_or_invalid(),
    }
}

/// Returns `None` when the bytes are not a legacy join, so they can be tried
/// as a modern packet.
fn legacy_join(buf: &[u8]) -> Option<Parsed> {
    let mut r = Reader::new(buf);
    r.u8()?;
    let Some(second) = r.peek() else {
        return Some(Parsed::Incomplete);
    };
    if second == 0 {
        // 1.2.x: "name;host:port". A real name is short, so the length's high
        // byte is 0, while 1.3 and later put a protocol number (39 or more)
        // here.
        let Some(text) = r.utf16() else {
            return Some(r.incomplete_or_invalid());
        };
        let host = text
            .split_once(';')
            .map(|(_, rest)| rest.rsplit_once(':').map_or(rest, |(h, _)| h));
        return Some(host.map_or(Parsed::NoHost(Kind::LegacyLogin), |h| {
            Parsed::Host(clean(h), Kind::LegacyLogin)
        }));
    }
    r.u8()?; // protocol
    let Some(_name) = r.utf16() else {
        return Some(r.incomplete_or_invalid());
    };
    match r.utf16() {
        Some(host) => Some(Parsed::Host(clean(&host), Kind::LegacyLogin)),
        None => Some(r.incomplete_or_invalid()),
    }
}

fn modern(buf: &[u8]) -> Parsed {
    let mut r = Reader::new(buf);
    let Some(length) = r.varint() else {
        return r.incomplete_or_invalid();
    };
    if length <= 0 || length as usize > MAX_HANDSHAKE {
        return Parsed::Invalid;
    }
    let Some(packet) = r.take(length as usize) else {
        return Parsed::Incomplete;
    };
    let mut p = Reader::new(packet);
    if p.varint() != Some(0) || p.varint().is_none() {
        return Parsed::Invalid;
    }
    let Some(host_len) = p.varint() else {
        return Parsed::Invalid;
    };
    if host_len < 0 {
        return Parsed::Invalid;
    }
    let Some(host) = p.take(host_len as usize).map(String::from_utf8_lossy) else {
        return Parsed::Invalid;
    };
    // Port, then the next state: 1 is status, 2 login, 3 transfer.
    let kind = match (p.u16(), p.varint()) {
        (Some(_), Some(1)) => Kind::Status,
        (Some(_), Some(2 | 3)) => Kind::Login,
        _ => return Parsed::Invalid,
    };
    Parsed::Host(clean(&host), kind)
}

/// Cuts Forge's markers and a trailing dot, and lowercases.
fn clean(host: &str) -> String {
    host.split('\0')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
    /// Set when a read failed for lack of bytes rather than bad data.
    short: bool,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self {
            buf,
            pos: 0,
            short: false,
        }
    }

    fn incomplete_or_invalid(&self) -> Parsed {
        if self.short && self.buf.len() < MAX_HANDSHAKE {
            Parsed::Incomplete
        } else {
            Parsed::Invalid
        }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.buf.len() - self.pos < n {
            self.short = true;
            return None;
        }
        let out = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Some(out)
    }

    fn peek(&self) -> Option<u8> {
        self.buf.get(self.pos).copied()
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }

    fn varint(&mut self) -> Option<i32> {
        let mut value = 0i32;
        for i in 0..5 {
            let byte = self.u8()?;
            value |= ((byte & 0x7F) as i32) << (7 * i);
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }

    /// A UTF-16BE string prefixed by its length in code units.
    fn utf16(&mut self) -> Option<String> {
        let units = self.u16()? as usize;
        if units > MAX_HANDSHAKE {
            return None;
        }
        let bytes = self.take(units * 2)?;
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        Some(String::from_utf16_lossy(&units))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str) -> Vec<u8> {
        let units: Vec<u16> = s.encode_utf16().collect();
        let mut out = (units.len() as u16).to_be_bytes().to_vec();
        for u in units {
            out.extend(u.to_be_bytes());
        }
        out
    }

    fn varint(mut v: u32) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            if v & !0x7F == 0 {
                out.push(v as u8);
                return out;
            }
            out.push((v as u8 & 0x7F) | 0x80);
            v >>= 7;
        }
    }

    fn modern_handshake(host: &str) -> Vec<u8> {
        let mut packet = vec![0x00];
        packet.extend(varint(767));
        packet.extend(varint(host.len() as u32));
        packet.extend(host.as_bytes());
        packet.extend(25565u16.to_be_bytes());
        packet.push(2);
        let mut out = varint(packet.len() as u32);
        out.extend(packet);
        out
    }

    #[test]
    fn modern_clients() {
        let bytes = modern_handshake("Abc-Def.localhost.direct.\0FML3\0");
        assert_eq!(
            parse(&bytes),
            Parsed::Host("abc-def.localhost.direct".into(), Kind::Login)
        );
        // Every prefix is incomplete, never invalid.
        for n in 0..bytes.len() {
            assert_eq!(parse(&bytes[..n]), Parsed::Incomplete, "prefix {n}");
        }
    }

    #[test]
    fn modern_status() {
        let mut bytes = modern_handshake("abc.localhost.direct");
        let last = bytes.len() - 1;
        bytes[last] = 1;
        assert_eq!(
            parse(&bytes),
            Parsed::Host("abc.localhost.direct".into(), Kind::Status)
        );
    }

    #[test]
    fn minecraft_1_6_join() {
        let mut bytes = vec![0x02, 78];
        bytes.extend(utf16("Steve"));
        bytes.extend(utf16("abc.localhost.direct"));
        bytes.extend(25565i32.to_be_bytes());
        assert_eq!(
            parse(&bytes),
            Parsed::Host("abc.localhost.direct".into(), Kind::LegacyLogin)
        );
        assert_eq!(parse(&bytes[..9]), Parsed::Incomplete);
    }

    #[test]
    fn minecraft_1_2_join() {
        let mut bytes = vec![0x02];
        bytes.extend(utf16("Steve;abc.localhost.direct:25565"));
        assert_eq!(
            parse(&bytes),
            Parsed::Host("abc.localhost.direct".into(), Kind::LegacyLogin)
        );
    }

    #[test]
    fn minecraft_1_6_ping() {
        // The example packet from the Minecraft Wiki, host "localhost".
        let mut bytes = vec![0xFE, 0x01, 0xFA];
        bytes.extend(utf16("MC|PingHost"));
        let host = utf16("abc.localhost.direct");
        bytes.extend(((host.len() + 5) as u16).to_be_bytes());
        bytes.push(78);
        bytes.extend(host);
        bytes.extend(25565i32.to_be_bytes());
        assert_eq!(
            parse(&bytes),
            Parsed::Host("abc.localhost.direct".into(), Kind::LegacyPing)
        );
    }

    #[test]
    fn old_pings_have_no_host() {
        assert_eq!(parse(&[0xFE]), Parsed::Incomplete);
        assert_eq!(parse(&[0xFE, 0x00]), Parsed::NoHost(Kind::LegacyPing));
        assert_eq!(parse(&[0xFE, 0x01]), Parsed::Incomplete);
    }

    #[test]
    fn rejects_other_traffic() {
        // "G" reads as a length of 71; once that many bytes are in, the
        // packet id is wrong.
        let http = b"GET / HTTP/1.1\r\nHost: example.com\r\nUser-Agent: curl/8\r\nAccept: */*\r\nConnection: close\r\n\r\n";
        assert_eq!(parse(http), Parsed::Invalid);
    }
}
