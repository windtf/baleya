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
use baleya_core::net::tunnel;
use baleya_core::realm::host::{self, HostEvent, HostOptions, Sharing, Start};
use baleya_core::realm::hostlock::{Me, Timing};
use baleya_core::realm::store::{Entry, Result as StoreResult, Store};
use baleya_core::realm::{self, Realm, testing};
use baleya_core::remote::RemoteError;
use baleya_core::{
    Launcher, Loader, NewServer, paths::Dirs, progress, realm::snapshot, server::instance,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
        tunnel: Sharing::Off,
        accept_eula: true,
        timing: Timing::default(),
        check_every: Duration::from_secs(1),
        min_gap: Duration::from_secs(1),
    }
}

/// Waits for an event, printing the rest.
/// A moment, kept on both clocks. The host counts time as the larger of
/// its steady clock and the wall clock, so that time asleep counts; on
/// Windows the wall clock can run a little ahead. Tests about the host's
/// timing must count the same way.
struct Moment(std::time::Instant, std::time::SystemTime);

impl Moment {
    fn now() -> Self {
        Self(std::time::Instant::now(), std::time::SystemTime::now())
    }

    fn elapsed(&self) -> Duration {
        let wall = self.1.elapsed().unwrap_or_default();
        self.0.elapsed().max(wall)
    }
}

/// The line Minecraft prints as it finishes a clean shutdown; a killed
/// server never prints it.
fn shut_down_cleanly(event: &HostEvent) -> bool {
    matches!(event, HostEvent::Console(line) if line.contains("All dimensions are saved"))
}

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
    let mut realm = Realm::on_disk("Test realm", remote.path());
    realm.store = testing::Watched::around(realm.store);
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
    // Nor can A host it a second time, as from the command line while the
    // app hosts: the second would download over the running world. The
    // first keeps running: it saves below.
    let twice = host::start(&a, &realm, &me("a"), options()).await;
    let refused = twice
        .err()
        .expect("a second host on the same computer")
        .to_string();
    assert!(refused.contains("already hosting"), "{refused}");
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

/// Like [`try_player`], but the player must succeed. The client itself
/// sometimes crashes before it joins (mineflayer misreads a packet): that
/// is tried again. A verdict, PASS or FAIL, is final.
async fn player(port: u16, version: &str, args: &[&str]) -> String {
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
async fn player_through_tunnel(port: u16, version: &str, args: &[&str]) -> String {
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
    // Every host shares one watched store: it fails the test on a stale
    // read, a name taken twice, or a lost save.
    let mut realm = Realm::on_disk(name, remote.path());
    realm.store = testing::Watched::around(realm.store);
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
        tunnel: Sharing::Own,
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

    // B's launcher keeps a tunnel open from the start, so Cloudflare
    // routes it while A hosts.
    let launcher_b = tunnel::LauncherTunnel::start();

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

    // B hosts through its launcher's tunnel, once Cloudflare routes it.
    // The friend joins the same address and lands on B, where the build
    // still stands.
    let mut standing = launcher_b.standing();
    let ready_by = std::time::Instant::now() + Duration::from_secs(720);
    while !matches!(*standing.borrow(), tunnel::Standing::Ready { .. }) {
        assert!(
            std::time::Instant::now() < ready_by,
            "B's launcher tunnel never became ready: {:?}",
            *standing.borrow()
        );
        let _ = tokio::time::timeout(Duration::from_secs(30), standing.changed()).await;
    }
    let through_launcher = HostOptions {
        tunnel: Sharing::Launcher(launcher_b.clone()),
        ..tunneled
    };
    let Start::Hosting(hosting_b, mut events_b) =
        host::start(&b, &realm, &me("b"), through_launcher)
            .await
            .unwrap()
    else {
        panic!("A released the realm");
    };
    until(&mut events_b, |e| matches!(e, HostEvent::Ready { .. })).await;
    let up = std::time::Instant::now();
    let HostEvent::Tunnel(tunnel_b) =
        until(&mut events_b, |e| matches!(e, HostEvent::Tunnel(_))).await
    else {
        unreachable!()
    };
    println!(
        "friends could join B {:.1}s after its server was up",
        up.elapsed().as_secs_f32()
    );
    assert!(
        up.elapsed() < Duration::from_secs(60),
        "the launcher's tunnel should not make friends wait for Cloudflare"
    );
    assert_ne!(tunnel_a, tunnel_b, "each host has its own tunnel");
    let mut check = vec!["check"];
    check.extend(at.iter().map(String::as_str));
    player_through_tunnel(gateway, version, &check).await;
    hosting_b.stop();
    until(&mut events_b, |e| matches!(e, HostEvent::Ended(_))).await;
    launcher_b.close();
}

/// Lock times short enough that a takeover takes seconds, not minutes.
const FAST: Timing = Timing {
    beat_every: Duration::from_secs(1),
    stale_after: Duration::from_secs(18),
    max_delay: Duration::from_secs(6),
};

/// Ends a process at once, as a crash or a power cut would. On Windows the
/// server may already be gone: it dies with the runtime that started it.
fn kill(pid: u32) {
    #[cfg(unix)]
    let status = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status();
    #[cfg(windows)]
    let status = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .status();
    if !status.unwrap().success() {
        assert!(!alive(pid), "could not kill {pid}");
    }
}

fn alive(pid: u32) -> bool {
    #[cfg(unix)]
    let alive = std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .is_ok_and(|s| s.success());
    #[cfg(windows)]
    let alive = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()));
    alive
}

/// Hosts the realm, trying until the realm is free.
async fn host_when_free(
    launcher: &Launcher,
    realm: &Realm,
    who: &str,
    options: HostOptions,
) -> (host::Hosting, UnboundedReceiver<HostEvent>) {
    for _ in 0..60 {
        match host::start(launcher, realm, &me(who), options.clone())
            .await
            .unwrap()
        {
            Start::Hosting(hosting, events) => return (hosting, events),
            Start::Held { lock, .. } => println!("{} still holds the realm", lock.name),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("the realm never became free");
}

/// A host that crashes (Baleya and its server die at once, as in a power
/// cut) keeps the realm locked only until its lock goes stale. The next
/// host starts from the last upload, so what the player built and saved is
/// there.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads Java and Minecraft; needs Node.js"]
async fn a_crashed_host_hands_over_its_last_save() {
    let version = "1.21.1";
    let Playground { realm, a, b, _dirs } = playground("Crash realm", version).await;
    let fast = HostOptions {
        timing: FAST,
        ..options()
    };

    // A hosts on a runtime of its own, so that the test can crash it.
    let a_runtime = tokio::runtime::Runtime::new().unwrap();
    let started = {
        let (a, realm, fast) = (a.clone(), realm.clone(), fast.clone());
        a_runtime.spawn(async move { host::start(&a, &realm, &me("a"), fast).await })
    };
    let Start::Hosting(hosting_a, mut events_a) = started.await.unwrap().unwrap() else {
        panic!("the realm should be free");
    };
    let HostEvent::Ready { port } =
        until(&mut events_a, |e| matches!(e, HostEvent::Ready { .. })).await
    else {
        unreachable!()
    };
    let at = placed(&player(port, version, &["build"]).await);
    // Minecraft keeps the world in memory and writes it every five minutes,
    // so a crash loses play since then. Have it write now; Baleya then
    // uploads it, and it is the last upload before the crash.
    hosting_a.send("save-all flush").await.unwrap();
    until(
        &mut events_a,
        |e| matches!(e, HostEvent::Console(line) if line.contains("Saved the game")),
    )
    .await;
    // The first "saved" may be of a copy made before the flush, so wait
    // until the newest snapshot holds the world as it is on disk now.
    uploaded(&realm, hosting_a.dir()).await;

    // The crash: Baleya stops mid-stride, without letting go, and the
    // server dies with it.
    let pid = hosting_a.pid().expect("the server runs");
    let crashed = Moment::now();
    a_runtime.shutdown_background();
    kill(pid);

    // Nobody may host until A's lock goes stale; then B starts from A's
    // last upload.
    assert!(matches!(
        host::start(&b, &realm, &me("b"), fast.clone())
            .await
            .unwrap(),
        Start::Held { .. }
    ));
    let (hosting_b, mut events_b) = host_when_free(&b, &realm, "b", fast).await;
    // A's last heartbeat may have landed up to one beat before the crash,
    // and the lock goes stale counting from that heartbeat.
    assert!(crashed.elapsed() + FAST.beat_every >= FAST.stale_after);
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

/// Waits until the realm's newest snapshot is the world in `dir`.
async fn uploaded(realm: &Realm, dir: &std::path::Path) {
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

/// A store whose connection the test can cut, like a host's network.
struct Cuttable {
    inner: baleya_core::realm::store::SharedStore,
    cut: Arc<AtomicBool>,
}

impl Cuttable {
    fn reach(&self) -> StoreResult<()> {
        if self.cut.load(Ordering::Relaxed) {
            Err(RemoteError::Unreachable(anyhow::anyhow!("no network")))
        } else {
            Ok(())
        }
    }
}

#[async_trait::async_trait]
impl Store for Cuttable {
    fn now(&self) -> jiff::Timestamp {
        self.inner.now()
    }
    async fn list(&self, dir: &str) -> StoreResult<Vec<Entry>> {
        self.reach()?;
        self.inner.list(dir).await
    }
    async fn stat(&self, path: &str) -> StoreResult<Option<Entry>> {
        self.reach()?;
        self.inner.stat(path).await
    }
    async fn read(&self, path: &str) -> StoreResult<Option<Vec<u8>>> {
        self.reach()?;
        self.inner.read(path).await
    }
    async fn create_new(&self, path: &str, bytes: Vec<u8>) -> StoreResult<bool> {
        self.reach()?;
        self.inner.create_new(path, bytes).await
    }
    async fn put(&self, path: &str, bytes: Vec<u8>) -> StoreResult<()> {
        self.reach()?;
        self.inner.put(path, bytes).await
    }
    async fn upload_new(&self, path: &str, file: &std::path::Path) -> StoreResult<bool> {
        self.reach()?;
        self.inner.upload_new(path, file).await
    }
    async fn download(&self, path: &str, to: &std::path::Path) -> StoreResult<()> {
        self.reach()?;
        self.inner.download(path, to).await
    }
    async fn delete(&self, path: &str) -> StoreResult<()> {
        self.reach()?;
        self.inner.delete(path).await
    }
}

/// The fix for "two hosts at once". A host that loses its network stops
/// its server before anyone else may take over, keeps the world, and saves
/// it once back online: nothing the player built is lost, and no second
/// server ever runs beside it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads Java and Minecraft; needs Node.js"]
async fn a_host_cut_off_stops_in_time_and_saves_when_back() {
    let version = "1.21.1";
    let Playground { realm, a, b, _dirs } = playground("Cut realm", version).await;
    let cut = Arc::new(AtomicBool::new(false));
    let a_realm = Realm {
        store: Arc::new(Cuttable {
            // The same watched store B uses: the cut is A's alone.
            inner: realm.store.clone(),
            cut: cut.clone(),
        }),
        ..realm.clone()
    };
    let fast = HostOptions {
        timing: FAST,
        // No saving while the server runs: what the player builds exists
        // only on A when the network goes.
        min_gap: Duration::from_secs(3600),
        ..options()
    };

    let Start::Hosting(_hosting_a, mut events_a) =
        host::start(&a, &a_realm, &me("a"), fast.clone())
            .await
            .unwrap()
    else {
        panic!("the realm should be free");
    };
    let HostEvent::Ready { port } =
        until(&mut events_a, |e| matches!(e, HostEvent::Ready { .. })).await
    else {
        unreachable!()
    };
    let at = placed(&player(port, version, &["build"]).await);

    // The network goes. A stops its server while others still see it
    // hosting: nobody could have started a second one.
    cut.store(true, Ordering::Relaxed);
    let cut_at = Moment::now();
    // A asks its server to stop and lets it save; it never kills it.
    let mut saved_by_server = false;
    until(&mut events_a, |e| {
        saved_by_server |= shut_down_cleanly(e);
        matches!(e, HostEvent::Expired)
    })
    .await;
    assert!(cut_at.elapsed() < FAST.stale_after);
    assert!(matches!(
        host::start(&b, &realm, &me("b"), fast.clone())
            .await
            .unwrap(),
        Start::Held { .. }
    ));

    // The network comes back: A takes a new lock, saves, and lets go.
    tokio::time::sleep(Duration::from_secs(2)).await;
    cut.store(false, Ordering::Relaxed);
    until(&mut events_a, |e| {
        saved_by_server |= shut_down_cleanly(e);
        matches!(e, HostEvent::Saved { .. })
    })
    .await;
    until(&mut events_a, |e| {
        saved_by_server |= shut_down_cleanly(e);
        matches!(e, HostEvent::Ended(_))
    })
    .await;
    assert!(
        saved_by_server,
        "A's server should save and exit on its own"
    );

    // B hosts next, and the block A's player built is there.
    let (hosting_b, mut events_b) = host_when_free(&b, &realm, "b", fast).await;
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
