//! The join proxy: how a friend's Minecraft reaches a server shared through
//! a Cloudflare tunnel.
//!
//! The friend pastes the host's share code into Baleya (see
//! [`JoinTarget`]) and joins `localhost:35565` in Minecraft. Baleya maps the
//! code to `code.trycloudflare.com`, opens TLS to it, and asks for a
//! WebSocket upgrade. Once Cloudflare answers `101`, both sides send raw
//! Minecraft bytes: Cloudflare forwards them without checking for WebSocket
//! framing, and the other end is Baleya too ([`crate::net::tunnel`]).
//!
//! `localhost` is answered by the computer itself, never by the router, so
//! this works on networks whose routers block public names that point to
//! 127.0.0.1 (DNS rebinding protection).
//!
//! The proxy still reads the game's first packet ([`crate::net::handshake`]), to
//! know how to answer it: when something goes wrong, the friend sees why in
//! Minecraft itself, as the kick message when joining or as the server's
//! description in the server list.

pub use crate::ids::TunnelHost;
use crate::net::handshake::{self, Kind, Parsed};
use crate::realm::hostlock::{self, Holder, HostState, Timing};
use crate::realm::store::SharedStore;
use anyhow::Result;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The port friends join on: `localhost:35565`. Not Minecraft's usual 25565,
/// so it is never mistaken for, or blocked by, a real server.
pub const PROXY_PORT: u16 = 35565;

/// Where the proxy leads.
#[derive(Clone, Default)]
pub enum Destination {
    /// Nowhere yet.
    #[default]
    Nothing,
    /// A Cloudflare tunnel, such as `big-red-fox.trycloudflare.com`.
    Tunnel(TunnelHost),
    /// A server on this computer (a realm you host): no Cloudflare.
    Local(u16),
    /// A realm: whoever hosts it now, read from its lock on each join.
    Realm { name: String, store: SharedStore },
}

impl std::fmt::Debug for Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Destination::Nothing => write!(f, "Nothing"),
            Destination::Tunnel(host) => write!(f, "Tunnel({host})"),
            Destination::Local(port) => write!(f, "Local({port})"),
            Destination::Realm { name, .. } => write!(f, "Realm({name})"),
        }
    }
}

/// Which server the proxy leads to. Cheap to clone; every clone sees
/// changes.
#[derive(Clone, Default)]
pub struct JoinTarget(Arc<RwLock<Destination>>);

impl JoinTarget {
    /// Points the proxy at a share code (or a pasted tunnel link). Returns
    /// false, and changes nothing, when it is not one.
    pub fn set(&self, code: &str) -> bool {
        match TunnelHost::parse(code) {
            Some(host) => {
                self.point(Destination::Tunnel(host));
                true
            }
            None => false,
        }
    }

    pub fn point(&self, destination: Destination) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = destination;
    }

    pub fn clear(&self) {
        self.point(Destination::Nothing);
    }

    pub fn destination(&self) -> Destination {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The tunnel, when it points at one directly.
    pub fn get(&self) -> Option<TunnelHost> {
        match self.destination() {
            Destination::Tunnel(host) => Some(host),
            _ => None,
        }
    }
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Why a friend could not join, worded for the friend.
#[derive(Debug)]
enum JoinError {
    NoTarget,
    NobodyHosting(String),
    Starting(String),
    Saving(String),
    LocalNotAnswering,
    HostUnreachable(String),
    Offline,
    ServerNotAnswering,
    Unreachable(String),
    /// This computer has no route to one of Cloudflare's addresses, such as
    /// an IPv6 one on a network without IPv6.
    NoRoute(String),
    Unexpected(String),
}

impl JoinError {
    fn message(&self) -> String {
        match self {
            JoinError::NoTarget => "Baleya does not know whose server to join yet. \
                 Paste your friend's share code into Join a friend in Baleya, then try \
                 again."
                .into(),
            JoinError::NobodyHosting(realm) => format!(
                "Nobody is hosting {realm} right now. Open Baleya and click Host to host it."
            ),
            JoinError::Starting(host) => {
                format!("{host} is starting the server. Try again in a moment.")
            }
            JoinError::Saving(host) => format!(
                "{host} stopped hosting and is saving the world. When it is saved, \
                 anyone can click Host in Baleya."
            ),
            JoinError::HostUnreachable(host) => format!(
                "{host} is hosting, but their connection is not ready. Try again in a moment."
            ),
            JoinError::LocalNotAnswering => "Your server is not running yet. Wait for it \
                 to start, then try again."
                .into(),
            JoinError::Offline => "Your friend's server is not online, or the share code \
                 is wrong. If it just started, wait half a minute and try again. The code \
                 changes each time the server starts, so ask for the current one."
                .into(),
            JoinError::ServerNotAnswering => "Your friend's Baleya is online, but its \
                 Minecraft server did not answer. It may still be starting: try again \
                 in a moment."
                .into(),
            JoinError::Unreachable(detail) | JoinError::NoRoute(detail) => {
                format!("Could not reach Cloudflare ({detail}). Check your internet connection.")
            }
            JoinError::Unexpected(detail) => {
                format!("Could not connect to your friend's server: {detail}")
            }
        }
    }
}

/// Serves friends joining the shared server `target` points to, until the
/// listener fails.
pub async fn serve(listener: TcpListener, target: JoinTarget) -> Result<()> {
    crate::net::tunnel::install_crypto_provider();
    let tls = Arc::new(tls_config());
    loop {
        let (socket, _) = listener.accept().await?;
        let target = target.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            if let Err(error) = handle(socket, target, tls).await {
                tracing::debug!("join proxy connection ended: {error:#}");
            }
        });
    }
}

async fn handle(
    mut client: TcpStream,
    target: JoinTarget,
    tls: Arc<rustls::ClientConfig>,
) -> Result<()> {
    client.set_nodelay(true)?;
    let mut buf = Vec::with_capacity(512);
    let parsed = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_handshake(&mut client, &mut buf))
        .await
        .unwrap_or(Ok(Parsed::Invalid))?;
    let kind = match parsed {
        Parsed::Host(_, kind) | Parsed::NoHost(kind) => kind,
        Parsed::Incomplete | Parsed::Invalid => return Ok(()),
    };
    let (host, hosted_by) = match target.destination() {
        Destination::Nothing => return refuse(&mut client, kind, &buf, &JoinError::NoTarget).await,
        Destination::Tunnel(host) => (host, None),
        Destination::Local(port) => return to_local(client, kind, &buf, port).await,
        Destination::Realm { name, store } => match realm_host(&name, &store).await {
            Ok(found) => found,
            Err(error) => return refuse(&mut client, kind, &buf, &error).await,
        },
    };

    let (mut upstream, leftover) = match open_tunnel(&host, tls).await {
        Ok(opened) => opened,
        Err(JoinError::Offline | JoinError::ServerNotAnswering) if hosted_by.is_some() => {
            let error = JoinError::HostUnreachable(hosted_by.unwrap_or_default());
            return refuse(&mut client, kind, &buf, &error).await;
        }
        Err(error) => return refuse(&mut client, kind, &buf, &error).await,
    };
    // The handshake goes first, exactly as the game sent it.
    upstream.write_all(&buf).await?;
    if !leftover.is_empty() {
        client.write_all(&leftover).await?;
    }
    tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
    Ok(())
}

/// Joins a server on this computer.
async fn to_local(mut client: TcpStream, kind: Kind, buf: &[u8], port: u16) -> Result<()> {
    let Ok(mut server) = TcpStream::connect(("127.0.0.1", port)).await else {
        return refuse(&mut client, kind, buf, &JoinError::LocalNotAnswering).await;
    };
    server.set_nodelay(true).ok();
    server.write_all(buf).await?;
    tokio::io::copy_bidirectional(&mut client, &mut server).await?;
    Ok(())
}

/// The tunnel of whoever hosts a realm now. Asked again on each join, so
/// players follow the realm from host to host.
async fn realm_host(
    realm: &str,
    store: &SharedStore,
) -> Result<(TunnelHost, Option<String>), JoinError> {
    let holder = hostlock::holder(store, Timing::default())
        .await
        .map_err(|e| JoinError::Unexpected(format!("{e:#}")))?;
    match holder {
        Holder::Nobody { .. } => Err(JoinError::NobodyHosting(realm.to_string())),
        Holder::Host { lock, heartbeat } => match heartbeat.map(|beat| beat.state) {
            Some(HostState::Running { tunnel }) => Ok((tunnel, Some(lock.name))),
            Some(HostState::Saving) => Err(JoinError::Saving(lock.name)),
            Some(HostState::Released) => Err(JoinError::NobodyHosting(realm.to_string())),
            Some(HostState::Starting) | None => Err(JoinError::Starting(lock.name)),
        },
    }
}

async fn read_handshake(client: &mut TcpStream, buf: &mut Vec<u8>) -> Result<Parsed> {
    let mut chunk = [0u8; 512];
    loop {
        match handshake::parse(buf) {
            Parsed::Incomplete if buf.len() < handshake::MAX_HANDSHAKE => {}
            Parsed::Incomplete => return Ok(Parsed::Invalid),
            done => return Ok(done),
        }
        let n = client.read(&mut chunk).await?;
        if n == 0 {
            return Ok(Parsed::Incomplete);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

// ---------------------------------------------------------------------------
// The tunnel side
// ---------------------------------------------------------------------------

type Upstream = tokio_rustls::client::TlsStream<TcpStream>;

fn tls_config() -> rustls::ClientConfig {
    use rustls_platform_verifier::BuilderVerifierExt as _;
    // Name the crypto backend: two are linked in (reqwest's and libcfd's).
    let builder = || {
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("aws-lc supports the default TLS versions")
    };
    // Trust what the operating system trusts, like a browser: this includes
    // certificates that company networks and antivirus programs add to
    // inspect HTTPS. Fall back to the built-in list.
    let mut config = match builder().with_platform_verifier() {
        Ok(builder) => builder.with_no_client_auth(),
        Err(error) => {
            tracing::warn!("using built-in certificates: {error}");
            builder()
                .with_root_certificates(rustls::RootCertStore {
                    roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
                })
                .with_no_client_auth()
        }
    };
    // An upgrade needs HTTP/1.1.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

/// Connects to the tunnel and asks for the upgrade. Returns the stream and
/// any bytes that arrived after the response headers.
async fn open_tunnel(
    host: &TunnelHost,
    tls: Arc<rustls::ClientConfig>,
) -> Result<(Upstream, Vec<u8>), JoinError> {
    // Every quick tunnel is served from the same Cloudflare addresses as
    // trycloudflare.com, which picks the tunnel by the TLS name and the Host
    // header. So connect there instead of looking up the tunnel's own name:
    // that name only exists once the host has connected, and a lookup made a
    // moment too early is cached as "no such name" for a minute or more.
    // Cloudflare's answer to the request then says whether the tunnel is up.
    let addresses = edge_addresses().await?;
    open_tunnel_at(host, tls, &addresses).await
}

/// The addresses of Cloudflare's edge for quick tunnels.
async fn edge_addresses() -> Result<Vec<std::net::SocketAddr>, JoinError> {
    let dns_name = &TunnelHost::SUFFIX[1..];
    let addresses: Vec<std::net::SocketAddr> = tokio::net::lookup_host((dns_name, 443))
        .await
        .map_err(|e| JoinError::Unreachable(e.to_string()))?
        .collect();
    if addresses.is_empty() {
        return Err(JoinError::Unreachable(format!("{dns_name} has no address")));
    }
    Ok(addresses)
}

/// A secure connection to Cloudflare, through the first of `addresses`
/// that answers, for the tunnel `host`.
async fn connect_edge(
    host: &TunnelHost,
    tls: Arc<rustls::ClientConfig>,
    addresses: &[std::net::SocketAddr],
) -> Result<Upstream, JoinError> {
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addresses))
        .await
        .map_err(|_| JoinError::Unreachable("timed out".into()))?
        .map_err(|e| JoinError::NoRoute(e.to_string()))?;
    tcp.set_nodelay(true).ok();
    let name = rustls::pki_types::ServerName::try_from(host.as_str().to_string())
        .map_err(|e| JoinError::Unexpected(e.to_string()))?;
    tokio_rustls::TlsConnector::from(tls)
        .connect(name, tcp)
        .await
        .map_err(|e| JoinError::Unreachable(format!("secure connection failed: {e}")))
}

/// Like [`open_tunnel`], through the first of `addresses` that answers.
async fn open_tunnel_at(
    host: &TunnelHost,
    tls: Arc<rustls::ClientConfig>,
    addresses: &[std::net::SocketAddr],
) -> Result<(Upstream, Vec<u8>), JoinError> {
    let mut stream = connect_edge(host, tls, addresses).await?;

    let request = format!(
        "GET / HTTP/1.1\r\nHost: {host}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: QmFsZXlhIGpvaW4gcHJveHk=\r\n\
         User-Agent: Baleya\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|e| JoinError::Unreachable(e.to_string()))?;

    let (status, leftover) = tokio::time::timeout(CONNECT_TIMEOUT, read_response(&mut stream))
        .await
        .map_err(|_| JoinError::Unreachable("Cloudflare did not answer".into()))?
        .map_err(|e| JoinError::Unreachable(e.to_string()))?;
    match status {
        101 => Ok((stream, leftover)),
        // Cloudflare answers 404 or 530 (error 1033) for a tunnel that is
        // not connected, which includes an old address.
        404 | 530 => Err(JoinError::Offline),
        // The tunnel is up but the server behind it refused the connection.
        502..=504 => Err(JoinError::ServerNotAnswering),
        other => Err(JoinError::Unexpected(format!(
            "Cloudflare answered {other}"
        ))),
    }
}

/// Checks that friends can reach the server behind `host`, the way they
/// will: through each of Cloudflare's edge addresses. The host's end of the
/// tunnel accepts the upgrade only once it has connected to the server, so
/// a `101` answer means the whole path works. A new quick tunnel registers
/// in seconds, but Cloudflare's edges learn its route over the next minute
/// or two, unevenly; until then some friends would be told it is not
/// online. The host says it is running only after this passes a few times
/// in a row.
pub async fn probe(host: &TunnelHost) -> Result<(), String> {
    let tls = shared_tls();
    through_each_edge(|address| {
        let tls = tls.clone();
        async move {
            let (mut upstream, _) = open_tunnel_at(host, tls, &[address])
                .await
                .map_err(Fail::from)?;
            let _ = upstream.shutdown().await;
            Ok(())
        }
    })
    .await
}

/// Checks that Cloudflare routes `host` to this computer, through each of
/// its edge addresses, with no server behind the tunnel needed: a plain web
/// request that only Baleya's end of the tunnel answers with `200`.
/// Cloudflare answers `530` for a tunnel it does not route yet.
pub async fn reaches(host: &TunnelHost) -> Result<(), String> {
    let tls = shared_tls();
    through_each_edge(|address| {
        let tls = tls.clone();
        async move {
            let mut stream = connect_edge(host, tls, &[address])
                .await
                .map_err(Fail::from)?;
            let request = format!(
                "GET / HTTP/1.1\r\nHost: {host}\r\nUser-Agent: Baleya\r\nConnection: close\r\n\r\n"
            );
            stream
                .write_all(request.as_bytes())
                .await
                .map_err(|e| Fail::Failed(e.to_string()))?;
            let (status, _) = tokio::time::timeout(CONNECT_TIMEOUT, read_response(&mut stream))
                .await
                .map_err(|_| Fail::Failed("Cloudflare did not answer".into()))?
                .map_err(|e| Fail::Failed(e.to_string()))?;
            let _ = stream.shutdown().await;
            match status {
                200 => Ok(()),
                404 | 530 => Err(Fail::Failed(
                    "Cloudflare does not route the tunnel yet".into(),
                )),
                other => Err(Fail::Failed(format!("Cloudflare answered {other}"))),
            }
        }
    })
    .await
}

/// Why a check through one edge address failed.
enum Fail {
    /// This computer cannot connect to the address at all.
    NoRoute(String),
    Failed(String),
}

impl From<JoinError> for Fail {
    fn from(error: JoinError) -> Self {
        match error {
            JoinError::NoRoute(why) => Fail::NoRoute(why),
            other => Fail::Failed(other.message()),
        }
    }
}

/// Runs `check` through each of Cloudflare's edge addresses. A friend's
/// join takes the first address that answers, so an address this computer
/// cannot connect to at all, such as an IPv6 one on a network without IPv6,
/// is skipped; every other one must pass, and at least one must.
async fn through_each_edge<F, Fut>(check: F) -> Result<(), String>
where
    F: Fn(std::net::SocketAddr) -> Fut,
    Fut: std::future::Future<Output = Result<(), Fail>>,
{
    let addresses = edge_addresses().await.map_err(|e| e.message())?;
    let mut no_route = None;
    let mut passed = false;
    for address in addresses {
        match check(address).await {
            Ok(()) => passed = true,
            Err(Fail::NoRoute(why)) => no_route = Some(format!("{address}: {why}")),
            Err(Fail::Failed(why)) => return Err(format!("{address}: {why}")),
        }
    }
    match no_route {
        Some(why) if !passed => Err(JoinError::Unreachable(why).message()),
        _ => Ok(()),
    }
}

fn shared_tls() -> Arc<rustls::ClientConfig> {
    crate::net::tunnel::install_crypto_provider();
    static TLS: std::sync::OnceLock<Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    TLS.get_or_init(|| Arc::new(tls_config())).clone()
}

/// Reads HTTP response headers. Returns the status code and the bytes after
/// the headers.
async fn read_response(stream: &mut (impl AsyncRead + Unpin)) -> std::io::Result<(u16, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]);
            let status = head
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or(0);
            return Ok((status, buf[end + 4..].to_vec()));
        }
        if buf.len() > 16 * 1024 {
            return Err(std::io::Error::other("response headers too long"));
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(std::io::Error::other("connection closed"));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

// ---------------------------------------------------------------------------
// Telling the friend what went wrong
// ---------------------------------------------------------------------------

/// Answers the client with `error` in the form its version shows.
async fn refuse(
    client: &mut TcpStream,
    kind: Kind,
    received: &[u8],
    error: &JoinError,
) -> Result<()> {
    let message = error.message();
    match kind {
        Kind::Login => client.write_all(&login_disconnect(&message)).await?,
        Kind::LegacyLogin => client.write_all(&legacy_kick(&message)).await?,
        Kind::LegacyPing => {
            // Shown as the server's description, with version "Baleya".
            let text = format!("§1\0127\0Baleya\0{message}\00\00");
            client.write_all(&legacy_kick(&text)).await?;
        }
        Kind::Status => answer_status(client, received, &message).await?,
    }
    client.flush().await?;
    hang_up(client).await;
    Ok(())
}

/// Closes a connection so the other side reads everything sent first.
/// Closing with the game's next packet unread would reset the connection,
/// and Windows throws away unread data on a reset: the player would see
/// "Connection reset" instead of the message. So say we are done, then read
/// until the game hangs up, for at most a few seconds.
async fn hang_up(client: &mut TcpStream) {
    let _ = client.shutdown().await;
    let mut sink = [0u8; 1024];
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while matches!(client.read(&mut sink).await, Ok(n) if n > 0) {}
    })
    .await;
}

/// Shows `message` as the server's description in the server list, then
/// answers the client's ping so the entry does not show an error.
async fn answer_status(client: &mut TcpStream, received: &[u8], message: &str) -> Result<()> {
    let status = serde_json::json!({
        "version": { "name": "Baleya", "protocol": -1 },
        "players": { "max": 0, "online": 0 },
        "description": { "text": message },
    })
    .to_string();
    client.write_all(&frame(0x00, &mc_string(&status))).await?;

    // Wait for the ping (id 0x01, a long) and send it back.
    let mut buf = received.to_vec();
    let mut chunk = [0u8; 256];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(payload) = find_ping(&buf) {
            client.write_all(&frame(0x01, &payload)).await?;
            break;
        }
        let read = tokio::time::timeout_at(deadline, client.read(&mut chunk)).await;
        match read {
            Ok(Ok(n)) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => break,
        }
    }
    client.flush().await?;
    Ok(())
}

/// Finds a ping request among the packets in `buf` and returns its payload.
fn find_ping(buf: &[u8]) -> Option<Vec<u8>> {
    let mut pos = 0;
    while pos < buf.len() {
        let (len, used) = read_varint(&buf[pos..])?;
        let start = pos + used;
        let end = start + len as usize;
        if end > buf.len() {
            return None;
        }
        if len == 9 && buf[start] == 0x01 {
            return Some(buf[start + 1..end].to_vec());
        }
        pos = end;
    }
    None
}

fn read_varint(buf: &[u8]) -> Option<(u32, usize)> {
    let mut value = 0u32;
    for (i, byte) in buf.iter().take(5).enumerate() {
        value |= ((byte & 0x7F) as u32) << (7 * i);
        if byte & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

fn write_varint(out: &mut Vec<u8>, mut value: u32) {
    loop {
        if value & !0x7F == 0 {
            out.push(value as u8);
            return;
        }
        out.push((value as u8 & 0x7F) | 0x80);
        value >>= 7;
    }
}

fn mc_string(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    write_varint(&mut out, text.len() as u32);
    out.extend_from_slice(text.as_bytes());
    out
}

/// A 1.7+ packet: length, id, data.
fn frame(id: u8, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    write_varint(&mut out, data.len() as u32 + 1);
    out.push(id);
    out.extend_from_slice(data);
    out
}

/// The login-state Disconnect packet (id 0x00), a JSON text component. Every
/// version from 1.7 on reads it this way.
fn login_disconnect(message: &str) -> Vec<u8> {
    let json = serde_json::json!({ "text": message }).to_string();
    frame(0x00, &mc_string(&json))
}

/// The pre-1.7 kick packet: `0xFF` and a UTF-16BE string.
fn legacy_kick(text: &str) -> Vec<u8> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut out = vec![0xFF];
    out.extend((units.len() as u16).to_be_bytes());
    for unit in units {
        out.extend(unit.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_share_codes() {
        let parse = |text: &str| TunnelHost::parse(text).map(|t| t.as_str().to_string());
        assert_eq!(
            TunnelHost::parse("https://big-red-fox-jumps.trycloudflare.com")
                .unwrap()
                .share_code(),
            "big-red-fox-jumps"
        );
        assert_eq!(
            parse(" Big-Red-Fox-Jumps ").as_deref(),
            Some("big-red-fox-jumps.trycloudflare.com")
        );
        assert_eq!(
            parse("https://big-red-fox.trycloudflare.com/").as_deref(),
            Some("big-red-fox.trycloudflare.com")
        );
        // Only quick tunnels: never another host.
        assert_eq!(parse("mc.hypixel.net"), None);
        assert_eq!(parse("evil.com/x.trycloudflare.com"), None);
        assert_eq!(parse("a.b.trycloudflare.com"), None);
        assert_eq!(parse(""), None);
        let target = JoinTarget::default();
        assert!(!target.set("not a code"));
        assert!(target.set("big-red-fox"));
        assert_eq!(
            target.get().map(|t| t.to_string()).as_deref(),
            Some("big-red-fox.trycloudflare.com")
        );
    }

    #[test]
    fn finds_the_ping() {
        let mut buf = frame(0x00, &[]); // status request
        buf.extend(frame(0x01, &42u64.to_be_bytes()));
        assert_eq!(find_ping(&buf), Some(42u64.to_be_bytes().to_vec()));
    }

    #[tokio::test]
    async fn follows_a_realm_from_host_to_host() {
        let dir = tempfile::tempdir().unwrap();
        let store: SharedStore = Arc::new(crate::realm::store::LocalStore::new(dir.path()));
        let message = |e: Result<(TunnelHost, Option<String>), JoinError>| match e {
            Ok((host, _)) => host.to_string(),
            Err(e) => e.message(),
        };
        let first = message(realm_host("Island", &store).await);
        assert!(first.starts_with("Nobody is hosting Island"), "{first}");

        let me = hostlock::Me {
            account: crate::ids::AccountId::new("a"),
            name: "Alex".into(),
            machine: "m".into(),
        };
        let generation = crate::ids::Generation::from(1);
        let beat = |state: HostState| {
            let store = store.clone();
            async move {
                hostlock::write_heartbeat(&store, &hostlock::Heartbeat { generation, state })
                    .await
                    .unwrap()
            }
        };
        assert!(hostlock::create(&store, &me, generation).await.unwrap());
        beat(HostState::Starting).await;
        assert!(message(realm_host("Island", &store).await).starts_with("Alex is starting"));
        beat(HostState::Running {
            tunnel: TunnelHost::parse("big-red-fox").unwrap(),
        })
        .await;
        assert_eq!(
            message(realm_host("Island", &store).await),
            "big-red-fox.trycloudflare.com"
        );
        beat(HostState::Saving).await;
        assert!(message(realm_host("Island", &store).await).contains("saving the world"));
        beat(HostState::Released).await;
        assert!(message(realm_host("Island", &store).await).starts_with("Nobody is hosting"));
    }

    #[tokio::test]
    async fn your_own_server_without_cloudflare() {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = proxy.local_addr().unwrap().port();
        let target = JoinTarget::default();
        target.point(Destination::Local(port));
        tokio::spawn(serve(proxy, target));
        // A modern status handshake, then the status request.
        let mut hello = frame(
            0x00,
            &[
                0xFF, 0x05, 9, b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't', 0x63, 0xDD,
                0x01,
            ],
        );
        hello.extend(frame(0x00, &[]));
        let mut client = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        client.write_all(&hello).await.unwrap();
        let (mut upstream, _) = server.accept().await.unwrap();
        let mut got = vec![0u8; hello.len()];
        upstream.read_exact(&mut got).await.unwrap();
        assert_eq!(got, hello, "the handshake arrives as the game sent it");
    }

    /// A turned-away player must read why. The game sends its next packet
    /// before the answer comes; if the proxy closed with that packet
    /// unread, the system would reset the connection, and Windows throws
    /// away the message with it.
    #[tokio::test]
    async fn a_turned_away_player_reads_why() {
        let dir = tempfile::tempdir().unwrap();
        let store: SharedStore = Arc::new(crate::realm::store::LocalStore::new(dir.path()));
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = proxy.local_addr().unwrap().port();
        let target = JoinTarget::default();
        target.point(Destination::Realm {
            name: "Island".into(),
            store,
        });
        tokio::spawn(serve(proxy, target));

        let mut client = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        // A modern login handshake, then, a moment later, Login Start.
        client
            .write_all(&frame(
                0x00,
                &[
                    0xFF, 0x05, 9, b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't', 0x63,
                    0xDD, 0x02,
                ],
            ))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut login = mc_string("Builder");
        login.extend([0u8; 16]);
        client.write_all(&frame(0x00, &login)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;

        let mut answer = Vec::new();
        client
            .read_to_end(&mut answer)
            .await
            .expect("the proxy closes cleanly, without a reset");
        assert!(String::from_utf8_lossy(&answer).contains("Nobody is hosting Island"));
        // The proxy still reads what the game sends: no reset. (Linux keeps
        // the message even after a reset, so look for the reset itself:
        // writing to a reset connection fails.)
        for _ in 0..3 {
            client
                .write_all(b"more")
                .await
                .expect("the proxy did not reset the connection");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    #[test]
    fn kick_packets() {
        assert_eq!(legacy_kick("Hi"), vec![0xFF, 0, 2, 0, b'H', 0, b'i']);
        let packet = login_disconnect("x");
        assert_eq!(packet[1], 0x00);
        assert!(String::from_utf8_lossy(&packet).contains(r#"{"text":"x"}"#));
    }
}
