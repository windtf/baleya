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
use tokio::sync::oneshot;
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
