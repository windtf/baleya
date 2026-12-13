//! Shares a running server over the internet with no port forwarding.
//!
//! Baleya opens a Cloudflare quick tunnel (a free, temporary
//! `name.trycloudflare.com` host) with [`libcfd`], which dials out to
//! Cloudflare and so passes through home routers. The host shares `name`,
//! the share code. A friend's Baleya reaches the tunnel through its
//! [join proxy](crate::join) and asks for a WebSocket upgrade. Baleya accepts it, connects to the Minecraft server, and from
//! then on copies raw bytes both ways. Neither end uses WebSocket framing;
//! Cloudflare forwards the bytes as they are.

use crate::join;
use anyhow::{Context, Result};
use libcfd::{
    Body, EdgeConnector, EdgeOptions, HttpOrigin, HttpResponder, Origin, QuickTunnelOptions,
    Request, Response, Stream, StreamOrigin, Transport, Tunnel, WebSocketConnection,
    WebSocketResponder,
    create_quick_tunnel, websocket_accept,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::compat::TokioAsyncReadCompatExt;

/// What happens to a tunnel after it was created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TunnelEvent {
    /// Registered with Cloudflare: friends can join. Sent again after each
    /// reconnect.
    Connected,
    /// The tunnel stopped for good.
    Failed(String),
}

/// A running tunnel. Dropping it leaves the tunnel running; call
/// [`HostTunnel::close`].
pub struct HostTunnel {
    /// For example `big-red-fox-jumps.trycloudflare.com`.
    pub tunnel_host: String,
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

/// Creates a quick tunnel to the Minecraft server on `127.0.0.1:port` and
/// starts serving it. Returns once Cloudflare has handed out the address;
/// `on_event` reports when friends can actually join.
pub async fn open(
    port: u16,
    on_event: impl Fn(TunnelEvent) + Send + Sync + 'static,
) -> Result<HostTunnel> {
    install_crypto_provider();
    let quick = create_quick_tunnel(&QuickTunnelOptions::default())
        .await
        .context("could not create a Cloudflare tunnel")?;
    let tunnel_host = quick.hostname.trim_start_matches("https://").to_string();
    let share_code = join::share_code(&tunnel_host);

    let on_event = Arc::new(on_event);
    let mut options = EdgeOptions::default();
    options.on_connected = Some({
        let on_event = on_event.clone();
        Arc::new(move || on_event(TunnelEvent::Connected))
    });
    // HTTP/2 over TCP, not QUIC: Minecraft is TCP already, and many networks
    // block or throttle the UDP that QUIC needs.
    options.transport = Transport::H2;

    let origin = Origin::http(NotMinecraft).with_websocket(ToServer { port });
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let shutdown = async {
            let _ = stopped.await;
        };
        let result = EdgeConnector::new(options)
            .run(Tunnel::quick(quick), origin, shutdown)
            .await;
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
    port: u16,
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
        let port = self.port;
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
