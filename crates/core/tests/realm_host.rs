//! Hosting a realm end to end, with a real Minecraft server and a realm kept
//! in a folder on disk (no account needed). Downloads Java and Minecraft:
//!
//! ```sh
//! cargo test -p baleya-core --test realm_host -- --ignored --nocapture
//! ```
//!
//! The other two tests also play the game with a real headless client
//! (mineflayer), so they need Node.js and, once, `npm ci` in
//! `tests/clients`. `a_friend_follows_the_realm_through_the_tunnel` also
//! needs Cloudflare: it plays through real tunnels, as friends do.

use baleya_core::net::join::{self, Destination, JoinTarget};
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

/// Runs the headless player in `tests/clients/realm.mjs` against
/// `127.0.0.1:port`, and returns what it printed, or why it failed.
async fn try_player(port: u16, version: &str, args: &[&str]) -> Result<String, String> {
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

/// Like [`try_player`], but the player must succeed.
async fn player(port: u16, version: &str, args: &[&str]) -> String {
    try_player(port, version, args)
        .await
        .expect("the player failed")
}

/// Like [`player`], but tries a few times: a new quick tunnel can take a
/// little while to answer everywhere.
async fn player_through_tunnel(port: u16, version: &str, args: &[&str]) -> String {
    let mut why = String::new();
    for attempt in 1..=8 {
        match try_player(port, version, args).await {
            Ok(said) => return said,
            Err(error) => why = error,
        }
        println!("attempt {attempt} failed; trying again in 10 seconds");
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
    panic!("the player never got through: {why}");
}

/// Two computers and a realm in a folder, with a flat, creative world that
/// lets an offline test player build anywhere. The settings travel with the
/// realm.
struct Playground {
    realm: Realm,
    a: Launcher,
    b: Launcher,
    _dirs: [tempfile::TempDir; 3],
}

async fn playground(name: &str, version: &str) -> Playground {
    let remote = tempfile::tempdir().unwrap();
    let realm = Realm::on_disk(name, remote.path());
    let home_a = tempfile::tempdir().unwrap();
    let home_b = tempfile::tempdir().unwrap();
    let a = Launcher::with_dirs(Dirs::new(home_a.path())).unwrap();
    let b = Launcher::with_dirs(Dirs::new(home_b.path())).unwrap();
    let config = instance::create(
        &a,
        NewServer {
            name: name.into(),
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
    Playground {
        realm,
        a,
        b,
        _dirs: [remote, home_a, home_b],
    }
}

/// Where the player says it built: `["x", "y", "z"]`.
fn placed(said: &str) -> Vec<String> {
    said.lines()
        .find_map(|line| line.strip_prefix("PLACED "))
        .expect("the player says where it built")
        .split(' ')
        .map(str::to_string)
        .collect()
}

/// What Baleya promises in one test: a friend builds on one computer, and
/// the build is there when another computer hosts next. A real Minecraft
/// client joins each server and plays.
#[tokio::test]
#[ignore = "downloads Java and Minecraft; needs Node.js"]
async fn a_players_build_survives_a_change_of_host() {
    let version = "1.21.1";
    let Playground { realm, a, b, _dirs } = playground("Build realm", version).await;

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
    let at = placed(&player(port, version, &["build"]).await);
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
    check.extend(at.iter().map(String::as_str));
    player(port, version, &check).await;
    hosting_b.stop();
    until(&mut events_b, |e| matches!(e, HostEvent::Ended(_))).await;
}

/// The whole trip a friend makes. The friend's Baleya leads
/// `localhost:35565` to the realm; on each join it reads the realm's lock to
/// learn who hosts and where their Cloudflare tunnel is. A real headless
/// client joins through it, builds on one host, and finds the build on the
/// next host, at the same address. Needs the internet, and Cloudflare's
/// tunnel port (7844).
#[tokio::test]
#[ignore = "downloads Java and Minecraft; needs Node.js and Cloudflare"]
async fn a_friend_follows_the_realm_through_the_tunnel() {
    let version = "1.21.1";
    let Playground { realm, a, b, _dirs } = playground("Tunnel realm", version).await;
    let tunneled = HostOptions {
        tunnel: true,
        ..options()
    };

    // The friend's side: the join proxy, led to the realm.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = listener.local_addr().unwrap().port();
    let target = JoinTarget::default();
    target.point(Destination::Realm {
        name: realm.name.clone(),
        store: realm.store.clone(),
    });
    tokio::spawn(join::serve(listener, target));

    // Nobody hosts yet: the friend is told so.
    player(
        gateway,
        version,
        &["kicked", "Nobody is hosting Tunnel realm"],
    )
    .await;

    // A hosts. The friend joins through A's tunnel and builds.
    let Start::Hosting(hosting_a, mut events_a) =
        host::start(&a, &realm, &me("a"), tunneled.clone())
            .await
            .unwrap()
    else {
        panic!("the realm should be free");
    };
    let HostEvent::Tunnel(tunnel_a) =
        until(&mut events_a, |e| matches!(e, HostEvent::Tunnel(_))).await
    else {
        unreachable!()
    };
    let at = placed(&player_through_tunnel(gateway, version, &["build"]).await);
    hosting_a.stop();
    until(&mut events_a, |e| matches!(e, HostEvent::Ended(_))).await;

    // Between hosts, the friend is told nobody hosts.
    player(
        gateway,
        version,
        &["kicked", "Nobody is hosting Tunnel realm"],
    )
    .await;

    // B hosts, with a tunnel of its own. The friend joins the same address
    // and lands on B, where the build still stands.
    let Start::Hosting(hosting_b, mut events_b) =
        host::start(&b, &realm, &me("b"), tunneled).await.unwrap()
    else {
        panic!("A released the realm");
    };
    let HostEvent::Tunnel(tunnel_b) =
        until(&mut events_b, |e| matches!(e, HostEvent::Tunnel(_))).await
    else {
        unreachable!()
    };
    assert_ne!(tunnel_a, tunnel_b, "each host has its own tunnel");
    let mut check = vec!["check"];
    check.extend(at.iter().map(String::as_str));
    player_through_tunnel(gateway, version, &check).await;
    hosting_b.stop();
    until(&mut events_b, |e| matches!(e, HostEvent::Ended(_))).await;
}
