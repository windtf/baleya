//! A realm's whole life on real OneDrive, with two Microsoft accounts, as
//! friends play it. Each test is one machine's part; CI runs them on fresh
//! machines, one after the other (`.github/workflows/onedrive.yml`):
//!
//! 1. `a_hosts_and_b_builds`: A makes a realm and invites B. A hosts; B
//!    joins and places a block. A stops and saves to OneDrive.
//! 2. `b_hosts_and_a_checks`: B hosts, so it downloads the world from
//!    OneDrive. A joins and finds B's block.
//! 3. `clean_up`: A deletes every test realm.
//!
//! Each account is a Baleya home holding a signed-in `account.json`. The
//! tests write refreshed tokens back to it, so the sign-in stays alive.
//!
//! ```sh
//! BALEYA_ACCOUNT_A=/path/a BALEYA_ACCOUNT_B=/path/b \
//!   cargo test -p baleya-core --test onedrive_live -- --ignored --nocapture --test-threads 1
//! ```
//!
//! Players join through Cloudflare tunnels. `BALEYA_LIVE_TUNNEL=off` joins
//! each server directly instead, for a computer that cannot reach Cloudflare;
//! everything else, OneDrive included, is the same.

use baleya_core::microsoft::account::Account;
use baleya_core::microsoft::onedrive::Drive;
use baleya_core::net::join::{self, Destination, JoinTarget};
use baleya_core::realm::host::{self, HostEvent, HostOptions, Sharing, Start};
use baleya_core::realm::hostlock::{self, Me};
use baleya_core::realm::{self, Realm, RealmCode};
use baleya_core::{
    Launcher, Loader, NewServer, ids::Email, paths::Dirs, progress, server::instance,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

mod common;
use common::{placed, player, player_through_tunnel, until, uploaded};

const VERSION: &str = "1.21.1";

/// One person on one computer: a Baleya home with their sign-in.
struct Person {
    launcher: Launcher,
    drive: Drive,
    me: Me,
}

impl Person {
    fn load(var: &str) -> Self {
        let home = std::env::var(var)
            .unwrap_or_else(|_| panic!("set {var} to a Baleya home with a signed-in account.json"));
        let dirs = Dirs::new(PathBuf::from(home));
        let account = Account::load(&dirs)
            .unwrap()
            .unwrap_or_else(|| panic!("no account.json in {var}"));
        let drive = Drive::new(Arc::new(account));
        let profile = drive.account().profile().clone();
        let me = Me {
            account: profile.id.clone(),
            name: profile.name.clone(),
            machine: hostlock::machine_id(&dirs).unwrap(),
        };
        let launcher = Launcher::with_dirs(dirs).unwrap();
        Self {
            launcher,
            drive,
            me,
        }
    }

    fn email(&self) -> Email {
        let email = self.drive.account().profile().email.clone();
        email
            .expect("the account has an email address")
            .parse()
            .unwrap()
    }
}

/// What the first machine hands the second.
#[derive(Serialize, Deserialize)]
struct Handoff {
    realm: String,
    code: String,
    /// Where B built: `["x", "y", "z"]`.
    at: Vec<String>,
}

fn handoff_file() -> PathBuf {
    std::env::var_os("BALEYA_LIVE_HANDOFF")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("baleya-live-handoff.json"))
}

fn tunnels() -> bool {
    std::env::var("BALEYA_LIVE_TUNNEL").as_deref() != Ok("off")
}

fn options() -> HostOptions {
    HostOptions {
        tunnel: if tunnels() {
            Sharing::Own
        } else {
            Sharing::Off
        },
        accept_eula: true,
        ..HostOptions::default()
    }
}

/// A friend's way in: the join proxy, led to the realm as the friend sees
/// it, through their own account. Returns its port.
async fn gateway(realm: &Realm) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let target = JoinTarget::default();
    target.point(Destination::Realm {
        name: realm.name.clone(),
        store: realm.store.clone(),
    });
    tokio::spawn(join::serve(listener, target));
    port
}

/// Plays on a server: through the friend's gateway and the host's tunnel,
/// or straight to the server's port when tunnels are off.
async fn play(gateway: u16, server: u16, args: &[&str]) -> String {
    if tunnels() {
        player_through_tunnel(gateway, VERSION, args).await
    } else {
        player(server, VERSION, args).await
    }
}

/// Hosts until the server is up (and, with tunnels, until friends can
/// join). Returns the hosting and the server's port.
async fn host_realm(
    person: &Person,
    realm: &Realm,
) -> (
    host::Hosting,
    tokio::sync::mpsc::UnboundedReceiver<HostEvent>,
    u16,
) {
    let Start::Hosting(hosting, mut events) =
        host::start(&person.launcher, realm, &person.me, options())
            .await
            .unwrap()
    else {
        panic!("someone else holds the realm");
    };
    let HostEvent::Ready { port } =
        until(&mut events, |e| matches!(e, HostEvent::Ready { .. })).await
    else {
        unreachable!()
    };
    if tunnels() {
        until(&mut events, |e| matches!(e, HostEvent::Tunnel(_))).await;
    }
    (hosting, events, port)
}

/// A makes a realm from a flat, creative world that lets an offline test
/// player build anywhere, and invites B; B adds it with its code, as a
/// friend does. Returns the realm as A sees it, as B sees it, and its code.
async fn make_realm(a: &Person, b: &Person, name: &str) -> (Realm, Realm, RealmCode) {
    let realm_a = realm::create(&a.drive, name).await.unwrap();
    let config = instance::create(
        &a.launcher,
        NewServer {
            name: name.to_string(),
            game_version: VERSION.into(),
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
        config.dir(&a.launcher).join("server.properties"),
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
    host::publish(
        &a.launcher,
        &realm_a,
        &a.me,
        &config.id,
        &progress::silent(),
    )
    .await
    .unwrap();

    realm::invite(&a.drive, &realm_a, &b.email()).await.unwrap();
    let code = RealmCode::of(&realm_a).unwrap();
    let realm_b = realm::join(&b.drive, &code).await.unwrap();
    assert!(!realm_b.mine);
    (realm_a, realm_b, code)
}

#[tokio::test]
#[ignore = "needs two signed-in Microsoft accounts, Node.js and Cloudflare"]
async fn a_hosts_and_b_builds() {
    let a = Person::load("BALEYA_ACCOUNT_A");
    let b = Person::load("BALEYA_ACCOUNT_B");
    let name = std::env::var("BALEYA_LIVE_REALM")
        .unwrap_or_else(|_| format!("ci-local-{}", std::process::id()));

    let (realm_a, realm_b, code) = make_realm(&a, &b, &name).await;

    // Nobody hosts yet: B is told so.
    let gateway_b = gateway(&realm_b).await;
    player(
        gateway_b,
        VERSION,
        &["kicked", &format!("Nobody is hosting {name}")],
    )
    .await;

    // A hosts; B joins and builds.
    let (hosting, mut events, port) = host_realm(&a, &realm_a).await;
    let at = placed(&play(gateway_b, port, &["build"]).await);

    // A stops and saves: the realm's newest snapshot is A's world.
    let dir = hosting.dir().to_path_buf();
    hosting.stop();
    until(&mut events, |e| matches!(e, HostEvent::Ended(_))).await;
    uploaded(&realm_a, &dir).await;

    let handoff = Handoff {
        realm: name,
        code: code.to_string(),
        at,
    };
    std::fs::write(handoff_file(), serde_json::to_vec_pretty(&handoff).unwrap()).unwrap();
    println!(
        "handed off to the next machine: {}",
        handoff_file().display()
    );
}

#[tokio::test]
#[ignore = "needs two signed-in Microsoft accounts, Node.js and Cloudflare"]
async fn b_hosts_and_a_checks() {
    let a = Person::load("BALEYA_ACCOUNT_A");
    let b = Person::load("BALEYA_ACCOUNT_B");
    let handoff: Handoff = serde_json::from_slice(
        &std::fs::read(handoff_file()).expect("run a_hosts_and_b_builds first"),
    )
    .unwrap();

    // B finds the realm in its list: joining was saved to B's OneDrive.
    let realm_b = realm::list(&b.drive)
        .await
        .unwrap()
        .into_iter()
        .find(|r| RealmCode::of(r).is_ok_and(|c| c.to_string() == handoff.code))
        .expect("B's list has the realm it joined");
    let realm_a = realm::find(&a.drive, &handoff.realm).await.unwrap();

    // B hosts, so it downloads the world. A joins and finds B's block.
    let gateway_a = gateway(&realm_a).await;
    let (hosting, mut events, port) = host_realm(&b, &realm_b).await;
    let mut check = vec!["check"];
    check.extend(handoff.at.iter().map(String::as_str));
    play(gateway_a, port, &check).await;
    hosting.stop();
    until(&mut events, |e| matches!(e, HostEvent::Ended(_))).await;
}

/// Readies a realm for the two-computer app test (`.github/workflows/app.yml`):
/// A makes it and invites B, and B adds it. Then each computer's app takes
/// over.
#[tokio::test]
#[ignore = "needs two signed-in Microsoft accounts"]
async fn a_realm_for_the_app() {
    let a = Person::load("BALEYA_ACCOUNT_A");
    let b = Person::load("BALEYA_ACCOUNT_B");
    let name = std::env::var("BALEYA_LIVE_REALM").expect("name the realm in BALEYA_LIVE_REALM");
    make_realm(&a, &b, &name).await;
}

/// Deletes every test realm A owns, this run's and any a cancelled run
/// left. One run at a time uses the accounts, so none is in use.
#[tokio::test]
#[ignore = "needs a signed-in Microsoft account"]
async fn clean_up() {
    let a = Person::load("BALEYA_ACCOUNT_A");
    for realm in realm::list(&a.drive).await.unwrap() {
        if realm.mine && realm.name.starts_with("ci-") {
            println!("deleting {}", realm.name);
            realm::delete(&a.drive, &realm).await.unwrap();
        }
    }
    let _ = std::fs::remove_file(handoff_file());
}
