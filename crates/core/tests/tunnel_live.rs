//! Sends bytes through a real Cloudflare quick tunnel: the host side
//! (`tunnel`) and the friend's side (`join`), with an echo server standing in
//! for Minecraft.
//!
//! Needs the internet, including outbound TCP to Cloudflare on port 7844, so
//! it is ignored by default. Run it with:
//!
//! ```text
//! cargo test -p baleya-core --test tunnel_live -- --ignored --nocapture
//! ```

use baleya_core::net::join::{self, JoinTarget};
use baleya_core::net::tunnel::{self, TunnelEvent};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// A 1.7+ handshake for `host`, asking to log in.
fn handshake(host: &str) -> Vec<u8> {
    fn varint(out: &mut Vec<u8>, mut v: u32) {
        loop {
            if v & !0x7F == 0 {
                out.push(v as u8);
                return;
            }
            out.push((v as u8 & 0x7F) | 0x80);
            v >>= 7;
        }
    }
    let mut packet = vec![0x00];
    varint(&mut packet, 767);
    varint(&mut packet, host.len() as u32);
    packet.extend(host.as_bytes());
    packet.extend(35565u16.to_be_bytes());
    packet.push(2);
    let mut out = Vec::new();
    varint(&mut out, packet.len() as u32);
    out.extend(packet);
    out
}

/// Accepts connections and sends every byte back.
async fn echo_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut read, mut write) = socket.into_split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
            });
        }
    });
    port
}

/// Sends the handshake and `payload` through the proxy and reads back as
/// many bytes. Returns what came back.
async fn round_trip(proxy: u16, payload: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut socket = TcpStream::connect(("127.0.0.1", proxy)).await?;
    let mut sent = handshake("localhost");
    sent.extend_from_slice(payload);
    let (mut read, mut write) = socket.split();
    let expected = sent.len();
    let writer = async {
        write.write_all(&sent).await?;
        Ok::<_, std::io::Error>(())
    };
    let reader = async {
        let mut back = Vec::with_capacity(expected);
        let mut chunk = vec![0u8; 64 * 1024];
        while back.len() < expected {
            let n = read.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            back.extend_from_slice(&chunk[..n]);
        }
        Ok::<_, std::io::Error>(back)
    };
    let (written, back) = tokio::join!(writer, reader);
    written?;
    back
}

/// Sends `payload` through the proxy until it comes back. An edge that has
/// not learned the tunnel's route yet makes the proxy answer with its "not
/// online" kick instead: that means "not ready", and is tried again until
/// `deadline`. Anything else is the answer.
async fn through(proxy: u16, payload: &[u8], deadline: Instant) -> Vec<u8> {
    loop {
        let back = tokio::time::timeout(Duration::from_secs(60), round_trip(proxy, payload))
            .await
            .expect("round trip timed out");
        match back {
            Ok(back) if !String::from_utf8_lossy(&back).contains("not online") => return back,
            Ok(_) => println!("an edge does not know the tunnel yet"),
            Err(error) => println!("not through yet: {error}"),
        }
        assert!(Instant::now() < deadline, "the tunnel never carried bytes");
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the internet and Cloudflare"]
async fn bytes_cross_a_real_tunnel() {
    let server_port = echo_server().await;

    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let started = Instant::now();
    let host = tunnel::open(server_port, move |event| {
        let _ = tx.send(event);
    })
    .await
    .expect("create a quick tunnel");
    println!("share code {} ({})", host.share_code, host.tunnel_host);

    match tokio::time::timeout(Duration::from_secs(60), events.recv()).await {
        Ok(Some(TunnelEvent::Connected)) => {
            println!("registered after {:.1}s", started.elapsed().as_secs_f32())
        }
        other => panic!("tunnel did not connect: {other:?}"),
    }

    let target = JoinTarget::default();
    assert!(target.set(&host.share_code));
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy.local_addr().unwrap().port();
    tokio::spawn(join::serve(proxy, target));

    // Cloudflare publishes a new tunnel's name and route some minutes after
    // it connects: two to four in our runs, up to eight in others' reports.
    // Until then its edges answer 530. Wait for it as a host does: probes
    // passing three times in a row.
    let deadline = Instant::now() + Duration::from_secs(600);
    let mut passed = 0;
    while passed < 3 {
        match join::probe(&host.tunnel_host).await {
            Ok(()) => passed += 1,
            Err(why) => {
                passed = 0;
                println!("not reachable yet: {why}");
            }
        }
        assert!(
            Instant::now() < deadline,
            "the tunnel never became reachable"
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    println!("reachable after {:.1}s", started.elapsed().as_secs_f32());

    let small = b"hello through cloudflare".to_vec();
    let mut expected = handshake("localhost");
    expected.extend_from_slice(&small);
    assert_eq!(
        through(proxy_port, &small, deadline).await,
        expected,
        "bytes changed on the way"
    );
    println!(
        "first bytes through after {:.1}s",
        started.elapsed().as_secs_f32()
    );

    // Well past HTTP/2's 64 KB starting window, which a missing
    // WINDOW_UPDATE would stall.
    let big: Vec<u8> = (0..1024 * 1024).map(|i| (i % 251) as u8).collect();
    let timer = Instant::now();
    let back = through(proxy_port, &big, deadline).await;
    let mut expected = handshake("localhost");
    expected.extend_from_slice(&big);
    assert_eq!(back.len(), expected.len(), "lost bytes");
    assert!(back == expected, "bytes changed on the way");
    println!(
        "1 MB there and back in {:.1}s",
        timer.elapsed().as_secs_f32()
    );

    host.close().await;
}

/// The launcher's tunnel gets routed before any server runs, so a server
/// that borrows it is reachable as soon as it is up, not minutes later.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the internet and Cloudflare"]
async fn a_launcher_tunnel_carries_a_server_at_once() {
    let started = Instant::now();
    let launcher = tunnel::LauncherTunnel::start();
    let mut standing = launcher.standing();
    // Cloudflare can take many minutes to route a new tunnel.
    let ready_by = started + Duration::from_secs(720);
    let lent = loop {
        if let Some(lent) = launcher.lend() {
            break lent;
        }
        assert!(
            Instant::now() < ready_by,
            "the launcher's tunnel never became ready: {:?}",
            *standing.borrow()
        );
        let _ = tokio::time::timeout(Duration::from_secs(30), standing.changed()).await;
        println!("{:?}", *standing.borrow());
    };
    println!("ready after {:.1}s", started.elapsed().as_secs_f32());

    // Only now does a server exist.
    let server_port = echo_server().await;
    lent.port().set(server_port);
    let lent_at = Instant::now();

    let target = JoinTarget::default();
    assert!(target.set(lent.tunnel_host().share_code()));
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy.local_addr().unwrap().port();
    tokio::spawn(join::serve(proxy, target));

    let small = b"hello through the launcher's tunnel".to_vec();
    let mut expected = handshake("localhost");
    expected.extend_from_slice(&small);
    assert_eq!(
        through(proxy_port, &small, lent_at + Duration::from_secs(60)).await,
        expected,
        "bytes changed on the way"
    );
    println!(
        "bytes through {:.1}s after the server got the tunnel",
        lent_at.elapsed().as_secs_f32()
    );

    // Handed back, it leads nowhere again.
    drop(lent);
    launcher.close();
}
