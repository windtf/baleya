//! Helpers the live realm tests share: waiting for host events, and the
//! headless Minecraft player in `tests/clients/realm.mjs`.
#![allow(dead_code)]

use baleya_core::realm::host::HostEvent;
use baleya_core::realm::{Realm, snapshot};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

/// Waits for an event, printing the rest.
pub async fn until(
    events: &mut UnboundedReceiver<HostEvent>,
    mut want: impl FnMut(&HostEvent) -> bool,
) -> HostEvent {
    tokio::time::timeout(Duration::from_secs(600), async {
        loop {
            let event = events.recv().await.expect("hosting ended early");
            match &event {
                HostEvent::Console(line) => println!("   | {line}"),
                HostEvent::Progress(_) => {}
                other => println!(">> {other:?}"),
            }
            if let HostEvent::Ended(Err(error)) = &event {
                panic!("hosting failed: {error}");
            }
            if want(&event) {
                return event;
            }
        }
    })
    .await
    .expect("timed out")
}

/// Runs the headless player in `tests/clients/realm.mjs` against
/// `127.0.0.1:port`, and returns what it printed, or why it failed.
pub async fn try_player(port: u16, version: &str, args: &[&str]) -> Result<String, String> {
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/clients/realm.mjs");
    let mut command = std::process::Command::new("node");
    command
        .arg(script)
        .args(["127.0.0.1", &port.to_string(), version])
        .args(args);
    let output = tokio::task::spawn_blocking(move || command.output())
        .await
        .unwrap()
        .expect("Node.js runs the player; install it, and run `npm ci` in tests/clients");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    println!("player says:\n{stdout}{stderr}");
    if output.status.success() && stdout.contains("PASS") {
        Ok(stdout)
    } else {
        Err(format!("{stdout}{stderr}"))
    }
}

/// Like [`try_player`], but the player must succeed. The client itself
/// sometimes crashes before it joins (mineflayer misreads a packet): that
/// is tried again. A verdict, PASS or FAIL, is final.
pub async fn player(port: u16, version: &str, args: &[&str]) -> String {
    for attempt in 1..=3 {
        match try_player(port, version, args).await {
            Ok(said) => return said,
            Err(said) if said.contains("FAIL") || attempt == 3 => {
                panic!("the player failed: {said}")
            }
            Err(_) => println!("the client crashed before a verdict; trying again"),
        }
    }
    unreachable!()
}

/// Like [`player`], but keeps trying for up to ten minutes. The host says
/// it is running only once its own probes pass, but an edge far from the
/// host may learn the tunnel's route later; until then the friend is told
/// the connection is not ready.
pub async fn player_through_tunnel(port: u16, version: &str, args: &[&str]) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(600);
    let mut attempt = 0;
    loop {
        attempt += 1;
        let why = match try_player(port, version, args).await {
            Ok(said) => return said,
            Err(error) => error,
        };
        if std::time::Instant::now() >= deadline {
            panic!("the player never got through: {why}");
        }
        println!("attempt {attempt} failed; trying again in 10 seconds");
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

/// Where the player says it built: `["x", "y", "z"]`.
pub fn placed(said: &str) -> Vec<String> {
    said.lines()
        .find_map(|line| line.strip_prefix("PLACED "))
        .expect("the player says where it built")
        .split(' ')
        .map(str::to_string)
        .collect()
}

/// Waits until the realm's newest snapshot is the world in `dir`.
pub async fn uploaded(realm: &Realm, dir: &std::path::Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    loop {
        let state = snapshot::LocalState::load(dir);
        let newest = snapshot::latest(&realm.store)
            .await
            .unwrap()
            .map(|m| m.id());
        let ours = state.remote.as_ref().map(|m| m.id());
        if newest.is_some() && newest == ours && !snapshot::changed_since(dir, &state) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the world was not uploaded within two minutes"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}
