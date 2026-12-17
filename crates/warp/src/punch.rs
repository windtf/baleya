//! The sweep: both peers send to every port of the other's block at once,
//! then prove a two-way path before they trust it.
//!
//! A probe that gets through proves only one direction. So the side that
//! receives a probe answers with a challenge carrying a random number; the
//! other side echoes it back; only an echo of a challenge we sent, from the
//! address we sent it to, counts as a path. Packets are plain: a magic word,
//! the attempt's token, a kind, the sender, the port the packet was sent to,
//! and a sequence number.

use crate::tunnel::Warp;
use crate::{BLOCK, block_of};
use rand::seq::SliceRandom;
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};

const MAGIC: &[u8; 4] = b"BWP1";
const LEN: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Kind {
    Probe = 1,
    Challenge = 2,
    Answer = 3,
    Confirm = 4,
    Ping = 5,
    Pong = 6,
}

impl Kind {
    fn from(b: u8) -> Option<Self> {
        Some(match b {
            1 => Self::Probe,
            2 => Self::Challenge,
            3 => Self::Answer,
            4 => Self::Confirm,
            5 => Self::Ping,
            6 => Self::Pong,
            _ => return None,
        })
    }
}

struct Packet {
    kind: Kind,
    from: u8,
    /// The port this packet was addressed to: the receiver's public port.
    dst: u16,
    seq: u32,
}

fn encode(token: u64, p: &Packet) -> Vec<u8> {
    let mut out = Vec::with_capacity(LEN);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&token.to_be_bytes());
    out.push(p.kind as u8);
    out.push(p.from);
    out.extend_from_slice(&p.dst.to_be_bytes());
    out.extend_from_slice(&p.seq.to_be_bytes());
    out
}

fn decode(token: u64, data: &[u8]) -> Option<Packet> {
    if data.len() != LEN || &data[..4] != MAGIC || data[4..12] != token.to_be_bytes() {
        return None;
    }
    Some(Packet {
        kind: Kind::from(data[12])?,
        from: data[13],
        dst: u16::from_be_bytes([data[14], data[15]]),
        seq: u32::from_be_bytes([data[16], data[17], data[18], data[19]]),
    })
}

/// A verified two-way path.
#[derive(Clone, Copy, Debug)]
pub struct Path {
    /// Where the other peer's packets come from, and where ours go.
    pub peer: SocketAddrV4,
    /// Our public port as the other peer sees it.
    pub mine: u16,
}

/// What one sweep did.
#[derive(Debug, Default)]
pub struct Sweep {
    pub path: Option<Path>,
    pub ms_to_connect: Option<u64>,
    pub probes_sent: u32,
    pub probes_received: u32,
    pub ports_heard_from: usize,
}

/// One peer's half of the sweep.
pub struct Punch<'a> {
    pub warp: &'a mut Warp,
    pub me: u8,
    pub token: u64,
    pub peer_ip: Ipv4Addr,
    pub peer_block: u16,
}

impl Punch<'_> {
    fn send(&mut self, to: SocketAddrV4, kind: Kind, seq: u32) {
        let packet = encode(
            self.token,
            &Packet {
                kind,
                from: self.me,
                dst: to.port(),
                seq,
            },
        );
        let _ = self.warp.send(to, &packet);
    }

    fn is_peer(&self, src: SocketAddrV4) -> bool {
        *src.ip() == self.peer_ip && block_of(src.port()) == self.peer_block
    }

    /// Waits for `start_ms`, sweeps the peer's block `passes` times, and
    /// keeps listening until a path is verified or `listen` has passed.
    pub fn sweep(&mut self, start_ms: u64, passes: u32, listen: Duration) -> Sweep {
        while crate::now_ms() < start_ms {
            self.warp.pump();
            std::thread::sleep(Duration::from_millis(1));
        }
        let began = Instant::now();
        let mut report = Sweep::default();
        let mut pending: HashMap<u32, SocketAddrV4> = HashMap::new();
        let mut heard = std::collections::HashSet::new();
        let mut ports: Vec<u16> = (self.peer_block..self.peer_block + BLOCK).collect();
        let done = |this: &mut Self, report: &mut Sweep, path: Path| {
            report.path = Some(path);
            report.ms_to_connect = Some(began.elapsed().as_millis() as u64);
            for _ in 0..3 {
                this.send(path.peer, Kind::Confirm, 0);
            }
            this.warp.pump();
        };
        let mut handle = |this: &mut Self, report: &mut Sweep| -> Option<Path> {
            while let Some((src, data)) = this.warp.recv() {
                let Some(p) = decode(this.token, &data) else {
                    continue;
                };
                if p.from == this.me || !this.is_peer(src) {
                    continue;
                }
                heard.insert(src.port());
                report.ports_heard_from = heard.len();
                match p.kind {
                    Kind::Probe => {
                        report.probes_received += 1;
                        let seq = rand::random();
                        pending.insert(seq, src);
                        this.send(src, Kind::Challenge, seq);
                    }
                    Kind::Challenge => this.send(src, Kind::Answer, p.seq),
                    Kind::Answer if pending.get(&p.seq) == Some(&src) => {
                        return Some(Path {
                            peer: src,
                            mine: p.dst,
                        });
                    }
                    Kind::Confirm => {
                        return Some(Path {
                            peer: src,
                            mine: p.dst,
                        });
                    }
                    _ => {}
                }
            }
            None
        };
        for _ in 0..passes {
            ports.shuffle(&mut rand::rng());
            for (i, port) in ports.clone().into_iter().enumerate() {
                self.send(SocketAddrV4::new(self.peer_ip, port), Kind::Probe, 0);
                report.probes_sent += 1;
                if i % 16 == 15 {
                    self.warp.pump();
                    if let Some(path) = handle(self, &mut report) {
                        done(self, &mut report, path);
                        return report;
                    }
                }
            }
            let pause = Instant::now() + Duration::from_millis(300);
            while Instant::now() < pause {
                self.warp.pump();
                if let Some(path) = handle(self, &mut report) {
                    done(self, &mut report, path);
                    return report;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let deadline = Instant::now() + listen;
        while Instant::now() < deadline {
            self.warp.pump();
            if let Some(path) = handle(self, &mut report) {
                done(self, &mut report, path);
                return report;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        report
    }

    /// Pings over the path every two seconds for `hold`, answering the
    /// other side's pings too. Returns (pings sent, pongs back, round trips).
    pub fn hold(&mut self, path: Path, hold: Duration) -> (u32, u32, Vec<f64>) {
        let end = Instant::now() + hold;
        let mut sent: HashMap<u32, Instant> = HashMap::new();
        let mut rtts = Vec::new();
        let mut seq = 0u32;
        let mut next = Instant::now();
        while Instant::now() < end {
            if Instant::now() >= next {
                seq += 1;
                sent.insert(seq, Instant::now());
                self.send(path.peer, Kind::Ping, seq);
                next += Duration::from_secs(2);
            }
            self.warp.pump();
            while let Some((src, data)) = self.warp.recv() {
                let Some(p) = decode(self.token, &data) else {
                    continue;
                };
                if src != path.peer || p.from == self.me {
                    continue;
                }
                match p.kind {
                    Kind::Ping => self.send(src, Kind::Pong, p.seq),
                    Kind::Pong => {
                        if let Some(at) = sent.remove(&p.seq) {
                            rtts.push(at.elapsed().as_secs_f64() * 1000.0);
                        }
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        (seq, rtts.len() as u32, rtts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_round_trip_and_need_the_token() {
        let p = Packet {
            kind: Kind::Answer,
            from: 1,
            dst: 41_700,
            seq: 99,
        };
        let bytes = encode(7, &p);
        let back = decode(7, &bytes).unwrap();
        assert_eq!(
            (back.kind, back.from, back.dst, back.seq),
            (Kind::Answer, 1, 41_700, 99)
        );
        assert!(decode(8, &bytes).is_none());
    }
}
