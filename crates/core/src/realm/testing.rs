//! Runs the host lock's machine against a store, without a server or a
//! tunnel, for tests. The lock's orders are carried out for real, by the
//! same code the shell uses. The server is pretended: it starts and stops
//! at once. With a world folder, saves are staged and published for real,
//! but only when a test asks (`save`), so a test knows which snapshot holds
//! which change.

use crate::ids::Generation;
use crate::progress;
use crate::realm::hostlock::{self, HostState, Me, Timing};
use crate::realm::snapshot::{self, LocalState, Manifest, Published, Uploaded};
use crate::realm::store::SharedStore;
use crate::realm::{manifest_id, snap_id};
use baleya_lock::{Event, LockMachine, Mode, News, Order, Outcome, Settings};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// One host, driven by the lock machine.
pub struct LockDriver {
    machine: LockMachine,
    store: SharedStore,
    me: Me,
    timing: Timing,
    origin: (Instant, SystemTime),
    orders: VecDeque<Order>,
    world: Option<World>,
    /// A world check the machine asked for and the test has not allowed.
    check_held: bool,
    /// Asked to stop: world checks are answered at once.
    stopping: bool,
    server_up: bool,
    /// The last lock this host held.
    lock: u64,
    news: Vec<News>,
    /// Snapshots this host published.
    pub published: Vec<Saved>,
}

/// A snapshot a host published.
#[derive(Clone, Debug)]
pub struct Saved {
    pub manifest: Manifest,
    /// Bytes uploaded for it.
    pub sent: u64,
}

struct World {
    dir: PathBuf,
    state: LocalState,
    uploaded: Option<Uploaded>,
}

impl LockDriver {
    /// A host with nothing to save.
    pub fn new(store: &SharedStore, me: &Me, timing: Timing) -> Self {
        Self::make(store, me, timing, None)
    }

    /// A host that saves the world in `dir`.
    pub fn with_world(store: &SharedStore, me: &Me, timing: Timing, dir: &Path) -> Self {
        let world = World {
            dir: dir.to_path_buf(),
            state: LocalState::load(dir),
            uploaded: None,
        };
        Self::make(store, me, timing, Some(world))
    }

    fn make(store: &SharedStore, me: &Me, timing: Timing, world: Option<World>) -> Self {
        let settings = Settings {
            timing: timing.machine(),
            tunnel: false,
            check_every: 0,
            min_gap: 0,
        };
        let mut driver = Self {
            machine: LockMachine::new(settings, Mode::Host, 0),
            store: store.clone(),
            me: me.clone(),
            timing,
            origin: (Instant::now(), SystemTime::now()),
            orders: VecDeque::new(),
            world,
            check_held: false,
            stopping: false,
            server_up: false,
            lock: 0,
            news: Vec::new(),
            published: Vec::new(),
        };
        driver.tell(Event::Start);
        driver
    }

    /// Takes the lock and starts the (pretend) server. The lock's number,
    /// or how hosting ended instead.
    pub async fn host(&mut self) -> Result<Generation, Outcome> {
        self.run_until(|d| d.server_up || d.machine.outcome().is_some())
            .await;
        match self.machine.outcome() {
            Some(outcome) => Err(outcome),
            None => Ok(self.generation()),
        }
    }

    /// The lock this host holds or last held.
    pub fn generation(&self) -> Generation {
        Generation::from(self.lock)
    }

    /// How hosting ended, if it has.
    pub fn outcome(&self) -> Option<Outcome> {
        self.machine.outcome()
    }

    /// Whether the machine told the player `news`.
    pub fn told(&self, news: News) -> bool {
        self.news.contains(&news)
    }

    /// Whether the pretend server runs.
    pub fn serving(&self) -> bool {
        self.server_up
    }

    /// Keeps hosting for `time`.
    pub async fn run_for(&mut self, time: Duration) {
        let until = Instant::now() + time;
        self.run_until(|_| Instant::now() >= until).await;
    }

    /// Runs until hosting ends.
    pub async fn ended(&mut self) -> Outcome {
        self.run_until(|d| d.machine.outcome().is_some()).await;
        self.machine.outcome().expect("ended")
    }

    /// Runs until the server stops (on its own).
    pub async fn server_stopped(&mut self) {
        self.run_until(|d| !d.server_up).await;
    }

    /// Asks hosting to stop, saving first, and waits until it ends.
    pub async fn stop(&mut self) -> Outcome {
        self.stopping = true;
        self.tell(Event::StopAsked);
        if self.check_held {
            self.answer_check().await;
        }
        self.ended().await
    }

    /// Saves the world now, if it changed, and waits until nothing is left
    /// to save. The snapshots published meanwhile.
    pub async fn save(&mut self) -> Vec<Saved> {
        let before = self.published.len();
        loop {
            self.run_until(|d| d.check_held || d.machine.outcome().is_some())
                .await;
            if self.machine.outcome().is_some() || !self.answer_check().await {
                break;
            }
        }
        self.published[before..].to_vec()
    }

    /// Answers the held world check. Whether the world changed.
    async fn answer_check(&mut self) -> bool {
        self.check_held = false;
        let changed = match &self.world {
            Some(world) => snapshot::changed_since(&world.dir, &world.state),
            None => false,
        };
        self.tell(Event::WorldChecked { changed });
        changed
    }

    async fn run_until(&mut self, done: impl Fn(&Self) -> bool) {
        while !done(self) {
            if let Some(order) = self.orders.pop_front() {
                if let Some(event) = self.carry_out(order).await {
                    self.tell(event);
                }
                continue;
            }
            let deadline = self.machine.next_deadline();
            let wait = Duration::from_millis(deadline.saturating_sub(self.now()))
                .min(self.timing.watch_every());
            tokio::time::sleep(wait).await;
            self.tell(Event::Tick);
        }
    }

    fn now(&self) -> u64 {
        let steady = self.origin.0.elapsed();
        let wall = SystemTime::now()
            .duration_since(self.origin.1)
            .unwrap_or_default();
        u64::try_from(steady.max(wall).as_millis()).unwrap_or(u64::MAX)
    }

    fn tell(&mut self, event: Event) {
        let show = std::env::var_os("BALEYA_DRIVER_LOG").is_some();
        if show && !matches!(event, Event::Tick) {
            eprintln!("{} {} <- {event:?}", self.now(), self.me.machine);
        }
        let orders = self.machine.handle(self.now(), event);
        if show && !orders.is_empty() {
            eprintln!("{} {} -> {orders:?}", self.now(), self.me.machine);
        }
        if let Some(lock) = self.machine.generation() {
            self.lock = lock;
        }
        // The steps only matter to a reader of the log.
        drop(self.machine.take_log());
        self.orders.extend(orders);
    }

    async fn carry_out(&mut self, order: Order) -> Option<Event> {
        let store = &self.store;
        match order {
            Order::ListLocks { .. }
            | Order::CreateLock { .. }
            | Order::WriteBeat { .. }
            | Order::Release { .. }
            | Order::DeleteOlderLocks { .. } => {
                hostlock::carry_out(store, &self.me, self.timing, order, HostState::Starting).await
            }
            Order::Pull => Some(match &mut self.world {
                Some(world) => {
                    match snapshot::pull(
                        store,
                        &world.dir,
                        &mut world.state,
                        None,
                        &progress::silent(),
                    )
                    .await
                    {
                        Ok(pulled) => Event::Pulled {
                            base: pulled.manifest.map(|m| snap_id(m.id())),
                        },
                        Err(_) => Event::PullFailed,
                    }
                }
                None => match snapshot::latest(store).await {
                    Ok(latest) => Event::Pulled {
                        base: latest.map(|m| snap_id(m.id())),
                    },
                    Err(_) => Event::PullFailed,
                },
            }),
            Order::Adopt => Some(Event::AdoptFailed),
            Order::StartServer => {
                self.tell(Event::ServerStarted);
                self.server_up = true;
                Some(Event::ServerReady)
            }
            Order::StopServer | Order::KillServer => {
                self.server_up = false;
                Some(Event::ServerExited)
            }
            Order::OpenTunnel => Some(Event::TunnelOpenFailed),
            Order::CloseTunnel => None,
            Order::ProbeTunnel => Some(Event::ProbeFailed),
            Order::CheckWorld => {
                self.check_held = true;
                if self.stopping {
                    self.answer_check().await;
                }
                None
            }
            Order::Stage { force, .. } => Some(match &mut self.world {
                None => Event::Staged { changed: false },
                Some(world) => match stage(store, world, force).await {
                    Ok(changed) => Event::Staged { changed },
                    Err(error) => Event::StageFailed {
                        retry: crate::remote::RemoteError::is_worth_retrying(&error),
                    },
                },
            }),
            Order::Publish { id, parent } => {
                let Some(world) = &mut self.world else {
                    return Some(Event::ManifestFailed { id, retry: false });
                };
                let Some(uploaded) = &world.uploaded else {
                    return Some(Event::ManifestFailed { id, retry: false });
                };
                let published = snapshot::publish(
                    store,
                    uploaded,
                    manifest_id(id),
                    parent.map(manifest_id),
                    &self.me.name,
                    &world.dir,
                    &mut world.state,
                )
                .await;
                Some(match published {
                    Ok(Published::Written(manifest)) => {
                        let sent = uploaded.sent;
                        world.uploaded = None;
                        self.published.push(Saved { manifest, sent });
                        Event::ManifestWritten { id }
                    }
                    Ok(Published::Taken) => Event::ManifestExists { id },
                    Err(error) => Event::ManifestFailed {
                        id,
                        retry: crate::remote::RemoteError::is_worth_retrying(&error),
                    },
                })
            }
            Order::Prune => {
                let _ = snapshot::prune(store, 10).await;
                Some(Event::Pruned)
            }
            Order::SetAside => Some(match &self.world {
                Some(world) => match snapshot::set_aside(&world.dir) {
                    Ok(_) => Event::SetAsideDone,
                    Err(_) => Event::SetAsideFailed,
                },
                None => Event::SetAsideDone,
            }),
            Order::Tell { news } => {
                self.news.push(news);
                None
            }
        }
    }
}

/// Stages and uploads the world. Whether it differs from its snapshot.
async fn stage(store: &SharedStore, world: &mut World, force: bool) -> anyhow::Result<bool> {
    let staged = snapshot::stage(&world.dir, &mut world.state).await?;
    if !force && staged.unchanged_from(world.state.remote.as_ref()) {
        return Ok(false);
    }
    let quiet = progress::silent();
    let uploaded =
        snapshot::upload_files(store, &world.dir, &world.state, staged, None, &quiet).await?;
    world.uploaded = Some(uploaded);
    Ok(true)
}

/// A store that watches every call a test makes through it, and fails the
/// test the moment the store breaks its contract or a host breaks a
/// promise:
///
/// - a read misses a file that was written before the read began (the store
///   served a stale view);
/// - a name that already exists is created a second time (two hosts took
///   the same lock, or published the same snapshot);
/// - a snapshot that becomes the newest is not built on the one that was
///   the newest (a lost save).
///
/// Wrap one store and share the result among every host of a test, so it
/// sees all of their writes.
pub struct Watched {
    inner: SharedStore,
    seen: std::sync::Mutex<Seen>,
}

#[derive(Default)]
struct Seen {
    /// Counts calls, to tell which write finished before which read began.
    clock: u64,
    /// Files that exist, by path, with when their write finished.
    written: std::collections::HashMap<String, u64>,
    newest: Option<crate::ids::ManifestId>,
}

impl Watched {
    pub fn around(inner: SharedStore) -> SharedStore {
        std::sync::Arc::new(Self {
            inner,
            seen: std::sync::Mutex::new(Seen::default()),
        })
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// When a call begins.
    fn begin(&self) -> u64 {
        let mut seen = self.seen();
        seen.clock += 1;
        seen.clock
    }

    /// A write of `path` finished.
    fn written(&self, path: &str) {
        let mut seen = self.seen();
        seen.clock += 1;
        let now = seen.clock;
        seen.written.insert(path.to_string(), now);
    }

    /// A new file was created at `path`; `bytes` are what it holds.
    fn created(&self, path: &str, bytes: &[u8]) {
        if self.seen().written.contains_key(path) {
            panic!("the store: {path} was created twice");
        }
        if let Some(name) = path.strip_prefix(&format!("{}/", snapshot::MANIFESTS)) {
            self.published(path, name, bytes);
        }
        self.written(path);
    }

    /// The parent a new snapshot names must be the newest one, if the new
    /// one sorts after it.
    fn published(&self, path: &str, name: &str, bytes: &[u8]) {
        let Some(id) = crate::ids::ManifestId::from_file_name(name) else {
            return;
        };
        // A damaged manifest (some tests write one on purpose) names no
        // parent anyone builds on.
        let Ok(manifest) = serde_json::from_slice::<Manifest>(bytes) else {
            return;
        };
        let parent = manifest
            .parent
            .and_then(|p| crate::ids::ManifestId::from_file_name(&format!("{p}.json")));
        let mut seen = self.seen();
        if seen.newest.is_none_or(|newest| id > newest) {
            if parent != seen.newest {
                panic!(
                    "a lost save: {path} builds on {parent:?}, but the newest snapshot is {:?}",
                    seen.newest
                );
            }
            seen.newest = Some(id);
        }
    }

    /// A read that began at `began` found `found` in place of `path`.
    fn read(&self, began: u64, path: &str, found: bool) {
        let seen = self.seen();
        if !found && seen.written.get(path).is_some_and(|&at| at < began) {
            panic!("the store: a read missed {path}, written before the read began");
        }
    }
}

#[async_trait::async_trait]
impl crate::realm::store::Store for Watched {
    fn now(&self) -> jiff::Timestamp {
        self.inner.now()
    }

    async fn list(
        &self,
        dir: &str,
    ) -> crate::realm::store::Result<Vec<crate::realm::store::Entry>> {
        let began = self.begin();
        let entries = self.inner.list(dir).await?;
        let names: std::collections::HashSet<&str> =
            entries.iter().map(|e| e.name.as_str()).collect();
        let written: Vec<String> = self
            .seen()
            .written
            .keys()
            .filter(|p| p.rsplit_once('/').is_some_and(|(d, _)| d == dir))
            .cloned()
            .collect();
        for path in written {
            let name = path.rsplit_once('/').map_or("", |(_, n)| n);
            self.read(began, &path, names.contains(name));
        }
        Ok(entries)
    }

    async fn stat(
        &self,
        path: &str,
    ) -> crate::realm::store::Result<Option<crate::realm::store::Entry>> {
        let began = self.begin();
        let entry = self.inner.stat(path).await?;
        self.read(began, path, entry.is_some());
        Ok(entry)
    }

    async fn read(&self, path: &str) -> crate::realm::store::Result<Option<Vec<u8>>> {
        let began = self.begin();
        let bytes = self.inner.read(path).await?;
        Watched::read(self, began, path, bytes.is_some());
        Ok(bytes)
    }

    async fn create_new(&self, path: &str, bytes: Vec<u8>) -> crate::realm::store::Result<bool> {
        let created = self.inner.create_new(path, bytes.clone()).await?;
        if created {
            self.created(path, &bytes);
        }
        Ok(created)
    }

    async fn put(&self, path: &str, bytes: Vec<u8>) -> crate::realm::store::Result<()> {
        self.inner.put(path, bytes).await?;
        self.written(path);
        Ok(())
    }

    async fn upload_new(&self, path: &str, file: &Path) -> crate::realm::store::Result<bool> {
        let created = self.inner.upload_new(path, file).await?;
        if created {
            // Only a manifest's bytes are checked; blobs can be large.
            let manifest = path.starts_with(&format!("{}/", snapshot::MANIFESTS));
            let bytes = if manifest {
                std::fs::read(file).unwrap_or_default()
            } else {
                Vec::new()
            };
            self.created(path, &bytes);
        }
        Ok(created)
    }

    async fn download(&self, path: &str, to: &Path) -> crate::realm::store::Result<()> {
        self.inner.download(path, to).await
    }

    /// A file being deleted may or may not be seen until the delete
    /// finishes, so it is forgotten as the delete begins.
    async fn delete(&self, path: &str) -> crate::realm::store::Result<()> {
        self.seen().written.remove(path);
        self.inner.delete(path).await
    }
}

#[cfg(test)]
mod watched_tests {
    use super::*;
    use crate::ids::ManifestId;
    use crate::realm::store::{Entry, LocalStore, Result, Store};
    use std::sync::Arc;

    fn manifest(lock: u64, parent: Option<ManifestId>) -> (String, Vec<u8>) {
        let id = ManifestId {
            generation: Generation::from(lock),
            seq: 1,
        };
        let manifest = Manifest {
            parent: parent.map(|p| p.file_name().trim_end_matches(".json").to_string()),
            ..Manifest::default()
        };
        (
            format!("{}/{}", snapshot::MANIFESTS, id.file_name()),
            serde_json::to_vec(&manifest).unwrap(),
        )
    }

    /// A snapshot that skips the newest one is a lost save.
    #[tokio::test]
    #[should_panic(expected = "a lost save")]
    async fn a_snapshot_that_skips_the_newest_fails_the_test() {
        let dir = tempfile::tempdir().unwrap();
        let store = Watched::around(Arc::new(LocalStore::new(dir.path())));
        let (first, bytes) = manifest(1, None);
        store.create_new(&first, bytes).await.unwrap();
        // Built on nothing, though snapshot 1 is the newest.
        let (second, bytes) = manifest(2, None);
        store.create_new(&second, bytes).await.unwrap();
    }

    /// A store that forgets what it lists, as a stale cache would.
    struct Forgetful(LocalStore);

    #[async_trait::async_trait]
    impl Store for Forgetful {
        fn now(&self) -> jiff::Timestamp {
            self.0.now()
        }
        async fn list(&self, _: &str) -> Result<Vec<Entry>> {
            Ok(Vec::new())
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
        async fn upload_new(&self, path: &str, file: &Path) -> Result<bool> {
            self.0.upload_new(path, file).await
        }
        async fn download(&self, path: &str, to: &Path) -> Result<()> {
            self.0.download(path, to).await
        }
        async fn delete(&self, path: &str) -> Result<()> {
            self.0.delete(path).await
        }
    }

    #[tokio::test]
    #[should_panic(expected = "a read missed")]
    async fn a_stale_listing_fails_the_test() {
        let dir = tempfile::tempdir().unwrap();
        let store = Watched::around(Arc::new(Forgetful(LocalStore::new(dir.path()))));
        store
            .put("locks/000001.json", b"{}".to_vec())
            .await
            .unwrap();
        store.list("locks").await.unwrap();
    }
}
