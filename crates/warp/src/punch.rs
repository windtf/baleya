//! The sweep: both peers send to every port of the other's block at once,
//! then prove a two-way path before they trust it.
//!
//! The sweep is paced: after each port it waits a moment for answers, as the
//! phone script that first worked did. Any packet with the right token is
//! answered, wherever it came from; packets from outside the peer's STUN IP
//! and block are counted and sampled, because they would mean the peer's
//! mapping toward us is not where STUN said.
//!
//! Each side is an "agent": one inner socket with its own sender number.
//! Two runners have one agent each. The one-runner control has two agents on
//! one tunnel, aimed at their shared public block, like the phone script.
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
use std::collections::{HashMap, HashSet};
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

/// How long the sweep waits for answers after each port.
const PACE: Duration = Duration::from_millis(20);
/// How many stray packets a report keeps as samples.
const SAMPLES: usize = 20;

/// A verified two-way path.
#[derive(Clone, Copy, Debug)]
pub struct Path {
    /// Which of our agents owns the path.
    pub agent: usize,
    /// Where the other side's packets come from, and where ours go.
    pub peer: SocketAddrV4,
    /// Our public port as the other side sees it.
    pub mine: u16,
}

/// What one sweep did.
#[derive(Debug, Default)]
pub struct Sweep {
    pub path: Option<Path>,
    pub ms_to_connect: Option<u64>,
    pub probes_sent: u32,
    pub probes_received: u32,
    /// Distinct source ports of token packets from the other side.
    pub ports_heard_from: usize,
    /// Packets an agent got back from itself.
    pub self_hits: u32,
    /// Token packets from outside the peer's STUN IP and block.
    pub strangers: u32,
    pub stranger_samples: Vec<String>,
}

/// One inner socket and the sender number it uses.
#[derive(Clone, Copy, Debug)]
pub struct Agent {
    pub sock: usize,
    pub me: u8,
}

/// This side of the sweep.
pub struct Punch<'a> {
    pub warp: &'a mut Warp,
    pub agents: Vec<Agent>,
    pub token: u64,
    pub peer_ip: Ipv4Addr,
    pub peer_block: u16,
}

#[derive(Default)]
struct State {
    report: Sweep,
    /// Challenges we sent: (agent, number) -> where we sent it.
    pending: HashMap<(usize, u32), SocketAddrV4>,
    heard: HashSet<u16>,
}

impl Punch<'_> {
    fn send(&mut self, agent: usize, to: SocketAddrV4, kind: Kind, seq: u32) {
        let Agent { sock, me } = self.agents[agent];
        let packet = encode(
            self.token,
            &Packet {
                kind,
                from: me,
                dst: to.port(),
                seq,
            },
        );
        let _ = self.warp.send_on(sock, to, &packet);
    }

    fn is_peer(&self, src: SocketAddrV4) -> bool {
        *src.ip() == self.peer_ip && block_of(src.port()) == self.peer_block
    }

    /// Reads every waiting packet on every agent's socket and answers it.
    fn handle(&mut self, st: &mut State) -> Option<Path> {
        for agent in 0..self.agents.len() {
            let Agent { sock, me } = self.agents[agent];
            while let Some((src, data)) = self.warp.recv_on(sock) {
                let Some(p) = decode(self.token, &data) else {
                    continue;
                };
                if p.from == me {
                    st.report.self_hits += 1;
                    continue;
                }
                if self.is_peer(src) {
                    st.heard.insert(src.port());
                    st.report.ports_heard_from = st.heard.len();
                } else {
                    st.report.strangers += 1;
                    if st.report.stranger_samples.len() < SAMPLES {
                        st.report.stranger_samples.push(format!(
                            "{src} -> our port {} ({:?} from {})",
                            p.dst, p.kind, p.from
                        ));
                    }
                }
                match p.kind {
                    Kind::Probe => {
                        st.report.probes_received += 1;
                        let seq = rand::random();
                        st.pending.insert((agent, seq), src);
                        self.send(agent, src, Kind::Challenge, seq);
                    }
                    Kind::Challenge => self.send(agent, src, Kind::Answer, p.seq),
                    Kind::Answer if st.pending.get(&(agent, p.seq)) == Some(&src) => {
                        return Some(Path {
                            agent,
                            peer: src,
                            mine: p.dst,
                        });
                    }
                    Kind::Confirm => {
                        return Some(Path {
                            agent,
                            peer: src,
                            mine: p.dst,
                        });
                    }
                    _ => {}
                }
            }
        }
        None
    }

    /// Pumps and answers for `wait`, stopping early on a verified path.
    fn wait(&mut self, st: &mut State, wait: Duration) -> Option<Path> {
        let end = Instant::now() + wait;
        loop {
            self.warp.pump();
            if let Some(path) = self.handle(st) {
                return Some(path);
            }
            if Instant::now() >= end {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Waits for `start_ms`, sweeps the peer's block `passes` times at
    /// `PACE` per port, and keeps listening until a path is verified or
    /// `listen` has passed.
    pub fn sweep(&mut self, start_ms: u64, passes: u32, listen: Duration) -> Sweep {
        while crate::now_ms() < start_ms {
            self.warp.pump();
            std::thread::sleep(Duration::from_millis(1));
        }
        let began = Instant::now();
        let mut st = State::default();
        let mut ports: Vec<u16> = (self.peer_block..self.peer_block + BLOCK).collect();
        let mut found = None;
        'passes: for _ in 0..passes {
            ports.shuffle(&mut rand::rng());
            for &port in &ports {
                for agent in 0..self.agents.len() {
                    self.send(agent, SocketAddrV4::new(self.peer_ip, port), Kind::Probe, 0);
                    st.report.probes_sent += 1;
                }
                found = self.wait(&mut st, PACE);
                if found.is_some() {
                    break 'passes;
                }
            }
        }
        if found.is_none() {
            found = self.wait(&mut st, listen);
        }
        if let Some(path) = found {
            st.report.path = Some(path);
            st.report.ms_to_connect = Some(began.elapsed().as_millis() as u64);
            for _ in 0..3 {
                self.send(path.agent, path.peer, Kind::Confirm, 0);
            }
            self.warp.pump();
        }
        st.report
    }

    /// Pings over the path every two seconds for `hold`, while every agent
    /// answers pings it gets. Returns (pings sent, pongs back, round trips).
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
                self.send(path.agent, path.peer, Kind::Ping, seq);
                next += Duration::from_secs(2);
            }
            self.warp.pump();
            for agent in 0..self.agents.len() {
                let Agent { sock, me } = self.agents[agent];
                while let Some((src, data)) = self.warp.recv_on(sock) {
                    let Some(p) = decode(self.token, &data) else {
                        continue;
                    };
                    if p.from == me {
                        continue;
                    }
                    match p.kind {
                        Kind::Ping => self.send(agent, src, Kind::Pong, p.seq),
                        Kind::Pong if agent == path.agent && src == path.peer => {
                            if let Some(at) = sent.remove(&p.seq) {
                                rtts.push(at.elapsed().as_secs_f64() * 1000.0);
                            }
                        }
                        _ => {}
                    }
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
