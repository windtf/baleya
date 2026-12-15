//! Who is hosting a realm: a lock in the realm's OneDrive folder that only
//! one computer can hold.
//!
//! OneDrive's one reliable "only one of you wins" operation is creating a
//! file that must not exist yet (`conflictBehavior=fail`). Overwriting with
//! `If-Match` is not reliable: in tests two writers both won 5 races in 20.
//! So nothing contested is ever overwritten:
//!
//! ```text
//! <realm>/locks/000043.json       created once by the host that took the lock
//! <realm>/heartbeat/000043.json   written only by that host, every 30 s
//! ```
//!
//! The highest lock number is the current one. To take the lock, a host
//! creates the next number; if two try at once, one gets "already exists".
//! A lock may be taken over when its heartbeat says "released", or has not
//! been refreshed for two minutes. Age is measured on OneDrive's clock, not
//! the players' computers' clocks.

use crate::ids::{AccountId, Generation, TunnelHost};
use crate::realm::store::{Entry, SharedStore};
use anyhow::{Context, Result};
use baleya_lock::Newest;
use serde::{Deserialize, Serialize};
use std::time::Duration;

const LOCKS: &str = "locks";
const HEARTBEATS: &str = "heartbeat";

/// Timing. The defaults suit real use; tests shorten them.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How often the host refreshes its heartbeat.
    pub beat_every: Duration,
    /// A heartbeat older than this means the host is gone.
    pub stale_after: Duration,
    /// The longest OneDrive may take to carry out a request once it is
    /// sent. The design rests on it: a host that cannot confirm its lease
    /// stops this long before others may take over, so its last requests
    /// land first. See docs/HOSTLOCK.md and specs/hostlock.
    pub max_delay: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            beat_every: Duration::from_secs(30),
            stale_after: Duration::from_secs(120),
            max_delay: Duration::from_secs(30),
        }
    }
}

impl Timing {
    /// How old a lease may get before its host stops serving: early enough
    /// that whatever it sent last lands before anyone may take over.
    pub fn expires_after(&self) -> Duration {
        self.stale_after.saturating_sub(self.max_delay)
    }

    /// How long a host taking back its own live lock waits before it reads
    /// the realm: past the time any upload from before a crash could land.
    pub fn settle(&self) -> Duration {
        self.max_delay + self.max_delay / 6
    }

    /// How often a host looks at its lease's age: often enough to stop
    /// serving within a second of the lease running out.
    pub fn watch_every(&self) -> Duration {
        (self.expires_after() / 20).clamp(Duration::from_millis(10), Duration::from_secs(1))
    }

    /// The same, in milliseconds, for the machine.
    pub fn machine(&self) -> baleya_lock::Timing {
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let timing = baleya_lock::Timing {
            beat_every: ms(self.beat_every),
            stale_after: ms(self.stale_after),
            max_delay: ms(self.max_delay),
        };
        // The proofs hold only for timings that leave room to fence before
        // a lease can look stale; these are constants, so a bad one is a bug.
        assert!(
            timing.valid(),
            "the host lock timing breaks rule 4: {timing:?}"
        );
        timing
    }
}

/// Who is asking to host: the signed-in account and this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Me {
    pub account: AccountId,
    /// The name shown to other players.
    pub name: String,
    /// This Baleya install; see [`machine_id`].
    pub machine: String,
}

/// Who took a lock. Written once, when the lock is taken.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockInfo {
    pub generation: Generation,
    pub account: AccountId,
    /// The name shown to other players.
    pub name: String,
    /// One per Baleya install, so a host that crashed can take its own lock
    /// back at once instead of waiting for it to go stale.
    pub machine: String,
}

/// What the host is doing. A realm is running only with a tunnel, since
/// without one nobody else could join it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostState {
    /// Downloading the realm, starting the server, or waiting for the
    /// tunnel.
    Starting,
    /// Friends join through `tunnel`.
    Running { tunnel: TunnelHost },
    /// Stopped; uploading the world before letting go.
    Saving,
    /// Done; anyone may host now.
    Released,
}

/// Written by the host every few seconds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "WireHeartbeat", from = "WireHeartbeat")]
pub struct Heartbeat {
    pub generation: Generation,
    pub state: HostState,
}

/// A heartbeat as stored, the same since Baleya 0.2.0. Its four fields
/// allow mixes that mean nothing ("running" with no tunnel, "released" yet
/// running, a tunnel that is not a quick tunnel); reading one turns it into
/// the closest [`HostState`]. A host that names no usable tunnel cannot be
/// joined yet, so it reads as starting.
#[derive(Serialize, Deserialize)]
struct WireHeartbeat {
    generation: Generation,
    state: WireState,
    tunnel: Option<String>,
    released: bool,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum WireState {
    Starting,
    Running,
    Saving,
}

impl From<Heartbeat> for WireHeartbeat {
    fn from(beat: Heartbeat) -> Self {
        let (state, tunnel, released) = match beat.state {
            HostState::Starting => (WireState::Starting, None, false),
            HostState::Running { tunnel } => (WireState::Running, Some(tunnel.to_string()), false),
            HostState::Saving => (WireState::Saving, None, false),
            HostState::Released => (WireState::Saving, None, true),
        };
        Self {
            generation: beat.generation,
            state,
            tunnel,
            released,
        }
    }
}

impl From<WireHeartbeat> for Heartbeat {
    fn from(wire: WireHeartbeat) -> Self {
        let state = match (wire.released, wire.state, wire.tunnel) {
            (true, ..) => HostState::Released,
            (false, WireState::Running, Some(tunnel)) => match TunnelHost::parse(&tunnel) {
                Some(tunnel) => HostState::Running { tunnel },
                None => {
                    tracing::warn!("a heartbeat names {tunnel:?}, which is not a quick tunnel");
                    HostState::Starting
                }
            },
            (false, WireState::Saving, _) => HostState::Saving,
            (false, _, _) => HostState::Starting,
        };
        Self {
            generation: wire.generation,
            state,
        }
    }
}

/// Who holds a realm's lock right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Holder {
    /// Nobody: never hosted, released, or the host went quiet.
    Nobody { last: Option<LockInfo> },
    /// Someone is hosting (or starting, or saving).
    Host {
        lock: LockInfo,
        heartbeat: Option<Heartbeat>,
    },
}

/// Reads who holds the lock of a realm.
pub async fn holder(store: &SharedStore, timing: Timing) -> Result<Holder> {
    Ok(read_holder(store, timing).await?.0)
}

/// The newest lock, as the host lock machine reads it: who took it, and
/// whether it is live (neither released nor stale, on the store's clock).
pub async fn newest(store: &SharedStore, me: &Me, timing: Timing) -> Result<Option<Newest>> {
    let (holder, generation) = read_holder(store, timing).await?;
    if generation == Generation::NONE {
        return Ok(None);
    }
    let (lock, live) = match holder {
        Holder::Host { lock, .. } => (lock, true),
        Holder::Nobody { last } => (last.context("the newest lock has no taker")?, false),
    };
    let ours = lock.machine == me.machine && lock.account == me.account;
    // Only whether it is live counts; ages past `stale_after` read as one.
    let stale = timing.machine().stale_after;
    Ok(Some(Newest {
        lock: generation.number(),
        ours,
        released: false,
        age: if live { 0 } else { stale.saturating_add(1) },
        snap: None,
    }))
}

/// The newest lock's number, without reading who took it.
pub async fn newest_number(store: &SharedStore) -> Result<Option<Newest>> {
    let locks = store.list(LOCKS).await?;
    Ok(highest(&locks).map(|(generation, _)| Newest {
        lock: generation.number(),
        ours: false,
        released: false,
        age: 0,
        snap: None,
    }))
}

/// Creates lock `generation` for this computer. `false` if that number was
/// already taken.
pub async fn create(store: &SharedStore, me: &Me, generation: Generation) -> Result<bool> {
    let info = LockInfo {
        generation,
        account: me.account.clone(),
        name: me.name.clone(),
        machine: me.machine.clone(),
    };
    Ok(store
        .create_new(
            &lock_path(LOCKS, generation),
            serde_json::to_vec_pretty(&info)?,
        )
        .await?)
}

/// Rewrites lock `generation`'s heartbeat.
pub async fn write_heartbeat(store: &SharedStore, heartbeat: &Heartbeat) -> Result<()> {
    store
        .put(
            &lock_path(HEARTBEATS, heartbeat.generation),
            serde_json::to_vec_pretty(heartbeat)?,
        )
        .await
        .context("could not update the host lock")?;
    Ok(())
}

/// Deletes locks and heartbeats older than `generation`.
pub async fn delete_older(store: &SharedStore, generation: Generation) {
    for folder in [LOCKS, HEARTBEATS] {
        let Ok(items) = store.list(folder).await else {
            continue;
        };
        for item in items {
            if Generation::from_file_name(&item.name).is_some_and(|g| g < generation) {
                let _ = store.delete(&format!("{folder}/{}", item.name)).await;
            }
        }
    }
}

/// Carries out the machine's lock orders on the store and answers with the
/// machine's event: the one place lock files are touched while hosting.
/// `state` is what a heartbeat says (`WriteBeat` and `Release` only).
pub async fn carry_out(
    store: &SharedStore,
    me: &Me,
    timing: Timing,
    order: baleya_lock::Order,
    state: HostState,
) -> Option<baleya_lock::Event> {
    use baleya_lock::{Event, Order, Why};
    let denied = |error: &anyhow::Error| {
        matches!(
            crate::remote::RemoteError::find(error),
            Some(crate::remote::RemoteError::Denied(_))
        )
    };
    Some(match order {
        Order::ListLocks { why } => {
            let found = match why {
                Why::Take => newest(store, me, timing).await,
                // Before publishing: the newest snapshot too, to build on.
                Why::Publish => match newest_number(store).await {
                    Ok(Some(found)) => super::snapshot::newest_id(store).await.map(|snap| {
                        Some(baleya_lock::Newest {
                            snap: snap.map(super::trace::snap_id),
                            ..found
                        })
                    }),
                    other => other,
                },
                _ => newest_number(store).await,
            };
            match found {
                Ok(newest) => Event::Locks { why, newest },
                Err(error) => Event::LocksFailed {
                    why,
                    denied: denied(&error),
                },
            }
        }
        Order::CreateLock { lock } => match create(store, me, Generation::from(lock)).await {
            Ok(true) => Event::LockCreated { lock },
            Ok(false) => Event::LockExists { lock },
            Err(error) => {
                tracing::warn!("could not take lock {lock}: {error:#}");
                Event::LockFailed { lock }
            }
        },
        Order::WriteBeat { lock, sent, .. } => {
            let beat = Heartbeat {
                generation: Generation::from(lock),
                state,
            };
            match write_heartbeat(store, &beat).await {
                Ok(()) => Event::BeatWritten { lock, sent },
                Err(error) => {
                    tracing::warn!("could not refresh the host lock: {error:#}");
                    Event::BeatFailed {
                        lock,
                        sent,
                        denied: denied(&error),
                    }
                }
            }
        }
        Order::Release { lock } => {
            let beat = Heartbeat {
                generation: Generation::from(lock),
                state: HostState::Released,
            };
            match write_heartbeat(store, &beat).await {
                Ok(()) => Event::Released,
                Err(error) => {
                    tracing::warn!("could not let go of the lock: {error:#}");
                    Event::ReleaseFailed
                }
            }
        }
        Order::DeleteOlderLocks { lock } => {
            delete_older(store, Generation::from(lock)).await;
            return None;
        }
        _ => return None,
    })
}

/// Who took the newest lock, if any.
pub async fn newest_info(store: &SharedStore) -> Option<LockInfo> {
    let locks = store.list(LOCKS).await.ok()?;
    let (generation, entry) = highest(&locks)?;
    Some(read_lock(store, generation, &entry).await)
}

/// Who holds the lock, and the highest lock number.
async fn read_holder(store: &SharedStore, timing: Timing) -> Result<(Holder, Generation)> {
    let locks = store.list(LOCKS).await?;
    let Some((generation, lock_entry)) = highest(&locks) else {
        return Ok((Holder::Nobody { last: None }, Generation::NONE));
    };
    let lock = read_lock(store, generation, &lock_entry).await;
    let beat_path = lock_path(HEARTBEATS, generation);
    let (heartbeat, refreshed) = match store.stat(&beat_path).await? {
        Some(entry) => match store.read(&beat_path).await? {
            Some(bytes) => match serde_json::from_slice::<Heartbeat>(&bytes) {
                Ok(heartbeat) => (Some(heartbeat), entry.modified),
                // A damaged heartbeat must not keep the realm locked
                // forever: count it as fresh when written, so it goes
                // stale like any other.
                Err(error) => {
                    tracing::warn!("{beat_path} is damaged: {error}");
                    (None, entry.modified)
                }
            },
            None => (None, lock_entry.modified),
        },
        // Taken a moment ago; its first heartbeat is on the way.
        None => (None, lock_entry.modified),
    };
    let age = store.now().duration_since(refreshed);
    let stale = age > jiff::SignedDuration::try_from(timing.stale_after).unwrap_or_default();
    let released = heartbeat
        .as_ref()
        .is_some_and(|h| h.state == HostState::Released);
    let holder = if stale || released {
        Holder::Nobody { last: Some(lock) }
    } else {
        Holder::Host { lock, heartbeat }
    };
    Ok((holder, generation))
}

/// Reads who took lock `generation`. The lock file says who, but any member
/// could write any name there, so where the store records who created the
/// file, that wins. A lock file that cannot be read still counts as a lock:
/// it is reported as taken by its creator, or by someone unknown.
async fn read_lock(store: &SharedStore, generation: Generation, entry: &Entry) -> LockInfo {
    let path = lock_path(LOCKS, generation);
    let written = match store.read(&path).await {
        Ok(Some(bytes)) => serde_json::from_slice::<LockInfo>(&bytes)
            .map_err(|error| tracing::warn!("{path} is damaged: {error}"))
            .ok(),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!("could not read {path}: {error:#}");
            None
        }
    };
    let mut lock = written.unwrap_or_else(|| LockInfo {
        generation,
        account: AccountId::new("unknown"),
        name: "Someone".into(),
        // Matches no install, so no computer takes it back as its own.
        machine: String::new(),
    });
    lock.generation = generation;
    if let Some(author) = &entry.author {
        lock.account = AccountId::new(&author.id);
        if !author.name.is_empty() {
            lock.name = author.name.clone();
        }
    }
    lock
}

fn lock_path(folder: &str, generation: Generation) -> String {
    format!("{folder}/{}", generation.file_name())
}

fn highest(entries: &[Entry]) -> Option<(Generation, Entry)> {
    entries
        .iter()
        .filter_map(|entry| Some((Generation::from_file_name(&entry.name)?, entry)))
        .max_by_key(|(generation, _)| *generation)
        .map(|(generation, entry)| (generation, entry.clone()))
}

/// A random ID for this Baleya install, made once and kept in
/// `<root>/machine-id`.
pub fn machine_id(dirs: &crate::paths::Dirs) -> Result<String> {
    let file = dirs.root().join("machine-id");
    if let Ok(id) = std::fs::read_to_string(&file) {
        let id = id.trim();
        if !id.is_empty() {
            return Ok(id.to_string());
        }
    }
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the operating system's random source");
    let id = hex::encode(bytes);
    std::fs::create_dir_all(dirs.root())?;
    std::fs::write(&file, &id).with_context(|| format!("could not write {}", file.display()))?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::realm::testing::LockDriver;
    use crate::remote::RemoteError;
    use baleya_lock::{News, Outcome};
    use std::sync::Arc;

    #[test]
    fn machine_id_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = crate::paths::Dirs::new(dir.path());
        let id = machine_id(&dirs).unwrap();
        assert_eq!(id.len(), 32);
        assert_eq!(machine_id(&dirs).unwrap(), id);
    }

    /// Heartbeats on OneDrive must read the same in every Baleya version.
    #[test]
    fn heartbeats_read_as_baleya_0_2_0_wrote_them() {
        let read = |text: &str| serde_json::from_str::<Heartbeat>(text).unwrap().state;
        let running =
            r#"{"generation":3,"state":"running","tunnel":"a.trycloudflare.com","released":false}"#;
        assert_eq!(
            read(running),
            HostState::Running {
                tunnel: TunnelHost::parse("a").unwrap()
            }
        );
        let beat = Heartbeat {
            generation: 3.into(),
            state: read(running),
        };
        assert_eq!(serde_json::to_string(&beat).unwrap(), running);
        // Mixes the old format allowed, read as what they mean.
        let no_tunnel = r#"{"generation":3,"state":"running","tunnel":null,"released":false}"#;
        assert_eq!(read(no_tunnel), HostState::Starting);
        let let_go = r#"{"generation":3,"state":"running","tunnel":null,"released":true}"#;
        assert_eq!(read(let_go), HostState::Released);
        // A tunnel that is not a quick tunnel is never joined.
        let elsewhere =
            r#"{"generation":3,"state":"running","tunnel":"evil.example.com","released":false}"#;
        assert_eq!(read(elsewhere), HostState::Starting);
    }

    fn me(machine: &str) -> Me {
        Me {
            account: AccountId::new("acct"),
            name: "Alex".into(),
            machine: machine.into(),
        }
    }

    use crate::realm::store::Result as StoreResult;

    /// A store that, like OneDrive, records who created each file: here
    /// always the same account.
    struct Signed(crate::realm::store::LocalStore);

    #[async_trait::async_trait]
    impl crate::realm::store::Store for Signed {
        fn now(&self) -> jiff::Timestamp {
            self.0.now()
        }
        async fn list(&self, dir: &str) -> StoreResult<Vec<Entry>> {
            let mut entries = self.0.list(dir).await?;
            for entry in &mut entries {
                entry.author = Some(crate::realm::store::Author {
                    id: "A38CE7A03FF8BCC4".into(),
                    name: "Reyne".into(),
                });
            }
            Ok(entries)
        }
        async fn stat(&self, path: &str) -> StoreResult<Option<Entry>> {
            self.0.stat(path).await
        }
        async fn read(&self, path: &str) -> StoreResult<Option<Vec<u8>>> {
            self.0.read(path).await
        }
        async fn create_new(&self, path: &str, bytes: Vec<u8>) -> StoreResult<bool> {
            self.0.create_new(path, bytes).await
        }
        async fn put(&self, path: &str, bytes: Vec<u8>) -> StoreResult<()> {
            self.0.put(path, bytes).await
        }
        async fn upload_new(&self, path: &str, file: &std::path::Path) -> StoreResult<bool> {
            self.0.upload_new(path, file).await
        }
        async fn download(&self, path: &str, to: &std::path::Path) -> StoreResult<()> {
            self.0.download(path, to).await
        }
        async fn delete(&self, path: &str) -> StoreResult<()> {
            self.0.delete(path).await
        }
    }

    fn driver(store: &SharedStore, machine: &str, timing: Timing) -> LockDriver {
        LockDriver::new(store, &me(machine), timing)
    }

    #[tokio::test]
    async fn the_host_is_who_the_store_says_not_who_the_lock_says() {
        let dir = tempfile::tempdir().unwrap();
        let store: SharedStore = Arc::new(Signed(crate::realm::store::LocalStore::new(dir.path())));
        let timing = Timing::default();
        let liar = Me {
            account: AccountId::new("b0b"),
            name: "Bob".into(),
            machine: "m1".into(),
        };
        let mut host = LockDriver::new(&store, &liar, timing);
        host.host().await.expect("the realm was free");
        let Holder::Host { lock, .. } = holder(&store, timing).await.unwrap() else {
            panic!("someone hosts");
        };
        assert_eq!(lock.name, "Reyne");
        assert_eq!(lock.account, AccountId::new("A38CE7A03FF8BCC4"));
    }

    #[tokio::test]
    async fn one_host_at_a_time_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let store: SharedStore = Arc::new(crate::realm::store::LocalStore::new(dir.path()));
        let timing = Timing {
            beat_every: Duration::from_millis(100),
            stale_after: Duration::from_secs(2),
            max_delay: Duration::from_millis(300),
        };
        let attempts = (0..10).map(|i| {
            let store = store.clone();
            tokio::spawn(async move {
                let machine = format!("m{i}");
                let mut host = driver(&store, &machine, timing);
                let took = host.host().await;
                (machine, host, took)
            })
        });
        let mut winners = Vec::new();
        for attempt in futures_util::future::join_all(attempts).await {
            match attempt.unwrap() {
                (machine, host, Ok(_)) => winners.push((machine, host)),
                (_, _, Err(outcome)) => assert_eq!(outcome, Outcome::Held),
            }
        }
        assert_eq!(winners.len(), 1);
        let (machine, mut first) = winners.remove(0);
        // The winner keeps hosting meanwhile.
        let first = tokio::spawn(async move { first.ended().await });

        // Others are refused; the same computer takes its own lock back,
        // and its old run learns it lost.
        assert_eq!(
            driver(&store, "other", timing).host().await,
            Err(Outcome::Held)
        );
        let mut again = driver(&store, &machine, timing);
        again
            .host()
            .await
            .expect("a computer may take back its own lock");
        assert_eq!(first.await.unwrap(), Outcome::Lost);

        // Released: anyone may host.
        assert_eq!(again.stop().await, Outcome::Done);
        assert!(matches!(
            holder(&store, timing).await.unwrap(),
            Holder::Nobody { .. }
        ));
        let mut quiet = driver(&store, "quiet", timing);
        quiet.host().await.expect("a released realm is free");

        // While a host runs, its heartbeat keeps the lock past
        // `stale_after`.
        quiet.run_for(Duration::from_millis(2500)).await;
        assert_eq!(
            driver(&store, "eager", timing).host().await,
            Err(Outcome::Held)
        );

        // A host that goes quiet (as after a crash) loses the lock, and
        // learns so when it looks again.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let mut eager = driver(&store, "eager", timing);
        eager
            .host()
            .await
            .expect("a quiet host's lock is free to take");
        assert_eq!(quiet.ended().await, Outcome::SetAside);
        assert!(!quiet.told(News::BackInTouch));
    }

    #[tokio::test]
    async fn damaged_files_never_lock_a_realm_for_good() {
        let dir = tempfile::tempdir().unwrap();
        let store: SharedStore = Arc::new(crate::realm::store::LocalStore::new(dir.path()));
        let timing = Timing {
            beat_every: Duration::from_millis(100),
            stale_after: Duration::from_secs(1),
            max_delay: Duration::from_millis(200),
        };
        // The first host goes quiet once hosting.
        let mut first = driver(&store, "first", timing);
        let generation = first.host().await.expect("the realm was free");

        // Its heartbeat and lock file are damaged: the realm is still
        // hosted until it goes stale, and free after.
        store
            .put(&lock_path(HEARTBEATS, generation), b"{not json".to_vec())
            .await
            .unwrap();
        std::fs::write(dir.path().join(lock_path(LOCKS, generation)), b"{not json").unwrap();
        assert!(matches!(
            holder(&store, timing).await.unwrap(),
            Holder::Host { .. }
        ));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let mut second = driver(&store, "second", timing);
        let taken = second
            .host()
            .await
            .expect("a damaged, stale lock must not block the realm");

        // A newer lock that cannot be read still means "you lost".
        std::fs::write(dir.path().join(lock_path(LOCKS, taken)), b"{not json").unwrap();
        assert_eq!(first.ended().await, Outcome::SetAside);
        assert_eq!(second.stop().await, Outcome::Done);
    }

    #[tokio::test]
    async fn a_lease_that_lost_its_lock_releases_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store: SharedStore = Arc::new(crate::realm::store::LocalStore::new(dir.path()));
        let timing = Timing {
            beat_every: Duration::from_millis(100),
            stale_after: Duration::from_secs(1),
            max_delay: Duration::from_millis(200),
        };
        let mut first = driver(&store, "m", timing);
        first.host().await.expect("the realm was free");
        let first = tokio::spawn(async move {
            let outcome = first.ended().await;
            (first, outcome)
        });
        // The same computer, restarted, takes its own lock back.
        let mut second = driver(&store, "m", timing);
        let taken = second
            .host()
            .await
            .expect("a computer may take back its own lock");
        let (first, outcome) = first.await.unwrap();
        assert_eq!(outcome, Outcome::Lost);
        assert!(first.generation() < taken);
        // The first run let go of nothing: the second still hosts.
        let Holder::Host { lock, .. } = holder(&store, timing).await.unwrap() else {
            panic!("the second run hosts");
        };
        assert_eq!(lock.generation, taken);
        assert_eq!(second.stop().await, Outcome::Done);
    }

    /// A store whose connection can be cut, like a laptop that loses its
    /// network. Others reach the same folder directly.
    struct Cuttable {
        inner: crate::realm::store::LocalStore,
        cut: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Cuttable {
        fn reach(&self) -> StoreResult<()> {
            if self.cut.load(std::sync::atomic::Ordering::Relaxed) {
                Err(RemoteError::Unreachable(anyhow::anyhow!("no network")))
            } else {
                Ok(())
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::realm::store::Store for Cuttable {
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

    fn cuttable(dir: &std::path::Path) -> (SharedStore, Arc<std::sync::atomic::AtomicBool>) {
        let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let store = Cuttable {
            inner: crate::realm::store::LocalStore::new(dir),
            cut: cut.clone(),
        };
        (Arc::new(store), cut)
    }

    const SHORT: Timing = Timing {
        beat_every: Duration::from_millis(100),
        stale_after: Duration::from_secs(2),
        max_delay: Duration::from_millis(500),
    };

    /// The fix for "two hosts at once": a host out of touch stops before
    /// anyone else may take over, and then saves only under a new lock.
    #[tokio::test]
    async fn a_host_out_of_touch_stops_before_anyone_may_take_over() {
        let dir = tempfile::tempdir().unwrap();
        let (a_store, cut) = cuttable(dir.path());
        let others: SharedStore = Arc::new(crate::realm::store::LocalStore::new(dir.path()));
        let mut a = driver(&a_store, "a", SHORT);
        let expired = a.host().await.expect("the realm was free");

        cut.store(true, std::sync::atomic::Ordering::Relaxed);
        a.server_stopped().await;
        assert!(a.told(News::Expired));
        // It stopped while others still see it hosting: nobody could have
        // taken over yet.
        assert_eq!(driver(&others, "b", SHORT).host().await, Err(Outcome::Held));

        // Back in touch, and nobody took over: it takes the next lock,
        // saves, and lets go.
        cut.store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(a.ended().await, Outcome::Done);
        assert!(a.told(News::BackInTouch));
        assert_eq!(a.generation(), expired.next());
        let Holder::Nobody { last: Some(last) } = holder(&others, SHORT).await.unwrap() else {
            panic!("A let go");
        };
        assert_eq!(last.generation, expired.next());
    }

    #[tokio::test]
    async fn a_host_back_in_touch_after_a_takeover_keeps_out() {
        let dir = tempfile::tempdir().unwrap();
        let (a_store, cut) = cuttable(dir.path());
        let others: SharedStore = Arc::new(crate::realm::store::LocalStore::new(dir.path()));
        let mut a = driver(&a_store, "a", SHORT);
        let expired = a.host().await.expect("the realm was free");
        cut.store(true, std::sync::atomic::Ordering::Relaxed);
        a.server_stopped().await;
        tokio::time::sleep(SHORT.stale_after).await;
        let mut b = driver(&others, "b", SHORT);
        let taken = b.host().await.expect("a quiet host's lock is free to take");

        // B's world must not be saved over: A sets its own copy aside.
        cut.store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(a.ended().await, Outcome::SetAside);
        assert_eq!(a.generation(), expired);
        let Holder::Host { lock, .. } = holder(&others, SHORT).await.unwrap() else {
            panic!("B hosts");
        };
        assert_eq!(lock.generation, taken);
    }

    /// Taking back its own live lock, after a crash, a computer waits until
    /// any upload it sent before the crash has landed.
    #[tokio::test]
    async fn taking_back_a_live_lock_waits_for_old_uploads() {
        let dir = tempfile::tempdir().unwrap();
        let store: SharedStore = Arc::new(crate::realm::store::LocalStore::new(dir.path()));
        let mut first = driver(&store, "m", SHORT);
        first.host().await.expect("the realm was free");
        // It crashes.
        drop(first);
        let started = std::time::Instant::now();
        driver(&store, "m", SHORT)
            .host()
            .await
            .expect("a computer may take back its own lock");
        // The machine counts whole milliseconds, so it may read the time the
        // lock was asked for up to one millisecond early. The settling wait
        // is a sixth longer than it needs to be, which covers that.
        assert!(started.elapsed() + Duration::from_millis(1) >= SHORT.settle());
    }
}
