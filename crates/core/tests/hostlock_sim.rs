//! Simulation: real lock machines in a pretend world full of faults.
//!
//! Three computers host one realm on a pretend OneDrive. The test plays the
//! shell for each: it carries out every order, but with faults chosen at
//! random from a seed. Requests land late (up to `max_delay`), never land,
//! or land with their answer lost. Computers crash, sleep (their clock jumps
//! ahead), and lose their connection. Players ask to stop.
//!
//! After every step the test checks both promises on the pretend world,
//! and that no machine asks to be woken again at once (the shell would
//! spin); at the end, that every host asked to stop has finished.
//! The promises:
//! at most one server serves under a fresh lease (a server still stopping
//! after its lease ran out can no longer publish anything), and every new
//! snapshot builds on the newest one. Then it replays each run on the TLA+ model (as the live crash and
//! cut tests do) when `BALEYA_TLC_JAR` names `tla2tools.jar`.
//!
//! `BALEYA_SIM_RUNS` sets how many seeds run (default 20); `BALEYA_SIM_SEED`
//! runs one seed only, to chase a failure.

use baleya_core::realm::hostlock::Timing;
use baleya_core::realm::testing;
use baleya_core::realm::trace::{self, Outside, Request, Step};
use baleya_lock::{Event, LockMachine, Mode, Newest, Order, Settings, SnapId, Why};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::time::Duration;

const TIMING: Timing = Timing {
    beat_every: Duration::from_secs(1),
    stale_after: Duration::from_secs(12),
    max_delay: Duration::from_secs(4),
};
const HOSTS: usize = 3;
/// How long each run lasts, on the pretend clock.
const RUN: u64 = 6 * 60_000;

/// A small, fixed random source, so a seed always replays the same run.
struct Dice(u64);

impl Dice {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
    /// True one time in `n`.
    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }
}

/// The pretend OneDrive, with the store's clock: the run's.
#[derive(Default)]
struct Store {
    /// Lock number → who took it.
    locks: BTreeMap<u64, usize>,
    /// Lock number → when its heartbeat (or the lock) last changed, and
    /// whether it was let go.
    beats: BTreeMap<u64, (u64, bool)>,
    /// Snapshot → the one it builds on.
    /// Snapshot → the one it builds on, and the world it holds.
    snaps: BTreeMap<(u64, u64), ((u64, u64), u64)>,
}

impl Store {
    fn highest(&self) -> Option<u64> {
        self.locks.keys().next_back().copied()
    }

    fn newest_snap(&self) -> (u64, u64) {
        self.snaps.keys().next_back().copied().unwrap_or((0, 0))
    }

    /// What a listing finds, as `hostlock::newest` and `newest_number`
    /// report it.
    fn newest(&self, why: Why, me: usize, now: u64, stale: u64) -> Option<Newest> {
        let lock = self.highest()?;
        if why != Why::Take {
            let (l, seq) = self.newest_snap();
            let snap = (why == Why::Publish && l > 0).then_some(SnapId { lock: l, seq });
            return Some(Newest {
                lock,
                ours: false,
                released: false,
                age: 0,
                snap,
            });
        }
        let (at, released) = self.beats[&lock];
        let live = !released && now - at <= stale;
        Some(Newest {
            lock,
            ours: self.locks[&lock] == me,
            released: false,
            age: if live { 0 } else { stale + 1 },
            snap: None,
        })
    }
}

/// What a request does to the store when it lands.
#[derive(Clone, Copy, Debug)]
enum Write {
    Lock(u64),
    Beat(u64),
    Release(u64),
    /// The snapshot, its parent, and the world it holds.
    Snap(SnapId, Option<SnapId>, u64),
}

#[derive(Clone, Copy, Debug)]
enum Happening {
    /// A request reaches the store.
    /// `answer`: when the answer comes, and what it says if the store
    /// took the write as asked.
    Land {
        host: usize,
        life: u64,
        write: Write,
        sent: u64,
        answer: Option<(u64, Event)>,
    },
    /// A request that never lands; its host is about to hear so.
    Lose {
        host: usize,
        write: Write,
        sent: u64,
    },
    /// An event reaches a host.
    Tell {
        host: usize,
        life: u64,
        event: Event,
    },
    /// A request lands now and answers by what the store says.
    Read {
        host: usize,
        life: u64,
        why: Why,
    },
    Pull {
        host: usize,
        life: u64,
    },
    StopAsked {
        host: usize,
    },
    Crash {
        host: usize,
    },
    Start {
        host: usize,
    },
    Sleep {
        host: usize,
        until: u64,
    },
    Wake {
        host: usize,
    },
    Disconnect {
        host: usize,
    },
    Reconnect {
        host: usize,
    },
}

struct Host {
    name: String,
    machine: Option<LockMachine>,
    /// Bumped on each crash: answers to an earlier life are lost.
    life: u64,
    awake: bool,
    online: bool,
    server: bool,
    /// The world here, as a number that changes with every edit; the one
    /// the last snapshot the shell wrote holds (`LocalState::remote`); and
    /// the one being published.
    world: u64,
    remote: u64,
    sending: u64,
    /// Events that came while asleep.
    inbox: Vec<Event>,
}

struct World {
    t: u64,
    dice: Dice,
    store: Store,
    hosts: Vec<Host>,
    queue: BinaryHeap<Reverse<(u64, u64, usize)>>,
    happenings: Vec<Happening>,
    steps: Vec<Step>,
    settings: Settings,
    /// Edits made so far, to name each world.
    edits: u64,
    /// For the failure message.
    log: Vec<String>,
}

impl World {
    fn new(seed: u64) -> Self {
        let timing = TIMING.machine();
        let settings = Settings {
            timing,
            tunnel: false,
            check_every: 2_000,
            min_gap: 0,
        };
        let hosts = (0..HOSTS)
            .map(|i| Host {
                name: format!("h{i}"),
                machine: None,
                life: 0,
                awake: true,
                online: true,
                server: false,
                world: 0,
                remote: 0,
                sending: 0,
                inbox: Vec::new(),
            })
            .collect();
        let mut world = Self {
            t: 0,
            dice: Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
            store: Store::default(),
            hosts,
            queue: BinaryHeap::new(),
            happenings: Vec::new(),
            steps: Vec::new(),
            settings,
            edits: 0,
            log: Vec::new(),
        };
        for host in 0..HOSTS {
            let at = world.dice.below(20_000);
            world.at(at, Happening::Start { host });
        }
        world
    }

    fn max_delay(&self) -> u64 {
        self.settings.timing.max_delay
    }

    fn at(&mut self, t: u64, happening: Happening) {
        let id = self.happenings.len();
        self.happenings.push(happening);
        self.queue.push(Reverse((t.max(self.t), id as u64, id)));
    }

    fn outside(&mut self, host: usize, what: Outside) {
        let name = self.hosts[host].name.clone();
        self.steps.push(what.at(&name, self.t));
        self.log
            .push(format!("{:>7} {name} {}", self.t, what.name()));
    }

    /// Tells a host something, and carries out its orders.
    fn tell(&mut self, host: usize, event: Event) {
        let h = &mut self.hosts[host];
        let Some(machine) = h.machine.as_mut() else {
            return;
        };
        if !h.awake {
            h.inbox.push(event);
            return;
        }
        let orders = machine.handle(self.t, event);
        let logged = machine.take_log();
        let done = machine.outcome();
        let name = h.name.clone();
        self.log.push(format!("{:>7} {name} <- {event:?}", self.t));
        for step in trace::logged_steps(logged, &name) {
            self.log.push(format!(
                "{:>7} {name} step {} {}",
                self.t, step.action, step.generation
            ));
            self.steps.push(step);
        }
        for order in orders {
            self.log.push(format!("{:>7} {name} -> {order:?}", self.t));
            self.carry_out(host, order);
        }
        if let Some(outcome) = done {
            self.log
                .push(format!("{:>7} {name} ended: {outcome:?}", self.t));
            let h = &mut self.hosts[host];
            h.machine = None;
            h.server = false;
            // Hosts again a while later.
            let at = self.t + 5_000 + self.dice.below(60_000);
            self.at(at, Happening::Start { host });
        }
    }

    fn soon(&mut self) -> u64 {
        self.t + 1 + self.dice.below(200)
    }

    /// A request to the store: it lands within `max_delay`, or never; its
    /// answer may be lost even when it lands.
    fn request(&mut self, host: usize, write: Write, ok: Event, failed: Event) {
        let life = self.hosts[host].life;
        let sent = self.t;
        let tell_failed = |world: &mut Self, at: u64| {
            world.at(at, Happening::Lose { host, write, sent });
            world.at(
                at,
                Happening::Tell {
                    host,
                    life,
                    event: failed,
                },
            );
        };
        if !self.hosts[host].online {
            let at = self.soon();
            return tell_failed(self, at);
        }
        let land = self.t + self.dice.below(self.max_delay() + 1);
        let answer_at = land + self.dice.below(self.t + self.max_delay() + 1 - land);
        match self.dice.below(10) {
            // Never lands.
            0 => tell_failed(self, answer_at),
            // Lands; the answer is lost.
            1 => {
                self.at(
                    land,
                    Happening::Land {
                        host,
                        life,
                        write,
                        sent,
                        answer: None,
                    },
                );
                self.at(
                    answer_at,
                    Happening::Tell {
                        host,
                        life,
                        event: failed,
                    },
                );
            }
            _ => self.at(
                land,
                Happening::Land {
                    host,
                    life,
                    write,
                    sent,
                    answer: Some((answer_at, ok)),
                },
            ),
        }
    }

    /// Records, for the replay, that a request landed or never will.
    fn store_step(&mut self, host: usize, write: Write, landed: bool, sent: u64) {
        let (kind, lock) = match write {
            Write::Lock(lock) => (Request::Lock, lock),
            Write::Beat(lock) => (Request::Beat, lock),
            Write::Release(lock) => (Request::Release, lock),
            Write::Snap(id, _, _) => (Request::Snap, id.lock),
        };
        let name = self.hosts[host].name.clone();
        self.steps
            .push(Step::store(self.t, &name, kind, landed, lock, sent));
    }

    fn carry_out(&mut self, host: usize, order: Order) {
        let life = self.hosts[host].life;
        let soon = self.soon();
        match order {
            Order::ListLocks { why } => {
                if !self.hosts[host].online {
                    let event = Event::LocksFailed { why, denied: false };
                    return self.at(soon, Happening::Tell { host, life, event });
                }
                let at = self.t + self.dice.below(self.max_delay() + 1);
                if self.dice.one_in(10) {
                    let event = Event::LocksFailed { why, denied: false };
                    self.at(at, Happening::Tell { host, life, event });
                } else {
                    self.at(at, Happening::Read { host, life, why });
                }
            }
            Order::CreateLock { lock } => self.request(
                host,
                Write::Lock(lock),
                Event::LockCreated { lock },
                Event::LockFailed { lock },
            ),
            Order::WriteBeat { lock, sent, .. } => self.request(
                host,
                Write::Beat(lock),
                Event::BeatWritten { lock, sent },
                Event::BeatFailed {
                    lock,
                    sent,
                    denied: false,
                },
            ),
            Order::Release { lock } => self.request(
                host,
                Write::Release(lock),
                Event::Released,
                Event::ReleaseFailed,
            ),
            Order::Publish { id, parent } => self.request(
                host,
                Write::Snap(id, parent, self.hosts[host].sending),
                Event::ManifestWritten { id },
                Event::ManifestFailed { id, retry: true },
            ),
            Order::DeleteOlderLocks { .. } => {}
            Order::Pull => {
                if self.hosts[host].online {
                    self.at(soon, Happening::Pull { host, life });
                } else {
                    self.at(
                        soon,
                        Happening::Tell {
                            host,
                            life,
                            event: Event::PullFailed,
                        },
                    );
                }
            }
            Order::Adopt => self.at(
                soon,
                Happening::Tell {
                    host,
                    life,
                    event: Event::AdoptRefused,
                },
            ),
            Order::StartServer => {
                self.at(
                    soon,
                    Happening::Tell {
                        host,
                        life,
                        event: Event::ServerStarted,
                    },
                );
                self.at(
                    soon + 100,
                    Happening::Tell {
                        host,
                        life,
                        event: Event::ServerReady,
                    },
                );
            }
            Order::StopServer => {
                let at = soon + self.dice.below(2_000);
                self.at(
                    at,
                    Happening::Tell {
                        host,
                        life,
                        event: Event::ServerExited,
                    },
                );
            }
            Order::KillServer => {
                // Killed at once: the server writes nothing more.
                self.hosts[host].server = false;
                self.at(
                    soon,
                    Happening::Tell {
                        host,
                        life,
                        event: Event::ServerExited,
                    },
                );
            }
            Order::OpenTunnel => self.at(
                soon,
                Happening::Tell {
                    host,
                    life,
                    event: Event::TunnelOpenFailed,
                },
            ),
            Order::CloseTunnel => {}
            Order::ProbeTunnel => self.at(
                soon,
                Happening::Tell {
                    host,
                    life,
                    event: Event::ProbeFailed,
                },
            ),
            Order::CheckWorld => {
                // Players change the world now and then.
                if self.hosts[host].server && !self.dice.one_in(3) {
                    self.edits += 1;
                    self.hosts[host].world = self.edits;
                }
                let changed = self.hosts[host].world != self.hosts[host].remote;
                self.at(
                    soon,
                    Happening::Tell {
                        host,
                        life,
                        event: Event::WorldChecked { changed },
                    },
                );
            }
            Order::Stage { force, .. } => {
                self.hosts[host].sending = self.hosts[host].world;
                let h = &self.hosts[host];
                let event = if h.online {
                    Event::Staged {
                        changed: force || h.world != h.remote,
                    }
                } else {
                    Event::StageFailed { retry: true }
                };
                self.at(soon, Happening::Tell { host, life, event });
            }
            Order::Prune => self.at(
                soon,
                Happening::Tell {
                    host,
                    life,
                    event: Event::Pruned,
                },
            ),
            Order::SetAside => self.at(
                soon,
                Happening::Tell {
                    host,
                    life,
                    event: Event::SetAsideDone,
                },
            ),
            Order::Tell { .. } => {}
        }
    }

    /// Applies a request that reached the store; checks no lost saves.
    /// Says what the store answered, if not what was asked.
    fn land(&mut self, host: usize, write: Write) -> Option<Event> {
        let t = self.t;
        let store = &mut self.store;
        let event = match write {
            Write::Lock(lock) => match store.locks.entry(lock) {
                std::collections::btree_map::Entry::Occupied(_) => Some(Event::LockExists { lock }),
                std::collections::btree_map::Entry::Vacant(free) => {
                    free.insert(host);
                    store.beats.insert(lock, (t, false));
                    None
                }
            },
            Write::Beat(lock) => {
                let released = store.beats.get(&lock).is_some_and(|b| b.1);
                store.beats.insert(lock, (t, released));
                None
            }
            Write::Release(lock) => {
                store.beats.insert(lock, (t, true));
                None
            }
            Write::Snap(id, parent, content) => {
                let key = (id.lock, id.seq);
                if store.snaps.contains_key(&key) {
                    Some(Event::ManifestExists { id })
                } else {
                    let newest = store.newest_snap();
                    let parent = parent.map(|p| (p.lock, p.seq)).unwrap_or((0, 0));
                    if key > newest && parent != newest {
                        self.fail(&format!(
                            "a lost save: snapshot {key:?} builds on {parent:?}, but the newest is {newest:?}"
                        ));
                    }
                    self.store.snaps.insert(key, (parent, content));
                    None
                }
            }
        };
        self.log.push(format!(
            "{:>7} store: {write:?} from h{host} landed",
            self.t
        ));
        event
    }

    fn fail(&self, why: &str) -> ! {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
        let _ = std::fs::create_dir_all(&root);
        let _ = std::fs::write(root.join("sim-failure.log"), self.log.join("\n"));
        let tail: Vec<&String> = self.log.iter().rev().take(80).collect();
        let tail: Vec<&str> = tail.into_iter().rev().map(|s| s.as_str()).collect();
        panic!("{why}\nlast steps:\n{}", tail.join("\n"));
    }

    fn check_one_server(&self) {
        let serving: Vec<&str> = self
            .hosts
            .iter()
            .filter(|h| h.server && h.awake && h.machine.as_ref().is_some_and(|m| m.fresh()))
            .map(|h| h.name.as_str())
            .collect();
        if serving.len() > 1 {
            self.fail(&format!("two servers at once: {serving:?}"));
        }
    }

    fn happen(&mut self, happening: Happening) {
        match happening {
            Happening::Land {
                host,
                life,
                write,
                sent,
                answer,
            } => {
                self.store_step(host, write, true, sent);
                let said = self.land(host, write);
                if let Some((at, ok)) = answer {
                    let event = said.unwrap_or(ok);
                    self.at(at, Happening::Tell { host, life, event });
                }
            }
            Happening::Lose { host, write, sent } => self.store_step(host, write, false, sent),
            Happening::Tell { host, life, event } => {
                if self.hosts[host].life == life {
                    if let Event::ServerStarted = event {
                        self.hosts[host].server = true;
                    }
                    if let Event::ServerExited = event {
                        self.hosts[host].server = false;
                    }
                    // The shell remembers what it wrote, whatever the
                    // machine makes of the answer.
                    if let Event::ManifestWritten { .. } = event {
                        self.hosts[host].remote = self.hosts[host].sending;
                    }
                    self.tell(host, event);
                }
            }
            Happening::Read { host, life, why } => {
                if self.hosts[host].life == life {
                    let stale = self.settings.timing.stale_after;
                    let newest = self.store.newest(why, host, self.t, stale);
                    let at = self.t + self.dice.below(self.max_delay() / 2 + 1);
                    self.at(
                        at,
                        Happening::Tell {
                            host,
                            life,
                            event: Event::Locks { why, newest },
                        },
                    );
                }
            }
            Happening::Pull { host, life } => {
                if self.hosts[host].life == life {
                    let (lock, seq) = self.store.newest_snap();
                    let base = (lock > 0).then_some(SnapId { lock, seq });
                    if let Some((_, content)) = self.store.snaps.get(&(lock, seq)) {
                        self.hosts[host].world = *content;
                        self.hosts[host].remote = *content;
                    }
                    self.tell(host, Event::Pulled { base });
                }
            }
            Happening::StopAsked { host } => self.tell(host, Event::StopAsked),
            Happening::Start { host } => {
                let h = &mut self.hosts[host];
                if h.machine.is_none() && self.t < RUN {
                    h.machine = Some(LockMachine::new(self.settings, Mode::Host, self.t));
                    self.tell(host, Event::Start);
                }
            }
            Happening::Crash { host } => {
                if self.hosts[host].machine.is_some() {
                    self.outside(host, Outside::Crash);
                    // It starts again awake.
                    if !self.hosts[host].awake {
                        self.outside(host, Outside::Wake);
                    }
                    let h = &mut self.hosts[host];
                    h.machine = None;
                    h.server = false;
                    h.life += 1;
                    h.inbox.clear();
                    h.awake = true;
                    let at = self.t + 1_000 + self.dice.below(30_000);
                    self.at(at, Happening::Start { host });
                }
            }
            Happening::Sleep { host, until } => {
                if self.hosts[host].awake && self.hosts[host].machine.is_some() {
                    self.outside(host, Outside::Sleep);
                    self.hosts[host].awake = false;
                    self.at(until, Happening::Wake { host });
                }
            }
            Happening::Wake { host } => {
                if !self.hosts[host].awake {
                    self.outside(host, Outside::Wake);
                    self.hosts[host].awake = true;
                    self.tell(host, Event::Tick);
                    let inbox = std::mem::take(&mut self.hosts[host].inbox);
                    for event in inbox {
                        self.tell(host, event);
                    }
                }
            }
            Happening::Disconnect { host } => {
                if self.hosts[host].online {
                    self.outside(host, Outside::Disconnect);
                    self.hosts[host].online = false;
                    let at = self.t + self.dice.below(40_000);
                    self.at(at, Happening::Reconnect { host });
                }
            }
            Happening::Reconnect { host } => {
                if !self.hosts[host].online {
                    self.outside(host, Outside::Reconnect);
                    self.hosts[host].online = true;
                }
            }
        }
    }

    /// Faults now and then.
    fn mischief(&mut self) {
        let host = self.dice.below(HOSTS as u64) as usize;
        let at = self.t + self.dice.below(10_000);
        let happening = match self.dice.below(8) {
            0 => Happening::Crash { host },
            1 | 2 => Happening::Sleep {
                host,
                until: at + self.dice.below(40_000),
            },
            3 | 4 => Happening::Disconnect { host },
            _ => Happening::StopAsked { host },
        };
        self.at(at, happening);
    }

    fn run(&mut self) {
        let watch = TIMING.watch_every().as_millis() as u64;
        let mut next_mischief = 10_000;
        while self.t < RUN + 120_000 {
            if self.t >= next_mischief && self.t < RUN {
                self.mischief();
                next_mischief = self.t + 5_000 + self.dice.below(20_000);
            }
            if self.t >= RUN {
                // Wind down: everyone stops.
                for host in 0..HOSTS {
                    if self.hosts[host].machine.is_some() && self.dice.one_in(20) {
                        self.at(self.t, Happening::StopAsked { host });
                    }
                }
            }
            // The next thing to happen: a happening, a deadline, or a look
            // at the clock, as the shell's loop wakes.
            let mut next = self.t + watch;
            for h in &self.hosts {
                if let (Some(m), true) = (&h.machine, h.awake) {
                    next = next.min(m.next_deadline().max(self.t + 1));
                }
            }
            if let Some(Reverse((t, _, _))) = self.queue.peek() {
                next = next.min(*t);
            }
            self.t = next;
            while let Some(Reverse((t, _, id))) = self.queue.peek().copied() {
                if t > self.t {
                    break;
                }
                self.queue.pop();
                let happening = self.happenings[id];
                self.happen(happening);
                self.check_one_server();
            }
            for host in 0..HOSTS {
                let due = match &self.hosts[host].machine {
                    Some(m) => self.hosts[host].awake && m.next_deadline() <= self.t,
                    None => false,
                };
                if due {
                    self.tell(host, Event::Tick);
                    self.check_one_server();
                    // Everything due is done: the machine must not ask to
                    // be woken again at once, or the shell would spin.
                    if let Some(m) = &self.hosts[host].machine
                        && self.hosts[host].awake
                        && m.next_deadline() <= self.t
                    {
                        self.fail(&format!("h{host} asks to be woken now, again: a busy loop"));
                    }
                }
            }
        }
    }
}

fn runs() -> Vec<u64> {
    if let Ok(seed) = std::env::var("BALEYA_SIM_SEED") {
        return vec![seed.parse().expect("BALEYA_SIM_SEED is a number")];
    }
    let n = std::env::var("BALEYA_SIM_RUNS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(20);
    (1..=n).collect()
}

#[test]
fn lock_machines_keep_their_promises_through_random_faults() {
    for seed in runs() {
        let mut world = World::new(seed);
        world.run();
        if std::env::var("BALEYA_SIM_LOG").is_ok() {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
            let _ = std::fs::write(root.join(format!("sim-{seed}.log")), world.log.join("\n"));
        }
        // Liveness: asked to stop, every host finishes (lets go, or keeps
        // its world) within the two minutes the run winds down for.
        for h in &world.hosts {
            if let Some(m) = &h.machine {
                world.fail(&format!(
                    "seed {seed}: {} never finished: {:?}",
                    h.name, m.stage
                ));
            }
        }
        let snaps = world.store.snaps.len();
        let locks = world.store.locks.len();
        println!(
            "seed {seed}: {} steps, {locks} locks, {snaps} snapshots",
            world.steps.len()
        );
        assert!(locks > 0, "seed {seed}: nobody ever hosted");
        testing::replay_on_the_model(&world.steps, &format!("sim-{seed}"), TIMING);
    }
}
