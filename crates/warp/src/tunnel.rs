//! A WARP tunnel that lives entirely in this process.
//!
//! boringtun speaks WireGuard to Cloudflare over an ordinary UDP socket.
//! smoltcp is the IP stack on the inside: it turns "send these bytes to that
//! address and port" into IPv4/UDP packets, which boringtun encrypts, and it
//! turns the packets boringtun decrypts back into datagrams. Nothing is
//! installed, no TUN device is opened, and no root is needed.

use crate::register::Identity;
use anyhow::{Context, Result, bail};
use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::socket::udp;
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address};
use std::collections::VecDeque;
use std::net::{SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

/// WARP's tunnel MTU.
const MTU: usize = 1280;
/// Room for a whole sweep's worth of datagrams in each direction.
const SLOTS: usize = 4096;

/// Packets waiting between smoltcp and boringtun.
#[derive(Default)]
struct Queues {
    inbound: VecDeque<Vec<u8>>,
    outbound: VecDeque<Vec<u8>>,
}

struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);

impl phy::RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl phy::TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut packet = vec![0; len];
        let r = f(&mut packet);
        self.0.push_back(packet);
        r
    }
}

impl Device for Queues {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _: SmolInstant) -> Option<(Rx, Tx<'_>)> {
        let packet = self.inbound.pop_front()?;
        Some((Rx(packet), Tx(&mut self.outbound)))
    }

    fn transmit(&mut self, _: SmolInstant) -> Option<Tx<'_>> {
        Some(Tx(&mut self.outbound))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = MTU;
        caps
    }
}

/// One WARP connection with one or more UDP sockets on the inside.
///
/// Sockets are numbered from 0 in the order they were opened.
pub struct Warp {
    outer: UdpSocket,
    tunn: Tunn,
    queues: Queues,
    iface: Interface,
    sockets: SocketSet<'static>,
    udp: Vec<SocketHandle>,
    epoch: Instant,
    scratch: Vec<u8>,
    /// Packets lost because boringtun refused them (logged in totals).
    pub dropped: u64,
}

impl Warp {
    /// Brings the tunnel up and waits for the WireGuard handshake.
    pub fn connect(identity: &Identity) -> Result<Self> {
        let server: SocketAddr = identity
            .endpoint
            .to_socket_addrs()
            .context("resolving the WARP endpoint")?
            .find(SocketAddr::is_ipv4)
            .context("the WARP endpoint has no IPv4 address")?;
        let outer = UdpSocket::bind("0.0.0.0:0")?;
        outer.connect(server)?;
        outer.set_nonblocking(true)?;
        let tunn = Tunn::new(
            StaticSecret::from(identity.private),
            PublicKey::from(identity.server_public),
            None,
            Some(25),
            rand::random(),
            None,
        );
        let mut queues = Queues::default();
        let epoch = Instant::now();
        let mut iface = Interface::new(
            Config::new(HardwareAddress::Ip),
            &mut queues,
            SmolInstant::from_millis(0),
        );
        let a = identity.address.octets();
        iface.update_ip_addrs(|addrs| {
            addrs
                .push(IpCidr::new(IpAddress::v4(a[0], a[1], a[2], a[3]), 32))
                .expect("one address fits");
        });
        // With no link layer the gateway is never contacted; any address will do.
        iface
            .routes_mut()
            .add_default_ipv4_route(Ipv4Address::new(172, 16, 0, 1))
            .expect("one route fits");
        let mut warp = Self {
            outer,
            tunn,
            queues,
            iface,
            sockets: SocketSet::new(Vec::new()),
            udp: Vec::new(),
            epoch,
            scratch: vec![0; 65_536],
            dropped: 0,
        };
        warp.open_socket();
        warp.handshake()?;
        Ok(warp)
    }

    fn handshake(&mut self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut next_try = Instant::now();
        while Instant::now() < deadline {
            if Instant::now() >= next_try {
                if let TunnResult::WriteToNetwork(p) = self
                    .tunn
                    .format_handshake_initiation(&mut self.scratch, true)
                {
                    let _ = self.outer.send(p);
                }
                next_try = Instant::now() + Duration::from_secs(3);
            }
            self.pump();
            if self.tunn.stats().0.is_some() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        bail!("no WireGuard handshake with WARP within 20 s")
    }

    /// Closes every inner socket and opens one fresh one on a new local
    /// port, so the next attempt starts with fresh NAT mappings.
    pub fn rebind(&mut self) -> u16 {
        for handle in self.udp.drain(..) {
            self.sockets.remove(handle);
        }
        let sock = self.open_socket();
        self.local_port(sock)
    }

    /// Opens one more inner socket on a port no other socket uses, and
    /// returns its number.
    pub fn open_socket(&mut self) -> usize {
        let taken: Vec<u16> = (0..self.udp.len()).map(|i| self.local_port(i)).collect();
        let mut socket = new_socket();
        while taken.contains(&socket.endpoint().port) {
            socket = new_socket();
        }
        self.udp.push(self.sockets.add(socket));
        self.udp.len() - 1
    }

    pub fn local_port(&self, sock: usize) -> u16 {
        self.sockets
            .get::<udp::Socket>(self.udp[sock])
            .endpoint()
            .port
    }

    /// Moves packets in both directions until nothing is left to do.
    pub fn pump(&mut self) {
        let mut datagram = vec![0u8; 2048];
        // Network to tunnel.
        while let Ok(n) = self.outer.recv(&mut datagram) {
            let mut input: &[u8] = &datagram[..n];
            loop {
                match self.tunn.decapsulate(None, input, &mut self.scratch) {
                    TunnResult::WriteToNetwork(p) => {
                        let _ = self.outer.send(p);
                        // A handshake reply may have queued data packets.
                        input = &[];
                        continue;
                    }
                    TunnResult::WriteToTunnelV4(p, _) => {
                        self.queues.inbound.push_back(p.to_vec());
                    }
                    TunnResult::WriteToTunnelV6(..) => {}
                    TunnResult::Err(_) => self.dropped += 1,
                    TunnResult::Done => {}
                }
                break;
            }
        }
        // Inner stack.
        let now = SmolInstant::from_millis(self.epoch.elapsed().as_millis() as i64);
        self.iface.poll(now, &mut self.queues, &mut self.sockets);
        // Tunnel to network.
        while let Some(packet) = self.queues.outbound.pop_front() {
            match self.tunn.encapsulate(&packet, &mut self.scratch) {
                TunnResult::WriteToNetwork(p) => {
                    let _ = self.outer.send(p);
                }
                TunnResult::Err(_) => self.dropped += 1,
                _ => {}
            }
        }
        // Keepalives and rekeying.
        if let TunnResult::WriteToNetwork(p) = self.tunn.update_timers(&mut self.scratch) {
            let _ = self.outer.send(p);
        }
    }

    /// Queues one datagram to `to` from socket 0.
    pub fn send(&mut self, to: SocketAddrV4, data: &[u8]) -> Result<()> {
        self.send_on(0, to, data)
    }

    /// Queues one datagram to `to` from socket `sock`.
    pub fn send_on(&mut self, sock: usize, to: SocketAddrV4, data: &[u8]) -> Result<()> {
        let endpoint = IpEndpoint::new(IpAddress::Ipv4(*to.ip()), to.port());
        for _ in 0..3 {
            let socket = self.sockets.get_mut::<udp::Socket>(self.udp[sock]);
            match socket.send_slice(data, endpoint) {
                Ok(()) => return Ok(()),
                Err(udp::SendError::BufferFull) => self.pump(),
                Err(e) => bail!("could not queue a datagram: {e}"),
            }
        }
        bail!("the inner send buffer stayed full")
    }

    /// The next datagram that arrived on socket 0, if any.
    pub fn recv(&mut self) -> Option<(SocketAddrV4, Vec<u8>)> {
        self.recv_on(0)
    }

    /// The next datagram that arrived on socket `sock`, if any.
    pub fn recv_on(&mut self, sock: usize) -> Option<(SocketAddrV4, Vec<u8>)> {
        let socket = self.sockets.get_mut::<udp::Socket>(self.udp[sock]);
        let mut buf = vec![0u8; MTU];
        let (n, meta) = socket.recv_slice(&mut buf).ok()?;
        buf.truncate(n);
        // Only IPv4 is compiled in, so every address is IPv4.
        let IpAddress::Ipv4(ip) = meta.endpoint.addr;
        Some((SocketAddrV4::new(ip, meta.endpoint.port), buf))
    }

    /// Pumps for up to `wait`, returning as soon as a datagram arrives on
    /// socket `sock`.
    pub fn recv_timeout(&mut self, sock: usize, wait: Duration) -> Option<(SocketAddrV4, Vec<u8>)> {
        let deadline = Instant::now() + wait;
        loop {
            self.pump();
            if let Some(got) = self.recv_on(sock) {
                return Some(got);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

fn new_socket() -> udp::Socket<'static> {
    let buffer = || {
        udp::PacketBuffer::new(
            vec![udp::PacketMetadata::EMPTY; SLOTS],
            vec![0u8; SLOTS * 128],
        )
    };
    let mut socket = udp::Socket::new(buffer(), buffer());
    let port = 20_000 + rand::random::<u16>() % 40_000;
    socket.bind(port).expect("a fresh socket binds");
    socket
}
