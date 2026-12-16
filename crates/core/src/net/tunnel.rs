//! Shares a running server over the internet with no port forwarding.
//!
//! Baleya opens a Cloudflare quick tunnel (a free, temporary
//! `name.trycloudflare.com` host) with [`libcfd`], which dials out to
//! Cloudflare and so passes through home routers. The host shares `name`,
//! the share code. A friend's Baleya reaches the tunnel through its
//! [join proxy](crate::net::join) and asks for a WebSocket upgrade. Baleya accepts it, connects to the Minecraft server, and from
//! then on copies raw bytes both ways. Neither end uses WebSocket framing;
//! Cloudflare forwards the bytes as they are.

use crate::ids::TunnelHost;
use crate::util::Retry;
use anyhow::{Context, Result};
use base64::Engine as _;
use libcfd::{
    Body, EdgeConnector, EdgeOptions, HttpOrigin, HttpResponder, Origin, QuickTunnel, Request,
    Response, Stream, StreamOrigin, Transport, Tunnel, WebSocketConnection, WebSocketResponder,
    websocket_accept,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::time::Duration;
use tokio::sync::{Notify, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::compat::TokioAsyncReadCompatExt;

/// What happens to a tunnel after it was created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TunnelEvent {
    /// Registered with Cloudflare. Friends can join only once Cloudflare
    /// also routes it, which can take minutes. Sent again after each
    /// reconnect.
    Connected,
    /// The tunnel stopped for good.
    Failed(String),
}

/// A running tunnel. Dropping it leaves the tunnel running; call
/// [`HostTunnel::close`].
pub struct HostTunnel {
    /// For example `big-red-fox-jumps.trycloudflare.com`.
    pub tunnel_host: TunnelHost,
    /// What friends paste into Baleya: `big-red-fox-jumps`.
    pub share_code: String,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl HostTunnel {
    /// Unregisters from Cloudflare and stops.
    pub async fn close(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), &mut self.task).await;
        self.task.abort();
    }
}

/// The port of the server a tunnel leads to, which may come later than the
/// tunnel: Cloudflare takes minutes to route a new tunnel, so a host opens
/// it before its server has started. Until the port is set, friends are
/// told the server is still starting.
#[derive(Clone, Debug, Default)]
pub struct ServerPort(Arc<AtomicU16>);

impl ServerPort {
    /// No port yet.
    pub fn later() -> Self {
        Self::default()
    }

    pub fn set(&self, port: u16) {
        self.0.store(port, Ordering::Relaxed);
    }

    /// No server again: friends are told nobody is hosting.
    fn clear(&self) {
        self.0.store(0, Ordering::Relaxed);
    }

    fn get(&self) -> Option<u16> {
        match self.0.load(Ordering::Relaxed) {
            0 => None,
            port => Some(port),
        }
    }
}

impl From<u16> for ServerPort {
    fn from(port: u16) -> Self {
        let server = Self::later();
        server.set(port);
        server
    }
}

/// Creates a quick tunnel to the Minecraft server on `127.0.0.1` at
/// `server`'s port and starts serving it. Returns once Cloudflare has handed
/// out the address; `on_event` reports when the tunnel registers.
pub async fn open(
    server: impl Into<ServerPort>,
    on_event: impl Fn(TunnelEvent) + Send + Sync + 'static,
) -> Result<HostTunnel> {
    let server = server.into();
    install_crypto_provider();
    let quick = create_with_retries().await?;
    let tunnel_host = TunnelHost::parse(&quick.hostname)
        .with_context(|| format!("Cloudflare gave an unexpected address: {}", quick.hostname))?;
    let share_code = tunnel_host.share_code().to_string();

    let on_event = Arc::new(on_event);
    let connected = Arc::new(AtomicBool::new(false));
    let options = EdgeOptions {
        on_connected: Some({
            let on_event = on_event.clone();
            let connected = connected.clone();
            Arc::new(move || {
                connected.store(true, Ordering::Relaxed);
                on_event(TunnelEvent::Connected)
            })
        }),
        // HTTP/2 over TCP, not QUIC: Minecraft is TCP already, and many
        // networks block or throttle the UDP that QUIC needs.
        transport: Transport::H2,
        ..EdgeOptions::default()
    };

    let origin = Origin::http(NotMinecraft).with_websocket(ToServer { server });
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let shutdown = async {
            let _ = stopped.await;
        };
        let connector = EdgeConnector::new(options);
        let run = connector.run(Tunnel::quick(quick), origin, shutdown);
        tokio::pin!(run);
        // libcfd retries a refused edge connection forever. Some school and
        // office networks block the port it needs, so give up after a while
        // and say why; the user can retry.
        let result = tokio::select! {
            result = &mut run => result,
            _ = tokio::time::sleep(CONNECT_TIMEOUT) => {
                if connected.load(Ordering::Relaxed) {
                    run.await
                } else {
                    on_event(TunnelEvent::Failed(NO_EDGE.into()));
                    return;
                }
            }
        };
        if let Err(error) = result {
            on_event(TunnelEvent::Failed(format!("{error:#}")));
        }
    });

    Ok(HostTunnel {
        tunnel_host,
        share_code,
        stop: Some(stop),
        task,
    })
}

// ---------------------------------------------------------------------------
// The launcher's tunnel
// ---------------------------------------------------------------------------

/// How the launcher's tunnel stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Standing {
    /// Asking Cloudflare for a tunnel.
    Opening,
    /// Registered, but Cloudflare may not route it to this computer yet.
    Checking { host: TunnelHost },
    /// Cloudflare routes it to this computer: friends can reach it.
    Ready { host: TunnelHost },
    /// Closed or failed; it opens again after `retry_in`.
    Down { why: String, retry_in: Duration },
}

/// One tunnel the launcher keeps open while someone is signed in, so that
/// hosting need not wait the minutes Cloudflare can take to route a new
/// one. It leads nowhere until a host borrows it ([`LauncherTunnel::lend`])
/// and points it at a server. Its standing doubles as a check that this
/// computer can host at all.
#[derive(Clone)]
pub struct LauncherTunnel(Arc<Keeper>);

struct Keeper {
    port: ServerPort,
    standing: watch::Sender<Standing>,
    lent: AtomicBool,
    stop: Notify,
    stopped: AtomicBool,
}

/// Checks, a few seconds apart, that must pass in a row before the tunnel
/// is ready; and how often a ready tunnel is checked again.
const CHECKS_NEEDED: u32 = 3;
const CHECK_EVERY: Duration = Duration::from_secs(5);
const RECHECK_EVERY: Duration = Duration::from_secs(60);
/// Checks in a row that a tunnel which was routed may fail before its name
/// counts as dead and a new tunnel replaces it. libcfd reconnects on its
/// own and says so, but Cloudflare may no longer route the old name.
const DEAD_AFTER: u32 = 3;
/// Waits before opening again after a failure, growing so that an outage
/// does not make every launcher retry at once.
const REOPEN_AFTER: [Duration; 4] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(120),
    Duration::from_secs(300),
];

impl LauncherTunnel {
    /// Opens the tunnel and keeps it open until [`LauncherTunnel::close`].
    /// Call inside a Tokio runtime.
    pub fn start() -> Self {
        let keeper = Arc::new(Keeper {
            port: ServerPort::later(),
            standing: watch::channel(Standing::Opening).0,
            lent: AtomicBool::new(false),
            stop: Notify::new(),
            stopped: AtomicBool::new(false),
        });
        tokio::spawn(keep(keeper.clone()));
        Self(keeper)
    }

    pub fn standing(&self) -> watch::Receiver<Standing> {
        self.0.standing.subscribe()
    }

    /// How it stands now.
    pub fn standing_now(&self) -> Standing {
        self.0.standing.borrow().clone()
    }

    /// Lends the tunnel to a host, if Cloudflare routes it and no one else
    /// has it. Dropping the loan points the tunnel at nothing again.
    pub fn lend(&self) -> Option<Lent> {
        let Standing::Ready { host } = self.0.standing.borrow().clone() else {
            return None;
        };
        if self.0.lent.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(Lent {
            keeper: self.0.clone(),
            host,
        })
    }

    /// Closes the tunnel for good.
    pub fn close(&self) {
        self.0.stopped.store(true, Ordering::Release);
        self.0.stop.notify_one();
    }
}

#[cfg(test)]
impl LauncherTunnel {
    /// A launcher tunnel with no task behind it, standing as told.
    fn standing_still(standing: Standing) -> Self {
        Self(Arc::new(Keeper {
            port: ServerPort::later(),
            standing: watch::channel(standing).0,
            lent: AtomicBool::new(false),
            stop: Notify::new(),
            stopped: AtomicBool::new(false),
        }))
    }
}

impl std::fmt::Debug for LauncherTunnel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("LauncherTunnel")
            .field(&*self.0.standing.borrow())
            .finish()
    }
}

/// The launcher's tunnel, borrowed by a host.
pub struct Lent {
    keeper: Arc<Keeper>,
    host: TunnelHost,
}

impl Lent {
    pub fn tunnel_host(&self) -> &TunnelHost {
        &self.host
    }

    /// Where the tunnel leads; set it once the server has a port.
    pub fn port(&self) -> ServerPort {
        self.keeper.port.clone()
    }

    /// Whether this loan's tunnel still stands: false once it closed, or
    /// was replaced by a new tunnel with another address.
    pub fn standing(&self) -> watch::Receiver<Standing> {
        self.keeper.standing.subscribe()
    }
}

impl Drop for Lent {
    fn drop(&mut self) {
        self.keeper.port.clear();
        self.keeper.lent.store(false, Ordering::Release);
    }
}

/// Keeps the launcher's tunnel open, checked, and reopened after failures.
async fn keep(keeper: Arc<Keeper>) {
    let mut failures = 0usize;
    while !keeper.stopped.load(Ordering::Acquire) {
        keeper.standing.send_replace(Standing::Opening);
        let why = match serve(&keeper, &mut failures).await {
            Some(why) => why,
            None => return,
        };
        let retry_in = REOPEN_AFTER[failures.min(REOPEN_AFTER.len() - 1)];
        failures += 1;
        tracing::info!("the launcher's tunnel is down ({why}); opening again in {retry_in:?}");
        keeper
            .standing
            .send_replace(Standing::Down { why, retry_in });
        tokio::select! {
            _ = keeper.stop.notified() => return,
            _ = tokio::time::sleep(retry_in) => {}
        }
    }
}

/// Opens one tunnel and serves it until it fails (`Some(why)`) or the
/// launcher closes it (`None`).
async fn serve(keeper: &Keeper, failures: &mut usize) -> Option<String> {
    let (news_tx, mut news) = tokio::sync::mpsc::unbounded_channel();
    let tunnel = match open(keeper.port.clone(), move |event| {
        let _ = news_tx.send(event);
    })
    .await
    {
        Ok(tunnel) => tunnel,
        Err(error) => return Some(format!("{error:#}")),
    };
    let host = tunnel.tunnel_host.clone();
    keeper
        .standing
        .send_replace(Standing::Checking { host: host.clone() });
    let mut passed = 0;
    let mut failed = 0;
    let mut was_ready = false;
    let mut next = CHECK_EVERY;
    let why = loop {
        tokio::select! {
            _ = keeper.stop.notified() => {
                tunnel.close().await;
                return None;
            }
            event = news.recv() => match event {
                // Reconnected: check soon that the name still routes.
                Some(TunnelEvent::Connected) => next = CHECK_EVERY,
                Some(TunnelEvent::Failed(why)) => break why,
                None => break "the tunnel stopped".to_string(),
            },
            _ = tokio::time::sleep(next) => {
                match crate::net::join::reaches(&host).await {
                    Ok(()) => {
                        passed += 1;
                        failed = 0;
                    }
                    Err(why) => {
                        tracing::debug!("the launcher's tunnel is not reachable: {why}");
                        passed = 0;
                        failed += 1;
                        // A name that routed and stopped is dead: a new
                        // tunnel, not this one, can be reached again. A new
                        // name that has not routed yet keeps its time, as a
                        // replacement would only start Cloudflare's wait over.
                        if was_ready && failed >= DEAD_AFTER {
                            break format!("Cloudflare stopped routing {host}");
                        }
                    }
                }
                let ready = passed >= CHECKS_NEEDED || (was_ready && failed == 0);
                if ready {
                    was_ready = true;
                    *failures = 0;
                }
                let standing = if ready {
                    Standing::Ready { host: host.clone() }
                } else {
                    Standing::Checking { host: host.clone() }
                };
                keeper.standing.send_if_modified(|now| {
                    let changed = *now != standing;
                    *now = standing;
                    changed
                });
                next = if ready && failed == 0 { RECHECK_EVERY } else { CHECK_EVERY };
            }
        }
    };
    tunnel.close().await;
    Some(why)
}

/// How long Cloudflare's edge has to accept the tunnel before we give up.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const NO_EDGE: &str = "Could not reach Cloudflare; your network may block port 7844.";

/// Where quick tunnels come from, and who we say we are. Cloudflare answers
/// 429 to any agent but cloudflared, and libcfd sends its own crate version
/// (`cloudflared/0.4.0`), which is refused too. `DEV` is what a cloudflared
/// built from source sends; it never looks out of date.
const QUICK_TUNNEL_API: &str = "https://api.trycloudflare.com/tunnel";
const CLOUDFLARED_AGENT: &str = "cloudflared/DEV";

#[derive(serde::Deserialize)]
struct ApiReply {
    #[serde(default)]
    success: bool,
    result: Option<ApiTunnel>,
    #[serde(default)]
    errors: Vec<ApiError>,
}

#[derive(serde::Deserialize)]
struct ApiTunnel {
    id: String,
    #[serde(default)]
    name: String,
    hostname: String,
    account_tag: String,
    secret: String,
}

#[derive(serde::Deserialize)]
struct ApiError {
    message: String,
}

/// Asks Cloudflare for a quick tunnel. While Cloudflare is busy (5xx) or
/// rate limiting (429), tries again, waiting longer each time: 2, 4, 8, 16
/// and 32 seconds. Not reaching it at all fails at once: hosting already
/// tries the whole tunnel again (`host::TUNNEL`), and waiting here too
/// would keep a player on a blocked network waiting for minutes.
async fn create_with_retries() -> Result<QuickTunnel> {
    const CREATE: Retry = Retry::doubling(6, Duration::from_secs(2));
    let client = reqwest::Client::builder()
        .user_agent(CLOUDFLARED_AGENT)
        .timeout(Duration::from_secs(15))
        .build()?;
    let mut failed = 0;
    loop {
        let reply = client
            .post(QUICK_TUNNEL_API)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .send()
            .await
            .context("could not reach Cloudflare")?;
        let status = reply.status();
        let busy = status.as_u16() == 429 || status.is_server_error();
        failed += 1;
        if let (true, Some(wait)) = (busy, CREATE.after(failed)) {
            tokio::time::sleep(wait).await;
            continue;
        }
        let body = reply
            .bytes()
            .await
            .context("could not read Cloudflare's reply")?;
        return parse_reply(status.as_u16(), &body);
    }
}

fn parse_reply(status: u16, body: &[u8]) -> Result<QuickTunnel> {
    if status == 429 {
        anyhow::bail!(
            "Cloudflare is limiting new tunnels from this network; try again in a few minutes ({})",
            String::from_utf8_lossy(&body[..body.len().min(200)]).trim()
        );
    }
    let reply: ApiReply = serde_json::from_slice(body).with_context(|| {
        format!(
            "Cloudflare answered {status}: {}",
            String::from_utf8_lossy(&body[..body.len().min(200)])
        )
    })?;
    let tunnel = match reply.result {
        Some(tunnel) if reply.success => tunnel,
        _ => {
            let why = reply
                .errors
                .into_iter()
                .map(|e| e.message)
                .collect::<Vec<_>>()
                .join("; ");
            anyhow::bail!("Cloudflare would not create a tunnel (status {status}): {why}");
        }
    };
    let tunnel_secret = base64::engine::general_purpose::STANDARD
        .decode(&tunnel.secret)
        .context("Cloudflare sent a tunnel secret that is not base64")?;
    Ok(QuickTunnel {
        tunnel_identifier: tunnel.id,
        name: tunnel.name,
        hostname: tunnel.hostname,
        account_tag: tunnel.account_tag,
        tunnel_secret,
    })
}

/// libcfd asks rustls for the process's default crypto backend, and rustls
/// will not pick one when two are built in (reqwest brings aws-lc, libcfd
/// ring). Choose aws-lc, once.
pub fn install_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// A browser visiting the tunnel gets a short explanation.
struct NotMinecraft;

impl HttpOrigin for NotMinecraft {
    fn handle(&self, _request: Request, respond: HttpResponder) {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        respond.send(Response::new(
            http::StatusCode::OK,
            headers,
            Body::from_bytes(
                b"This is a Minecraft server shared with Baleya. To join, paste \
                  its share code into Join a friend in Baleya.\n"
                    .to_vec(),
            ),
        ));
    }
}

/// Connects each upgraded stream to the Minecraft server.
struct ToServer {
    server: ServerPort,
}

impl StreamOrigin<WebSocketResponder> for ToServer {
    fn connect(&self, request: Request, respond: WebSocketResponder) {
        let Some(key) = request
            .headers
            .get(http::header::SEC_WEBSOCKET_KEY)
            .and_then(|k| k.to_str().ok())
            .map(str::to_string)
        else {
            return respond.fail("missing Sec-WebSocket-Key");
        };
        let Some(port) = self.server.get() else {
            // The friend's proxy explains a failed upgrade as "the server
            // did not answer".
            return respond.fail("server still starting");
        };
        tokio::spawn(async move {
            let socket = match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                Ok(socket) => socket,
                // Cloudflare turns this into a 502, which the friend's proxy
                // explains as "the server did not answer".
                Err(error) => return respond.fail(format!("server not answering: {error}")),
            };
            socket.set_nodelay(true).ok();
            let mut headers = http::HeaderMap::new();
            if let Ok(accept) = websocket_accept(&key).parse() {
                headers.insert(http::header::SEC_WEBSOCKET_ACCEPT, accept);
            }
            respond.upgrade(WebSocketConnection {
                response: Response::new(
                    http::StatusCode::SWITCHING_PROTOCOLS,
                    headers,
                    Body::empty(),
                ),
                origin: Stream::from_io(socket.compat()),
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_launcher_tunnel_is_lent_once_and_only_when_ready() {
        let host = TunnelHost::parse("big-red-fox.trycloudflare.com").unwrap();
        let tunnel = LauncherTunnel::standing_still(Standing::Checking { host: host.clone() });
        // Not routed yet: hosting opens a tunnel of its own instead.
        assert!(tunnel.lend().is_none());

        tunnel.0.standing.send_replace(Standing::Ready { host });
        let lent = tunnel.lend().expect("ready");
        assert!(tunnel.lend().is_none(), "lent twice");
        lent.port().set(25_000);
        assert_eq!(tunnel.0.port.get(), Some(25_000));

        // Handing it back points it at nothing, and frees it.
        drop(lent);
        assert_eq!(tunnel.0.port.get(), None);
        assert!(tunnel.lend().is_some());
    }

    #[test]
    fn reads_a_tunnel() {
        let body = br#"{"success":true,"result":{"id":"6ea05ba1-9e0e-4f0d-9e9e-3d0f0f0f0f0f","name":"qt-x","hostname":"big-red-fox.trycloudflare.com","account_tag":"abc","secret":"c2VjcmV0"},"errors":[]}"#;
        let tunnel = parse_reply(200, body).unwrap();
        assert_eq!(tunnel.hostname, "big-red-fox.trycloudflare.com");
        assert_eq!(tunnel.tunnel_secret, b"secret");
        assert!(tunnel.tunnel_identifier_bytes().is_ok());
    }

    #[test]
    fn explains_a_refusal() {
        let body = br#"{"success":false,"result":null,"errors":[{"code":10000,"message":"Tunnelstore request failed"}]}"#;
        let error = parse_reply(429, body).unwrap_err().to_string();
        assert!(error.contains("limiting new tunnels"), "{error}");
        let error = parse_reply(429, b"error code: 1015")
            .unwrap_err()
            .to_string();
        assert!(error.contains("limiting new tunnels"), "{error}");
        assert!(parse_reply(502, b"<html>bad gateway</html>").is_err());
    }
}
