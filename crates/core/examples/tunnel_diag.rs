//! Opens a quick tunnel exactly as hosting does, with libcfd's logs on, and
//! prints the share host and each tunnel event, then keeps it open for a
//! while so a script can try it from outside.
use baleya_core::net::tunnel::{self, TunnelEvent};
use std::time::{Duration, Instant};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter("libcfd=debug,baleya_core=debug")
        .init();
    // Nothing listens here: plain HTTP is answered by the tunnel itself.
    let started = Instant::now();
    let host = tunnel::open(9, move |event| match event {
        TunnelEvent::Connected => println!("EVENT connected after {:.1}s", started.elapsed().as_secs_f32()),
        TunnelEvent::Failed(why) => println!("EVENT failed: {why}"),
    })
    .await
    .expect("create a quick tunnel");
    println!("HOST https://{}", host.tunnel_host);
    tokio::time::sleep(Duration::from_secs(240)).await;
}
