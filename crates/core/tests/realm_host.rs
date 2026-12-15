//! Hosting a realm end to end, with a real Minecraft server and a realm kept
//! in a folder on disk (no account needed). Downloads Java and Minecraft:
//!
//! ```sh
//! cargo test -p baleya-core --test realm_host -- --ignored --nocapture
//! ```
//!
//! `a_players_build_survives_a_change_of_host` also plays the game with a
//! real headless client (mineflayer), so it needs Node.js and, once,
//! `npm ci` in `tests/clients`.

use baleya_core::realm::host::{self, HostEvent, HostOptions, Start};
use baleya_core::realm::hostlock::{Me, Timing};
use baleya_core::realm::{self, Realm};
use baleya_core::{
    Launcher, Loader, NewServer, paths::Dirs, progress, realm::snapshot, server::instance,
};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

fn me(machine: &str) -> Me {
    Me {
        account: baleya_core::ids::AccountId::new(machine),
        name: machine.into(),
        machine: machine.into(),
    }
}

fn options() -> HostOptions {
    HostOptions {
        tunnel: false,
        accept_eula: true,
        timing: Timing::default(),
        check_every: Duration::from_secs(1),
        min_gap: Duration::from_secs(1),
    }
}

/// Waits for an event, printing the rest.
async fn until(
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

#[tokio::test]
#[ignore = "downloads Java and Minecraft"]
async fn a_realm_moves_between_two_computers() {
    let shared_cache = std::env::var("BALEYA_TEST_HOME").ok();
    let remote = tempfile::tempdir().unwrap();
    let realm = Realm::on_disk("Test realm", remote.path());
    let home_a = tempfile::tempdir().unwrap();
    let home_b = tempfile::tempdir().unwrap();
    let a = Launcher::with_dirs(Dirs::new(home_a.path())).unwrap();
    let b = Launcher::with_dirs(Dirs::new(home_b.path())).unwrap();
    // Reuse downloaded Java between runs when asked.
    if let Some(cache) = shared_cache {
        for launcher in [&a, &b] {
            let java = launcher.dirs().java();
            let _ = std::fs::remove_dir_all(&java);
            #[cfg(unix)]
            std::os::unix::fs::symlink(std::path::Path::new(&cache).join("java"), &java).ok();
            #[cfg(not(unix))]
            let _ = (&cache, java);
        }
    }

    // A makes a server and turns it into the realm.
    let config = instance::create(
        &a,
        NewServer {
            name: "Test realm".into(),
            // Old versions print other save messages; try them with
            // BALEYA_TEST_MC=1.6.4 and so on.
            game_version: std::env::var("BALEYA_TEST_MC").unwrap_or_else(|_| "1.20.1".into()),
            loader: Loader::Vanilla,
            loader_version: None,
            memory_mb: 1024,
            accept_eula: true,
        },
        &progress::silent(),
    )
    .await
    .unwrap();
    let first = host::publish(&a, &realm, &me("a"), &config.id, &progress::silent())
        .await
        .unwrap();
    println!("published {} files", first.files.len());
    assert!(first.files.contains_key("baleya.json"));
    assert!(!first.files.contains_key("eula.txt"));

    // A hosts, changes a file while running: it is saved.
    let Start::Hosting(hosting, mut events) =
        host::start(&a, &realm, &me("a"), options()).await.unwrap()
    else {
        panic!("the realm should be free");
    };
    until(&mut events, |e| matches!(e, HostEvent::Ready { .. })).await;
    // B cannot host meanwhile.
    assert!(matches!(
        host::start(&b, &realm, &me("b"), options()).await.unwrap(),
        Start::Held { .. }
    ));
    std::fs::write(hosting.dir().join("ops.json"), r#"[{"uuid":"00000000-0000-0000-0000-000000000001","name":"Alex","level":4,"bypassesPlayerLimit":false}]"#).unwrap();
    hosting.send("say hello from the test").await.unwrap();
    until(&mut events, |e| matches!(e, HostEvent::Saved { .. })).await;
    hosting.stop();
    until(&mut events, |e| matches!(e, HostEvent::Ended(_))).await;

    let latest = snapshot::latest(&realm.store).await.unwrap().unwrap();
    assert!(latest.files.contains_key("ops.json"));
    assert!(
        latest.files.keys().any(|p| p.starts_with("world/region/")),
        "the world was saved"
    );

    // B hosts the same world.
    let Start::Hosting(hosting_b, mut events_b) =
        host::start(&b, &realm, &me("b"), options()).await.unwrap()
    else {
        panic!("A released the realm");
    };
    until(&mut events_b, |e| matches!(e, HostEvent::Ready { .. })).await;
    let ops = std::fs::read_to_string(hosting_b.dir().join("ops.json")).unwrap();
    assert!(ops.contains("Alex"));
    assert!(realm::local_dir(&b, &realm).is_some());
    hosting_b.stop();
    until(&mut events_b, |e| matches!(e, HostEvent::Ended(_))).await;
}

/// Runs the headless player in `tests/clients/realm.mjs` against a server
/// on this computer, and returns what it printed. Panics if it failed.
async fn player(port: u16, version: &str, args: &[&str]) -> String {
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
    println!(
        "player says:\n{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success() && stdout.contains("PASS"),
        "the player failed"
    );
    stdout
}

/// What Baleya promises in one test: a friend builds on one computer, and
/// the build is there when another computer hosts next. A real Minecraft
/// client joins each server and plays.
#[tokio::test]
#[ignore = "downloads Java and Minecraft; needs Node.js"]
async fn a_players_build_survives_a_change_of_host() {
    let version = "1.21.1";
    let remote = tempfile::tempdir().unwrap();
    let realm = Realm::on_disk("Build realm", remote.path());
    let home_a = tempfile::tempdir().unwrap();
    let home_b = tempfile::tempdir().unwrap();
    let a = Launcher::with_dirs(Dirs::new(home_a.path())).unwrap();
    let b = Launcher::with_dirs(Dirs::new(home_b.path())).unwrap();

    let config = instance::create(
        &a,
        NewServer {
            name: "Build realm".into(),
            game_version: version.into(),
            loader: Loader::Vanilla,
            loader_version: None,
            memory_mb: 1024,
            accept_eula: true,
        },
        &progress::silent(),
    )
    .await
    .unwrap();
    // A flat, creative world that lets an offline test player build
    // anywhere. The settings travel with the realm.
    std::fs::write(
        config.dir(&a).join("server.properties"),
        r"online-mode=false
enforce-secure-profile=false
gamemode=creative
level-type=minecraft\:flat
generate-structures=false
spawn-protection=0
spawn-monsters=false
",
    )
    .unwrap();
    host::publish(&a, &realm, &me("a"), &config.id, &progress::silent())
        .await
        .unwrap();

    // On A, the player places a gold block.
    let Start::Hosting(hosting_a, mut events_a) =
        host::start(&a, &realm, &me("a"), options()).await.unwrap()
    else {
        panic!("the realm should be free");
    };
    let HostEvent::Ready { port } =
        until(&mut events_a, |e| matches!(e, HostEvent::Ready { .. })).await
    else {
        unreachable!()
    };
    let built = player(port, version, &["build"]).await;
    let at: Vec<&str> = built
        .lines()
        .find_map(|line| line.strip_prefix("PLACED "))
        .expect("the player says where it built")
        .split(' ')
        .collect();
    hosting_a.stop();
    until(&mut events_a, |e| matches!(e, HostEvent::Ended(_))).await;

    // On B, from the realm alone, the block is still there.
    let Start::Hosting(hosting_b, mut events_b) =
        host::start(&b, &realm, &me("b"), options()).await.unwrap()
    else {
        panic!("A released the realm");
    };
    let HostEvent::Ready { port } =
        until(&mut events_b, |e| matches!(e, HostEvent::Ready { .. })).await
    else {
        unreachable!()
    };
    let mut check = vec!["check"];
    check.extend(&at);
    player(port, version, &check).await;
    hosting_b.stop();
    until(&mut events_b, |e| matches!(e, HostEvent::Ended(_))).await;
}
