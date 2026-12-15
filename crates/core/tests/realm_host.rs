//! Hosting a realm end to end, with a real Minecraft server and a realm kept
//! in a folder on disk (no account needed). Downloads Java and Minecraft:
//!
//! ```sh
//! cargo test -p baleya-core --test realm_host -- --ignored --nocapture
//! ```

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
