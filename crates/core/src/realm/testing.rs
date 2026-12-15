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
use crate::realm::trace::{self, manifest_id, snap_id};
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
        let origin = self.origin.0;
        trace::machine_steps(self.machine.take_log(), &self.me.machine, |at| {
            origin + Duration::from_millis(at)
        });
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
                    match snapshot::pull(store, &world.dir, None, &progress::silent()).await {
                        Ok(pulled) => {
                            world.state = LocalState::load(&world.dir);
                            Event::Pulled {
                                base: pulled.manifest.map(|m| snap_id(m.id())),
                            }
                        }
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

/// Checks the steps the code took against the host lock's model
/// (specs/hostlock/TraceHostLock.tla). Writes the trace to
/// `target/spec-traces/<name>`; runs TLC on it if `BALEYA_TLC_JAR` names
/// `tla2tools.jar` (Java must be on the path).
pub fn replay_on_the_model(steps: &[trace::Step], name: &str, timing: Timing) {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir = root.join("target/spec-traces").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    for file in ["HostLock.tla", "TraceHostLock.tla"] {
        std::fs::copy(root.join("specs/hostlock").join(file), dir.join(file)).unwrap();
    }
    std::fs::write(dir.join("Trace.tla"), trace::to_tla(steps, "Trace", timing)).unwrap();
    std::fs::write(
        dir.join("TraceHostLock.cfg"),
        "SPECIFICATION Spec\nINVARIANTS Unfinished OneServer NoFork\n",
    )
    .unwrap();
    let Ok(jar) = std::env::var("BALEYA_TLC_JAR") else {
        println!("trace in {}; set BALEYA_TLC_JAR to check it", dir.display());
        return;
    };
    let out = std::process::Command::new("java")
        .args(["-cp", &jar, "tlc2.TLC", "-deadlock", "-workers", "1"])
        .args(["-config", "TraceHostLock.cfg", "-metadir"])
        .arg(dir.join("states"))
        .arg("TraceHostLock.tla")
        .current_dir(&dir)
        .output()
        .expect("could not run java");
    let _ = std::fs::remove_dir_all(dir.join("states"));
    let said = String::from_utf8_lossy(&out.stdout);
    std::fs::write(dir.join("tlc.out"), said.as_bytes()).unwrap();
    if said.contains("Invariant Unfinished is violated") {
        println!(
            "the model can take every step of the trace ({} steps)",
            steps.len()
        );
        return;
    }
    let matched = said.lines().rfind(|l| l.contains("\"matched\""));
    let next = matched
        .and_then(|l| l.split(',').nth(1))
        .and_then(|n| n.trim().parse::<usize>().ok())
        .unwrap_or(0);
    panic!(
        "the model cannot take step {} of the trace: {:?}\n(last matched: {})\nTLC said:\n{}\nsee {}",
        next + 1,
        steps.get(next),
        matched.unwrap_or("none"),
        said.lines()
            .rev()
            .take(15)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n"),
        dir.display()
    );
}
