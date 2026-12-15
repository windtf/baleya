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

use crate::ids::{AccountId, Generation};
use crate::realm::store::{Entry, SharedStore};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

const LOCKS: &str = "locks";
const HEARTBEATS: &str = "heartbeat";

/// Timing. The defaults suit real use; tests shorten them.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How often the host refreshes its heartbeat.
    pub beat_every: Duration,
    /// A heartbeat older than this means the host is gone.
    pub stale_after: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            beat_every: Duration::from_secs(30),
            stale_after: Duration::from_secs(120),
        }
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
    Running { tunnel: String },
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
/// running); reading one turns it into the closest [`HostState`].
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
            HostState::Running { tunnel } => (WireState::Running, Some(tunnel), false),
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
            (false, WireState::Running, Some(tunnel)) => HostState::Running { tunnel },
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

/// The result of trying to host.
pub enum Take {
    /// You hold the lock. Keep it alive with [`HostLock::beat`], or
    /// [`HostLock::keep_alive`].
    Taken(Arc<HostLock>),
    /// Someone else is hosting.
    Held {
        lock: LockInfo,
        heartbeat: Option<Heartbeat>,
    },
}

/// Tries to take a realm's lock for this computer.
pub async fn take(store: &SharedStore, me: &Me, timing: Timing) -> Result<Take> {
    for _ in 0..3 {
        let (holder, highest) = read_holder(store, timing).await?;
        if let Holder::Host { lock, heartbeat } = holder {
            // Our own lock from before a crash: take it back at once.
            let ours = lock.machine == me.machine && lock.account == me.account;
            if !ours {
                return Ok(Take::Held { lock, heartbeat });
            }
        }
        let generation = highest.next();
        let info = LockInfo {
            generation,
            account: me.account.clone(),
            name: me.name.clone(),
            machine: me.machine.clone(),
        };
        let created = store
            .create_new(
                &lock_path(LOCKS, generation),
                serde_json::to_vec_pretty(&info)?,
            )
            .await?;
        if !created {
            // Someone took this number a moment ago; look again.
            continue;
        }
        let lock = Arc::new(HostLock {
            store: store.clone(),
            info,
            timing,
            heartbeat: Mutex::new(Heartbeat {
                generation,
                state: HostState::Starting,
            }),
        });
        lock.write_heartbeat().await?;
        lock.clean_up_older();
        return Ok(Take::Taken(lock));
    }
    anyhow::bail!("others kept taking the lock at the same moment; try again")
}

/// A lock this computer holds.
pub struct HostLock {
    store: SharedStore,
    info: LockInfo,
    timing: Timing,
    heartbeat: Mutex<Heartbeat>,
}

/// What a heartbeat found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Beat {
    Held,
    /// Someone took the lock over, so this computer must stop hosting at
    /// once and must not upload. Happens only if this computer went quiet
    /// for longer than `stale_after` (asleep, or offline).
    Lost(LockInfo),
}

impl HostLock {
    pub fn info(&self) -> &LockInfo {
        &self.info
    }

    pub fn generation(&self) -> Generation {
        self.info.generation
    }

    pub fn store(&self) -> &SharedStore {
        &self.store
    }

    /// Refreshes the heartbeat, after checking the lock is still ours.
    pub async fn beat(&self) -> Result<Beat> {
        if let Some(newer) = self.newer_lock().await? {
            return Ok(Beat::Lost(newer));
        }
        self.write_heartbeat().await?;
        Ok(Beat::Held)
    }

    /// Checks the lock is still ours, without writing.
    pub async fn check(&self) -> Result<Beat> {
        Ok(match self.newer_lock().await? {
            Some(newer) => Beat::Lost(newer),
            None => Beat::Held,
        })
    }

    /// Says what the host is doing, at once. To let go, use
    /// [`HostLock::release`].
    pub async fn set_state(&self, state: HostState) -> Result<()> {
        self.heartbeat.lock().await.state = state;
        self.write_heartbeat().await
    }

    /// Lets go: anyone may host now. Call after the final upload.
    pub async fn release(&self) -> Result<()> {
        if self.newer_lock().await?.is_some() {
            return Ok(());
        }
        self.set_state(HostState::Released).await
    }

    /// Beats every `beat_every` until the lock is lost or `stop` fires.
    /// Returns how it ended. Network errors are retried: if they last past
    /// `stale_after`, others may take the lock, which the next successful
    /// beat reports as [`Beat::Lost`].
    pub async fn keep_alive(self: Arc<Self>, mut stop: tokio::sync::watch::Receiver<bool>) -> Beat {
        let mut tick = tokio::time::interval(self.timing.beat_every);
        tick.tick().await;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = stop.changed() => return Beat::Held,
            }
            match self.beat().await {
                Ok(Beat::Held) => {}
                Ok(lost) => return lost,
                Err(error) => tracing::warn!("could not refresh the host lock: {error:#}"),
            }
        }
    }

    async fn write_heartbeat(&self) -> Result<()> {
        let heartbeat = self.heartbeat.lock().await.clone();
        self.store
            .put(
                &lock_path(HEARTBEATS, self.info.generation),
                serde_json::to_vec_pretty(&heartbeat)?,
            )
            .await
            .context("could not update the host lock")?;
        Ok(())
    }

    /// A lock newer than ours, if someone took over.
    async fn newer_lock(&self) -> Result<Option<LockInfo>> {
        let locks = self.store.list(LOCKS).await?;
        let Some((generation, _)) = highest(&locks) else {
            return Ok(None);
        };
        if generation <= self.info.generation {
            return Ok(None);
        }
        Ok(Some(
            read_json(&self.store, &lock_path(LOCKS, generation)).await?,
        ))
    }

    /// Deletes earlier locks and heartbeats, in the background.
    fn clean_up_older(self: &Arc<Self>) {
        let this = self.clone();
        tokio::spawn(async move {
            for folder in [LOCKS, HEARTBEATS] {
                let Ok(items) = this.store.list(folder).await else {
                    continue;
                };
                for item in items {
                    if Generation::from_file_name(&item.name)
                        .is_some_and(|g| g < this.info.generation)
                    {
                        let _ = this.store.delete(&format!("{folder}/{}", item.name)).await;
                    }
                }
            }
        });
    }
}

/// Who holds the lock, and the highest lock number.
async fn read_holder(store: &SharedStore, timing: Timing) -> Result<(Holder, Generation)> {
    let locks = store.list(LOCKS).await?;
    let Some((generation, lock_entry)) = highest(&locks) else {
        return Ok((Holder::Nobody { last: None }, Generation::NONE));
    };
    let mut lock: LockInfo = read_json(store, &lock_path(LOCKS, generation)).await?;
    // The lock file says who the host is, but any member could write any
    // name there. Where the store records who created the file, believe
    // that instead.
    if let Some(author) = &lock_entry.author {
        lock.account = AccountId::new(&author.id);
        if !author.name.is_empty() {
            lock.name = author.name.clone();
        }
    }
    let beat_path = lock_path(HEARTBEATS, generation);
    let (heartbeat, refreshed) = match store.stat(&beat_path).await? {
        Some(entry) => match store.read(&beat_path).await? {
            Some(bytes) => (
                Some(
                    serde_json::from_slice::<Heartbeat>(&bytes)
                        .context("the heartbeat is damaged")?,
                ),
                entry.modified,
            ),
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

async fn read_json<T: serde::de::DeserializeOwned>(store: &SharedStore, path: &str) -> Result<T> {
    let bytes = store
        .read(path)
        .await?
        .with_context(|| format!("{path} disappeared"))?;
    serde_json::from_slice(&bytes).with_context(|| format!("{path} is damaged"))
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
                tunnel: "a.trycloudflare.com".into()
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
    }

    fn me(machine: &str) -> Me {
        Me {
            account: AccountId::new("acct"),
            name: "Alex".into(),
            machine: machine.into(),
        }
    }

    /// A store that, like OneDrive, records who created each file: here
    /// always the same account.
    struct Signed(crate::realm::store::LocalStore);

    #[async_trait::async_trait]
    impl crate::realm::store::Store for Signed {
        fn now(&self) -> jiff::Timestamp {
            self.0.now()
        }
        async fn list(&self, dir: &str) -> Result<Vec<Entry>> {
            let mut entries = self.0.list(dir).await?;
            for entry in &mut entries {
                entry.author = Some(crate::realm::store::Author {
                    id: "A38CE7A03FF8BCC4".into(),
                    name: "Reyne".into(),
                });
            }
            Ok(entries)
        }
        async fn stat(&self, path: &str) -> Result<Option<Entry>> {
            self.0.stat(path).await
        }
        async fn read(&self, path: &str) -> Result<Option<Vec<u8>>> {
            self.0.read(path).await
        }
        async fn create_new(&self, path: &str, bytes: Vec<u8>) -> Result<bool> {
            self.0.create_new(path, bytes).await
        }
        async fn put(&self, path: &str, bytes: Vec<u8>) -> Result<()> {
            self.0.put(path, bytes).await
        }
        async fn upload_new(&self, path: &str, file: &std::path::Path) -> Result<bool> {
            self.0.upload_new(path, file).await
        }
        async fn download(&self, path: &str, to: &std::path::Path) -> Result<()> {
            self.0.download(path, to).await
        }
        async fn delete(&self, path: &str) -> Result<()> {
            self.0.delete(path).await
        }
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
        let Take::Taken(_lock) = take(&store, &liar, timing).await.unwrap() else {
            panic!("the realm was free");
        };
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
        };
        let attempts = (0..10).map(|i| {
            let store = store.clone();
            tokio::spawn(async move { take(&store, &me(&format!("m{i}")), timing).await })
        });
        let mut winners = Vec::new();
        for attempt in futures_util::future::join_all(attempts).await {
            if let Take::Taken(lock) = attempt.unwrap().unwrap() {
                winners.push(lock);
            }
        }
        assert_eq!(winners.len(), 1);
        let first = winners.remove(0);

        // Others are refused; the same computer takes its own lock back.
        assert!(matches!(
            take(&store, &me("other"), timing).await.unwrap(),
            Take::Held { .. }
        ));
        let Take::Taken(again) = take(&store, &me(&first.info().machine), timing)
            .await
            .unwrap()
        else {
            panic!("a computer may take back its own lock");
        };
        assert_eq!(
            first.check().await.unwrap(),
            Beat::Lost(again.info().clone())
        );

        // Released: anyone may host.
        again.release().await.unwrap();
        assert!(matches!(
            holder(&store, timing).await.unwrap(),
            Holder::Nobody { .. }
        ));
        let Take::Taken(quiet) = take(&store, &me("quiet"), timing).await.unwrap() else {
            panic!("a released realm is free");
        };

        // A host that goes quiet loses the lock and learns it on its next beat.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let Take::Taken(eager) = take(&store, &me("eager"), timing).await.unwrap() else {
            panic!("a quiet host's lock is free to take");
        };
        assert_eq!(
            quiet.beat().await.unwrap(),
            Beat::Lost(eager.info().clone())
        );
    }
}
