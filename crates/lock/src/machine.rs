//! The host lock as a pure state machine.
//!
//! [`LockMachine`] makes every decision about hosting a realm: when to take
//! the lock, when the lease is fresh enough to start the server or publish
//! a snapshot, when to stop, set the world aside, or let go. It reads no
//! clock, touches no file and awaits nothing. Its caller, the shell in
//! `baleya-core`'s `realm::host`, tells it what happened ([`Event`]) and
//! the time, and carries out what it asks for ([`Order`]).
//!
//! The proofs in [`crate::refine`] show that every call of
//! [`LockMachine::handle`] is a step of the model in [`crate::model`], where
//! "one server" and "no lost saves" are proved.
//!
//! Times are milliseconds on this computer's clock, as the shell reads it:
//! the larger of the steady and the wall clock, never going back.

#[allow(unused_imports)]
use vstd::prelude::*;

verus! {

/// No deadline.
pub const NEVER: u64 = u64::MAX;

/// Times past this are never reached: 146 million years of milliseconds.
pub const END_OF_TIME: u64 = 0x1000_0000_0000_0000;

/// `a + b`, or [`NEVER`] if that would not fit.
pub fn add(a: u64, b: u64) -> (r: u64)
    ensures r == if a + b <= u64::MAX { (a + b) as u64 } else { u64::MAX },
{
    if a <= u64::MAX - b { a + b } else { u64::MAX }
}

/// `a - b`, or 0 if `b` is larger.
pub fn sub(a: u64, b: u64) -> (r: u64)
    ensures r == if a >= b { (a - b) as u64 } else { 0 },
{
    if a >= b { a - b } else { 0 }
}

pub fn min(a: u64, b: u64) -> (r: u64)
    ensures r == if a <= b { a } else { b },
{
    if a <= b { a } else { b }
}

/// The lock's timing, in milliseconds. See docs/HOSTLOCK.md.
#[derive(Clone, Copy)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub struct Timing {
    /// How often the host rewrites its heartbeat.
    pub beat_every: u64,
    /// A heartbeat older than this means the host is gone.
    pub stale_after: u64,
    /// The longest OneDrive may take to carry out a request once it is sent.
    pub max_delay: u64,
}

impl Timing {
    /// How old a lease may get before its host stops serving
    /// (`expires_after`): early enough that whatever it sent last lands
    /// before anyone may take over.
    pub fn fence(&self) -> (r: u64)
        ensures r == if self.stale_after >= self.max_delay { (self.stale_after - self.max_delay) as u64 } else { 0 },
    {
        sub(self.stale_after, self.max_delay)
    }

    /// How long a host that took back its own live lock waits before it
    /// reads the realm: past the time any upload from before a crash could
    /// land.
    pub fn settle(&self) -> (r: u64)
        ensures self.max_delay < r || r == u64::MAX,
    {
        let extra = if self.max_delay / 6 > 0 { self.max_delay / 6 } else { 1 };
        add(self.max_delay, extra)
    }

    /// How long a fenced server may take to stop before it is killed: two
    /// thirds of `max_delay`, so the kill still comes before the lease's
    /// last requests could have landed.
    pub fn kill_after(&self) -> (r: u64)
        ensures 3 * r <= 2 * self.max_delay, r < self.max_delay || self.max_delay == 0,
    {
        (self.max_delay / 3) * 2
    }
}

/// How hosting goes, besides the lock.
#[derive(Clone, Copy)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub struct Settings {
    pub timing: Timing,
    /// Share the server through a tunnel; without one the realm never says
    /// it is running.
    pub tunnel: bool,
    /// How often to look for changed files while the server runs.
    pub check_every: u64,
    /// The least time between two saves while the server runs.
    pub min_gap: u64,
}

/// How often a fenced host tries to reach the realm again.
pub const RECONNECT_EVERY: u64 = 10_000;
/// Tries at taking a lock number before giving up, when others keep taking
/// the same number.
pub const TAKE_TRIES: u64 = 3;
/// Tries at the tunnel before hosting gives up, ten seconds apart.
pub const TUNNEL_TRIES: u64 = 3;
pub const TUNNEL_WAIT: u64 = 10_000;
/// Probes of a new tunnel that must pass in a row before the realm says it
/// is running, and the wait between them.
pub const PROBES_NEEDED: u64 = 3;
pub const PROBE_EVERY: u64 = 5_000;
/// After this long without passing, the host is told friends cannot reach
/// the tunnel yet. Probing goes on.
pub const PROBE_LIMIT: u64 = 180_000;
/// Tries at the last save, after the server stopped.
pub const SAVE_TRIES: u64 = 5;

/// The wait after the `tries`-th failed last save: 10, 20, 40, 80 seconds.
pub fn save_wait(tries: u64) -> u64 {
    if tries <= 1 { 10_000 } else if tries == 2 { 20_000 } else if tries == 3 { 40_000 } else { 80_000 }
}

/// A snapshot's name: the lock it was published under, and its number
/// under that lock.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub struct SnapId {
    pub lock: u64,
    pub seq: u64,
}

/// The newest lock in the realm, as a listing found it.
#[derive(Clone, Copy)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub struct Newest {
    pub lock: u64,
    /// Taken by this computer, signed in as the same account.
    pub ours: bool,
    /// Its heartbeat says it was let go.
    pub released: bool,
    /// How long since its heartbeat (or, without one, the lock) last
    /// changed, on the store's clock.
    pub age: u64,
}

/// Why the machine lists the locks; echoed back with the answer.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub enum Why {
    /// To take the lock.
    Take,
    /// Before a heartbeat: has someone taken over?
    Beat,
    /// Before publishing a snapshot.
    Publish,
    /// Before letting go.
    Release,
    /// After the lease ran out: did anyone take over meanwhile?
    Retake,
}

/// What the heartbeat says the host is doing.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub enum Said {
    Starting,
    /// Friends can join, through the tunnel the shell holds.
    Running,
    Saving,
}

/// Hosting a realm, or making one from a server on this computer.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub enum Mode {
    Host,
    /// Upload this computer's server as the realm's first snapshot.
    Adopt,
}

/// What happened. Each answers an [`Order`], except `Start`, `Tick`,
/// `StopAsked` and the server's and tunnel's own news.
#[derive(Clone, Copy)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub enum Event {
    Start,
    /// A deadline from [`LockMachine::next_deadline`] passed.
    Tick,
    /// The player asked to stop.
    StopAsked,
    Locks { why: Why, newest: Option<Newest> },
    /// `denied`: refused (signed out, or removed from the realm); trying
    /// again will not help.
    LocksFailed { why: Why, denied: bool },
    LockCreated { lock: u64 },
    /// Someone else created that number first.
    LockExists { lock: u64 },
    /// No answer. The lock may still be created.
    LockFailed { lock: u64 },
    BeatWritten { lock: u64, sent: u64 },
    BeatFailed { lock: u64, sent: u64, denied: bool },
    /// The world here now matches the realm's newest snapshot, `base`.
    Pulled { base: Option<SnapId> },
    PullFailed,
    /// The server folder is linked to the realm, which had no snapshot.
    Adopted,
    /// The realm already has a snapshot.
    AdoptRefused,
    AdoptFailed,
    ServerStarted,
    ServerStartFailed,
    /// The server accepts players.
    ServerReady,
    ServerExited,
    WorldChecked { changed: bool },
    /// The world is copied aside and its new files uploaded; `changed` is
    /// false if nothing differs from the snapshot it builds on.
    Staged { changed: bool },
    /// `retry`: the store was out of reach, so trying again may help.
    StageFailed { retry: bool },
    ManifestWritten { id: SnapId },
    /// That name is taken: an earlier try landed after all.
    ManifestExists { id: SnapId },
    ManifestFailed { id: SnapId, retry: bool },
    Pruned,
    Released,
    ReleaseFailed,
    SetAsideDone,
    SetAsideFailed,
    TunnelOpened,
    TunnelOpenFailed,
    /// Registered with Cloudflare.
    TunnelConnected,
    TunnelFailed,
    ProbeOk,
    ProbeFailed,
}

/// What the machine wants done.
#[derive(Clone, Copy)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub enum Order {
    ListLocks { why: Why },
    /// Create lock `lock`, only if it does not exist yet.
    CreateLock { lock: u64 },
    /// Rewrite lock `lock`'s heartbeat. `sent` is now, the time the lease
    /// counts from if it lands.
    WriteBeat { lock: u64, said: Said, sent: u64 },
    /// Let go of lock `lock`.
    Release { lock: u64 },
    /// Delete locks and heartbeats older than `lock`.
    DeleteOlderLocks { lock: u64 },
    /// Make the world here match the realm's newest snapshot.
    Pull,
    /// Link this computer's server to the realm, if it has no snapshot.
    Adopt,
    StartServer,
    StopServer,
    KillServer,
    OpenTunnel,
    CloseTunnel,
    ProbeTunnel,
    CheckWorld,
    /// Copy the world aside and upload its new files; `running` pauses the
    /// server's own saving while copying.
    Stage { running: bool },
    /// Publish the staged world as snapshot `id`, built on `parent`.
    Publish { id: SnapId, parent: Option<SnapId> },
    /// Delete old snapshots, keeping the newest.
    Prune,
    /// Copy the world here to a server of its own, unlinked from the realm.
    SetAside,
    Tell { news: News },
}

/// News for the player.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub enum News {
    Downloading,
    StartingServer,
    Ready,
    OpeningTunnel,
    CheckingTunnel,
    TunnelUp,
    TunnelDown,
    TunnelUnreachable,
    Stopping,
    Saving,
    Saved,
    SaveFailed,
    /// Lost touch too long: the server stopped, the world is kept.
    Expired,
    WaitingForRealm,
    BackInTouch,
    Lost,
}

/// How hosting ended.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub enum Outcome {
    /// Saved and let go.
    Done,
    /// Someone else hosts; this computer never held the lock.
    Held,
    /// Others kept taking the same lock number.
    Busy,
    /// Someone took over while this computer was away; nothing uploaded.
    Lost,
    /// The lease ran out before the server started.
    ExpiredBeforeStart,
    /// Someone else hosted meanwhile; this world was copied aside.
    SetAside,
    /// Stopped while out of touch; the world is kept on this computer.
    KeptHere,
    /// The world could not be uploaded; the lock is left to go stale.
    NotSaved,
    /// Friends could not join; stopped, saved and let go.
    NoTunnel,
    /// The heartbeat was refused; stopped, saved and let go.
    HeartbeatRefused,
    /// A step failed; the shell has the error.
    Failed { step: Step },
}

/// A step that can fail outright.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub enum Step {
    Locks,
    CreateLock,
    Pull,
    Adopt,
    AlreadyHosted,
    StartServer,
    Release,
    SetAside,
}

/// Why the server is stopping, which decides the outcome once let go.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub enum Ending {
    Asked,
    NoTunnel,
    HeartbeatRefused,
    Failed { step: Step },
}

/// The lease: lock `lock` is this computer's, confirmed by a request sent
/// at `last_ok`. It is fresh while younger than `Timing::fence`.
#[derive(Clone, Copy)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub struct Lease {
    pub lock: u64,
    pub last_ok: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub enum Stage {
    Idle,
    /// Listing the locks, to take the next.
    Looking,
    /// Creating lock `lock`, asked at `sent`.
    Taking { lock: u64, sent: u64, take_back: bool },
    /// Took back its own live lock; waits until `until` before reading.
    Settling { until: u64 },
    /// Downloading the newest snapshot (or adopting this computer's server).
    Pulling,
    /// The server runs, or starts, or stops.
    Running,
    /// The server stopped; saving the world, then letting go.
    Flushing,
    /// Letting go: checking for a newer lock (`sent` false), then saying so.
    Releasing { sent: bool },
    /// The lease ran out while the server ran; it is stopping.
    Fenced,
    /// Out of touch, the server gone: trying to reach the realm at `next_at`.
    Reconnecting { next_at: u64 },
    /// Back in touch: creating lock `lock`, asked at `sent`.
    Retaking { lock: u64, sent: u64 },
    /// Someone else took over; copying this world aside.
    SettingAside,
    /// Done, once the server has exited.
    Ending { outcome: Outcome },
    Done { outcome: Outcome },
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub enum Server {
    Off,
    Starting,
    Up,
    /// Asked to stop; killed at `kill_at`.
    Stopping { kill_at: u64 },
    Killed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub enum Save {
    Idle,
    Checking,
    Staging,
    /// Listing the locks before publishing.
    Confirming,
    Publishing { id: SnapId },
    Pruning,
    /// Waiting to try the last save again.
    Waiting { until: u64 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub enum Tunnel {
    Off,
    Opening,
    /// Opened; Cloudflare has not confirmed it yet.
    Registering,
    /// Registered; checking that friends can reach it. `passed` counts the
    /// probes passed in a row; one is out if `out`.
    Probing { passed: u64, since: u64, next_at: u64, out: bool, warned: bool },
    Up,
    /// Down; the next try at `until`.
    Waiting { until: u64 },
}

/// A step of the model, as the machine takes it: what `realm::trace`
/// records, and `specs/hostlock/TraceHostLock.tla` replays. The names are
/// the actions of `HostLock.tla`, or the answers to its requests.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub enum Action {
    Take,
    Retake,
    RetakeHeld,
    Took,
    Refused,
    LockDropped,
    GaveUp,
    Load,
    Beat,
    BeatOk,
    BeatDropped,
    Said,
    Lost,
    Publish,
    Published,
    PublishTaken,
    PublishDropped,
    Stop,
    Release,
    ReleaseLost,
    Released,
    SelfFence,
}

/// One step, at `at`, about lock `lock` and snapshots `snap` and `parent`.
#[derive(Clone, Copy)]
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub struct Logged {
    pub action: Action,
    pub at: u64,
    pub lock: u64,
    pub snap: Option<SnapId>,
    pub parent: Option<SnapId>,
}

/// See the module documentation.
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub struct LockMachine {
    pub settings: Settings,
    pub mode: Mode,
    /// The latest time it was told.
    pub now: u64,
    pub stage: Stage,
    pub lease: Option<Lease>,
    /// The lock whose lease ran out, while fenced.
    pub fenced: u64,
    /// A heartbeat check (`ListLocks { why: Beat }`) is out.
    pub checking: bool,
    pub next_beat: u64,
    pub said: Said,
    /// The snapshot the world here builds on, and the last snapshot number
    /// used under the current lock.
    pub base: Option<SnapId>,
    pub seq: u64,
    pub stop_asked: bool,
    pub ending: Ending,
    pub take_tries: u64,
    pub server: Server,
    pub save: Save,
    pub save_tries: u64,
    pub last_push: u64,
    pub next_check: u64,
    pub tunnel: Tunnel,
    pub tunnel_tries: u64,
    /// When the heartbeat now on its way was sent; [`NEVER`] if none is.
    /// Only its answer renews the lease: the heartbeat written to say what
    /// the server does ([`Action::Said`]) does not.
    pub beat_out: u64,
    /// The steps taken since [`LockMachine::take_log`].
    pub log: Vec<Logged>,
}

impl LockMachine {
    pub fn new(settings: Settings, mode: Mode, now: u64) -> (m: Self)
        ensures m.stage == Stage::Idle, m.lease is None, m.now == now,
    {
        LockMachine {
            settings,
            mode,
            now,
            stage: Stage::Idle,
            lease: None,
            fenced: 0,
            checking: false,
            next_beat: NEVER,
            said: Said::Starting,
            base: None,
            seq: 0,
            stop_asked: false,
            ending: Ending::Asked,
            take_tries: 0,
            server: Server::Off,
            save: Save::Idle,
            save_tries: 0,
            last_push: 0,
            next_check: NEVER,
            tunnel: Tunnel::Off,
            tunnel_tries: 0,
            beat_out: NEVER,
            log: Vec::new(),
        }
    }

    /// The steps taken since the last call.
    pub fn take_log(&mut self) -> Vec<Logged> {
        let mut out: Vec<Logged> = Vec::new();
        std::mem::swap(&mut out, &mut self.log);
        out
    }

    fn note(&mut self, action: Action, lock: u64) {
        self.log.push(Logged { action, at: self.now, lock, snap: None, parent: None });
    }

    fn note_snap(&mut self, action: Action, lock: u64, snap: Option<SnapId>, parent: Option<SnapId>) {
        self.log.push(Logged { action, at: self.now, lock, snap, parent });
    }

    /// Hosting is over.
    pub fn outcome(&self) -> Option<Outcome> {
        match self.stage {
            Stage::Done { outcome } => Some(outcome),
            _ => None,
        }
    }

    /// The lock this computer holds, if it holds one.
    pub fn generation(&self) -> Option<u64> {
        match self.lease {
            Some(lease) => Some(lease.lock),
            None => None,
        }
    }

    /// Whether the lease is young enough to act on, now.
    pub fn fresh(&self) -> bool {
        match self.lease {
            Some(lease) => sub(self.now, lease.last_ok) < self.settings.timing.fence(),
            None => false,
        }
    }

    /// When the machine next needs [`Event::Tick`], if nothing else happens
    /// first.
    pub fn next_deadline(&self) -> u64 {
        let mut at = NEVER;
        match self.lease {
            Some(lease) => {
                at = min(at, add(lease.last_ok, self.settings.timing.fence()));
                if !self.checking {
                    at = min(at, self.next_beat);
                }
            }
            None => {}
        }
        match self.stage {
            Stage::Settling { until } => at = min(at, until),
            Stage::Reconnecting { next_at } => at = min(at, next_at),
            _ => {}
        }
        match self.server {
            Server::Stopping { kill_at } => at = min(at, kill_at),
            _ => {}
        }
        match self.save {
            Save::Waiting { until } => at = min(at, until),
            Save::Idle => match self.stage {
                Stage::Running => at = min(at, self.next_check),
                _ => {}
            },
            _ => {}
        }
        match self.stage {
            Stage::Running => match self.tunnel {
                Tunnel::Waiting { until } => at = min(at, until),
                Tunnel::Probing { passed: _, since: _, next_at, out, warned: _ } => {
                    if !out {
                        at = min(at, next_at);
                    }
                }
                _ => {}
            },
            _ => {}
        }
        at
    }

    /// Takes in what happened at `now`; returns what to do, in order.
    pub fn handle(&mut self, now: u64, event: Event) -> (orders: Vec<Order>) {
        let mut orders: Vec<Order> = Vec::new();
        if now > self.now {
            self.now = now;
        }
        match self.stage {
            Stage::Done { outcome: _ } => return orders,
            _ => {}
        }
        // First of all: a lease too old to act on ends here.
        if self.lease.is_some() && !self.fresh() {
            self.fence(&mut orders);
        }
        self.on(event, &mut orders);
        self.poll(&mut orders);
        orders
    }

    // -----------------------------------------------------------------------
    // The lease
    // -----------------------------------------------------------------------

    /// The lease ran out: stop serving at once and keep the world. It is
    /// uploaded only under a new lock, if nobody took one meanwhile.
    fn fence(&mut self, orders: &mut Vec<Order>) {
        let lock = match self.lease {
            Some(lease) => lease.lock,
            None => return,
        };
        self.note(Action::SelfFence, lock);
        self.lease = None;
        self.checking = false;
        self.beat_out = NEVER;
        match self.stage {
            Stage::Settling { until: _ } | Stage::Pulling => {
                // Nothing was played, so there is nothing to keep.
                self.note(Action::GaveUp, lock);
                self.finish(Outcome::ExpiredBeforeStart, orders);
            }
            Stage::Running => {
                self.fenced = lock;
                orders.push(Order::Tell { news: News::Expired });
                self.close_tunnel(orders);
                self.save = Save::Idle;
                match self.server {
                    Server::Off => {
                        self.stage = Stage::Reconnecting { next_at: self.now };
                    }
                    Server::Stopping { kill_at: _ } | Server::Killed => {
                        self.stage = Stage::Fenced;
                    }
                    Server::Starting | Server::Up => {
                        self.stage = Stage::Fenced;
                        self.stop_server_within(self.settings.timing.kill_after(), orders);
                    }
                }
            }
            Stage::Flushing | Stage::Releasing { sent: _ } => {
                self.fenced = lock;
                self.save = Save::Idle;
                orders.push(Order::Tell { news: News::Expired });
                self.stage = Stage::Reconnecting { next_at: self.now };
            }
            _ => {}
        }
    }

    /// Someone took over: kill the server, upload nothing.
    fn lost(&mut self, orders: &mut Vec<Order>) {
        match self.lease {
            Some(lease) => self.note(Action::Lost, lease.lock),
            None => {}
        }
        self.lease = None;
        self.checking = false;
        self.save = Save::Idle;
        orders.push(Order::Tell { news: News::Lost });
        self.close_tunnel(orders);
        self.end_after_server(Outcome::Lost, orders);
    }

    fn end_after_server(&mut self, outcome: Outcome, orders: &mut Vec<Order>) {
        match self.server {
            Server::Off => self.finish(outcome, orders),
            Server::Killed => self.stage = Stage::Ending { outcome },
            _ => {
                orders.push(Order::KillServer);
                self.server = Server::Killed;
                self.stage = Stage::Ending { outcome };
            }
        }
    }

    fn finish(&mut self, outcome: Outcome, orders: &mut Vec<Order>) {
        match self.lease {
            // Let go of without releasing, as a crash does: the lock goes
            // stale, and this computer can take it straight back.
            Some(lease) => self.note(Action::GaveUp, lease.lock),
            None => {}
        }
        self.lease = None;
        self.checking = false;
        self.save = Save::Idle;
        self.close_tunnel(orders);
        self.stage = Stage::Done { outcome };
    }

    /// Says what the host is doing, in the heartbeat.
    fn announce(&mut self, said: Said, orders: &mut Vec<Order>) {
        self.said = said;
        match self.lease {
            Some(lease) => {
                self.note(Action::Said, lease.lock);
                orders.push(Order::WriteBeat { lock: lease.lock, said, sent: self.now });
            }
            None => {}
        }
    }

    /// Holds lock `lock`, confirmed by the request sent at `sent`.
    fn hold(&mut self, lock: u64, sent: u64, orders: &mut Vec<Order>) {
        self.note(Action::Took, lock);
        self.lease = Some(Lease { lock, last_ok: sent });
        self.seq = 0;
        self.checking = false;
        self.beat_out = NEVER;
        self.next_beat = add(self.now, self.settings.timing.beat_every);
        orders.push(Order::DeleteOlderLocks { lock });
    }

    fn is_newer(&self, newest: Option<Newest>) -> bool {
        match (newest, self.lease) {
            (Some(n), Some(lease)) => n.lock > lease.lock,
            _ => false,
        }
    }

    // -----------------------------------------------------------------------
    // Events
    // -----------------------------------------------------------------------

    fn on(&mut self, event: Event, orders: &mut Vec<Order>) {
        match event {
            Event::Start => match self.stage {
                Stage::Idle => self.look(orders),
                _ => {}
            },
            Event::Tick => {}
            Event::StopAsked => self.on_stop(orders),
            Event::Locks { why, newest } => match why {
                Why::Take => self.on_locks_take(newest, orders),
                Why::Beat => self.on_locks_beat(newest, orders),
                Why::Publish => self.on_locks_publish(newest, orders),
                Why::Release => self.on_locks_release(newest, orders),
                Why::Retake => self.on_locks_retake(newest, orders),
            },
            Event::LocksFailed { why, denied } => self.on_locks_failed(why, denied, orders),
            Event::LockCreated { lock } => self.on_lock_created(lock, orders),
            Event::LockExists { lock } => self.on_lock_exists(lock, orders),
            Event::LockFailed { lock } => self.on_lock_failed(lock, orders),
            Event::BeatWritten { lock, sent } => match self.lease {
                Some(lease) => {
                    if lease.lock == lock && sent == self.beat_out {
                        self.beat_out = NEVER;
                        self.note(Action::BeatOk, lock);
                        if sent > lease.last_ok && sent <= self.now {
                            self.lease = Some(Lease { lock, last_ok: sent });
                        }
                    }
                }
                None => {}
            },
            Event::BeatFailed { lock, sent, denied } => match self.lease {
                Some(lease) => {
                    if lease.lock == lock {
                        if sent == self.beat_out {
                            self.beat_out = NEVER;
                            self.note(Action::BeatDropped, lock);
                        }
                        if denied {
                            self.heartbeat_refused(orders);
                        }
                    }
                }
                None => {}
            },
            Event::Pulled { base } => match self.stage {
                Stage::Pulling => {
                    self.base = base;
                    if self.stop_asked {
                        self.begin_release(orders);
                    } else {
                        // Fresh: `handle` fenced first otherwise.
                        match self.lease {
                            Some(lease) => self.note_snap(Action::Load, lease.lock, base, None),
                            None => {}
                        }
                        self.stage = Stage::Running;
                        self.server = Server::Starting;
                        orders.push(Order::Tell { news: News::StartingServer });
                        orders.push(Order::StartServer);
                    }
                }
                _ => {}
            },
            Event::PullFailed => self.pull_failed(Step::Pull, orders),
            Event::Adopted => match self.stage {
                Stage::Pulling => {
                    self.base = None;
                    self.begin_flush(orders);
                }
                _ => {}
            },
            Event::AdoptRefused => self.pull_failed(Step::AlreadyHosted, orders),
            Event::AdoptFailed => self.pull_failed(Step::Adopt, orders),
            Event::ServerStarted => {}
            Event::ServerStartFailed => self.on_server_gone(true, orders),
            Event::ServerReady => match (self.stage, self.server) {
                (Stage::Running, Server::Starting) => {
                    self.server = Server::Up;
                    self.last_push = self.now;
                    self.next_check = add(self.now, self.settings.check_every);
                    orders.push(Order::Tell { news: News::Ready });
                    if self.settings.tunnel {
                        self.open_tunnel(orders);
                    }
                }
                _ => {}
            },
            Event::ServerExited => self.on_server_gone(false, orders),
            Event::WorldChecked { changed } => match (self.stage, self.save) {
                (Stage::Running, Save::Checking) => {
                    if changed {
                        self.last_push = self.now;
                        self.save = Save::Staging;
                        orders.push(Order::Stage { running: true });
                    } else {
                        self.save_done(orders);
                    }
                }
                _ => {}
            },
            Event::Staged { changed } => match self.save {
                Save::Staging => {
                    if changed {
                        self.save = Save::Confirming;
                        orders.push(Order::ListLocks { why: Why::Publish });
                    } else {
                        self.save_done(orders);
                    }
                }
                _ => {}
            },
            Event::StageFailed { retry } => match self.save {
                Save::Staging => self.save_failed(retry, orders),
                _ => {}
            },
            Event::ManifestWritten { id } => match self.save {
                Save::Publishing { id: out } => {
                    if out.lock == id.lock && out.seq == id.seq {
                        self.note_snap(Action::Published, id.lock, Some(id), None);
                        self.base = Some(id);
                        self.seq = id.seq;
                        orders.push(Order::Tell { news: News::Saved });
                        self.save_done(orders);
                    }
                }
                _ => {}
            },
            Event::ManifestExists { id } => match self.save {
                Save::Publishing { id: out } => {
                    if out.lock == id.lock && out.seq == id.seq {
                        self.note_snap(Action::PublishTaken, id.lock, Some(id), None);
                        self.seq = id.seq;
                        self.publish(orders);
                    }
                }
                _ => {}
            },
            Event::ManifestFailed { id, retry } => match self.save {
                Save::Publishing { id: out } => {
                    if out.lock == id.lock && out.seq == id.seq {
                        self.note_snap(Action::PublishDropped, id.lock, Some(id), None);
                        self.seq = id.seq;
                        self.save_failed(retry, orders);
                    }
                }
                _ => {}
            },
            Event::Pruned => match (self.stage, self.save) {
                (Stage::Flushing, Save::Pruning) => {
                    self.save = Save::Idle;
                    self.begin_release(orders);
                }
                _ => {}
            },
            Event::Released => match self.stage {
                Stage::Releasing { sent: true } => {
                    match self.lease {
                        Some(lease) => self.note(Action::Released, lease.lock),
                        None => {}
                    }
                    // Let go: nothing is left to give up.
                    self.lease = None;
                    let outcome = match self.ending {
                        Ending::Asked => Outcome::Done,
                        Ending::NoTunnel => Outcome::NoTunnel,
                        Ending::HeartbeatRefused => Outcome::HeartbeatRefused,
                        Ending::Failed { step } => Outcome::Failed { step },
                    };
                    self.finish(outcome, orders);
                }
                _ => {}
            },
            Event::ReleaseFailed => match self.stage {
                Stage::Releasing { sent: true } => {
                    self.finish(Outcome::Failed { step: Step::Release }, orders);
                }
                _ => {}
            },
            Event::SetAsideDone => match self.stage {
                Stage::SettingAside => self.finish(Outcome::SetAside, orders),
                _ => {}
            },
            Event::SetAsideFailed => match self.stage {
                Stage::SettingAside => self.finish(Outcome::Failed { step: Step::SetAside }, orders),
                _ => {}
            },
            Event::TunnelOpened => match (self.stage, self.tunnel) {
                (Stage::Running, Tunnel::Opening) => self.tunnel = Tunnel::Registering,
                _ => {}
            },
            Event::TunnelOpenFailed => match (self.stage, self.tunnel) {
                (Stage::Running, Tunnel::Opening) => self.tunnel_failed(orders),
                _ => {}
            },
            Event::TunnelConnected => match (self.stage, self.tunnel) {
                (Stage::Running, Tunnel::Registering) => {
                    // Registered, but friends may not reach it yet: stay
                    // "starting" until the probes pass.
                    orders.push(Order::Tell { news: News::CheckingTunnel });
                    self.tunnel = Tunnel::Probing {
                        passed: 0,
                        since: self.now,
                        next_at: self.now,
                        out: false,
                        warned: false,
                    };
                }
                _ => {}
            },
            Event::TunnelFailed => match self.stage {
                Stage::Running => match self.tunnel {
                    Tunnel::Registering | Tunnel::Probing { .. } | Tunnel::Up => {
                        // Nobody can join until it is back.
                        match self.tunnel {
                            Tunnel::Up => self.announce(Said::Starting, orders),
                            _ => {}
                        }
                        orders.push(Order::CloseTunnel);
                        self.tunnel_failed(orders);
                    }
                    _ => {}
                },
                _ => {}
            },
            Event::ProbeOk => match (self.stage, self.tunnel) {
                (Stage::Running, Tunnel::Probing { passed, since, next_at: _, out: true, warned }) => {
                    let passed = add(passed, 1);
                    if passed >= PROBES_NEEDED {
                        self.tunnel = Tunnel::Up;
                        self.tunnel_tries = 0;
                        self.announce(Said::Running, orders);
                        orders.push(Order::Tell { news: News::TunnelUp });
                    } else {
                        self.tunnel = Tunnel::Probing {
                            passed,
                            since,
                            next_at: add(self.now, PROBE_EVERY),
                            out: false,
                            warned,
                        };
                    }
                }
                _ => {}
            },
            Event::ProbeFailed => match (self.stage, self.tunnel) {
                (Stage::Running, Tunnel::Probing { passed: _, since, next_at: _, out: true, warned }) => {
                    let warn = !warned && sub(self.now, since) >= PROBE_LIMIT;
                    if warn {
                        orders.push(Order::Tell { news: News::TunnelUnreachable });
                    }
                    self.tunnel = Tunnel::Probing {
                        passed: 0,
                        since,
                        next_at: add(self.now, PROBE_EVERY),
                        out: false,
                        warned: warned || warn,
                    };
                }
                _ => {}
            },
        }
    }

    fn on_stop(&mut self, orders: &mut Vec<Order>) {
        self.stop_asked = true;
        match self.stage {
            Stage::Idle => self.finish(Outcome::Done, orders),
            Stage::Reconnecting { next_at: _ } => self.finish(Outcome::KeptHere, orders),
            // Running: the server stops once no save is under way (`poll`).
            _ => {}
        }
    }

    fn look(&mut self, orders: &mut Vec<Order>) {
        self.stage = Stage::Looking;
        orders.push(Order::ListLocks { why: Why::Take });
    }

    fn on_locks_take(&mut self, newest: Option<Newest>, orders: &mut Vec<Order>) {
        match self.stage {
            Stage::Looking => {}
            _ => return,
        }
        let stale = self.settings.timing.stale_after;
        let (lock, take_back) = match newest {
            None => (1u64, false),
            Some(n) => {
                let live = !n.released && n.age <= stale;
                if live && !n.ours {
                    self.finish(Outcome::Held, orders);
                    return;
                }
                if n.lock >= END_OF_TIME {
                    self.finish(Outcome::Failed { step: Step::Locks }, orders);
                    return;
                }
                (n.lock + 1, live)
            }
        };
        self.note(Action::Take, lock);
        self.stage = Stage::Taking { lock, sent: self.now, take_back };
        orders.push(Order::CreateLock { lock });
    }

    fn on_lock_created(&mut self, lock: u64, orders: &mut Vec<Order>) {
        match self.stage {
            Stage::Taking { lock: want, sent, take_back } => {
                if want != lock {
                    return;
                }
                self.hold(lock, sent, orders);
                self.announce(Said::Starting, orders);
                if self.stop_asked {
                    self.begin_release(orders);
                } else if take_back {
                    // Our own live lock, from before a crash: an upload sent
                    // just before may still land. Read the realm after.
                    self.stage = Stage::Settling { until: add(sent, self.settings.timing.settle()) };
                } else {
                    self.begin_pull(orders);
                }
            }
            Stage::Retaking { lock: want, sent } => {
                if want != lock {
                    return;
                }
                self.hold(lock, sent, orders);
                orders.push(Order::Tell { news: News::BackInTouch });
                // Uploads sent before the lease ran out may still land.
                self.stage = Stage::Flushing;
                self.announce(Said::Saving, orders);
                self.save_tries = 0;
                self.save = Save::Waiting { until: add(sent, self.settings.timing.settle()) };
            }
            _ => {}
        }
    }

    fn on_lock_exists(&mut self, lock: u64, orders: &mut Vec<Order>) {
        match self.stage {
            Stage::Taking { lock: want, sent: _, take_back: _ } => {
                if want != lock {
                    return;
                }
                // Someone took this number a moment ago; look again.
                self.note(Action::Refused, lock);
                self.take_tries = add(self.take_tries, 1);
                if self.take_tries >= TAKE_TRIES {
                    self.finish(Outcome::Busy, orders);
                } else if self.stop_asked {
                    self.finish(Outcome::Done, orders);
                } else {
                    self.look(orders);
                }
            }
            Stage::Retaking { lock: want, sent: _ } => {
                if want == lock {
                    self.note(Action::Refused, lock);
                    self.set_aside(orders);
                }
            }
            _ => {}
        }
    }

    fn on_lock_failed(&mut self, lock: u64, orders: &mut Vec<Order>) {
        match self.stage {
            Stage::Taking { lock: want, sent: _, take_back: _ } => {
                if want == lock {
                    self.note(Action::LockDropped, lock);
                    self.finish(Outcome::Failed { step: Step::CreateLock }, orders);
                }
            }
            Stage::Retaking { lock: want, sent: _ } => {
                if want == lock {
                    self.note(Action::LockDropped, lock);
                    if self.stop_asked {
                        self.finish(Outcome::KeptHere, orders);
                    } else {
                        self.stage = Stage::Reconnecting { next_at: add(self.now, RECONNECT_EVERY) };
                    }
                }
            }
            _ => {}
        }
    }

    fn on_locks_beat(&mut self, newest: Option<Newest>, orders: &mut Vec<Order>) {
        if !self.checking {
            return;
        }
        self.checking = false;
        match self.lease {
            Some(lease) => {
                if self.is_newer(newest) {
                    self.lost(orders);
                } else {
                    self.note(Action::Beat, lease.lock);
                    self.beat_out = self.now;
                    orders.push(Order::WriteBeat { lock: lease.lock, said: self.said, sent: self.now });
                }
            }
            None => {}
        }
    }

    fn on_locks_publish(&mut self, newest: Option<Newest>, orders: &mut Vec<Order>) {
        match self.save {
            Save::Confirming => {}
            _ => return,
        }
        if self.lease.is_none() {
            return;
        }
        if self.is_newer(newest) {
            self.lost(orders);
        } else {
            self.publish(orders);
        }
    }

    fn on_locks_release(&mut self, newest: Option<Newest>, orders: &mut Vec<Order>) {
        match self.stage {
            Stage::Releasing { sent: false } => {}
            _ => return,
        }
        match self.lease {
            Some(lease) => {
                if self.is_newer(newest) {
                    self.note(Action::ReleaseLost, lease.lock);
                    self.lost(orders);
                } else {
                    self.note(Action::Release, lease.lock);
                    self.stage = Stage::Releasing { sent: true };
                    orders.push(Order::Release { lock: lease.lock });
                }
            }
            None => {}
        }
    }

    fn on_locks_retake(&mut self, newest: Option<Newest>, orders: &mut Vec<Order>) {
        match self.stage {
            Stage::Reconnecting { next_at: NEVER } => {}
            _ => return,
        }
        match newest {
            Some(n) => {
                if n.lock == self.fenced && n.lock < END_OF_TIME {
                    // Nobody took a lock meanwhile: take the next, so the
                    // world kept here can be uploaded under a lock nobody
                    // else can also be taking.
                    let lock = n.lock + 1;
                    self.note(Action::Retake, lock);
                    self.stage = Stage::Retaking { lock, sent: self.now };
                    orders.push(Order::CreateLock { lock });
                } else if n.lock > self.fenced {
                    // Someone hosted meanwhile: their world wins.
                    self.note(Action::RetakeHeld, n.lock);
                    self.set_aside(orders);
                } else {
                    self.stage = Stage::Reconnecting { next_at: add(self.now, RECONNECT_EVERY) };
                }
            }
            None => {
                self.stage = Stage::Reconnecting { next_at: add(self.now, RECONNECT_EVERY) };
            }
        }
    }

    fn on_locks_failed(&mut self, why: Why, denied: bool, orders: &mut Vec<Order>) {
        match why {
            Why::Take => match self.stage {
                Stage::Looking => self.finish(Outcome::Failed { step: Step::Locks }, orders),
                _ => {}
            },
            Why::Beat => {
                if self.checking {
                    self.checking = false;
                    if denied {
                        self.heartbeat_refused(orders);
                    }
                }
            }
            Why::Publish => match self.save {
                Save::Confirming => self.save_failed(!denied, orders),
                _ => {}
            },
            Why::Release => match self.stage {
                Stage::Releasing { sent: false } => {
                    self.finish(Outcome::Failed { step: Step::Release }, orders)
                }
                _ => {}
            },
            Why::Retake => match self.stage {
                Stage::Reconnecting { next_at: NEVER } => {
                    if denied {
                        self.finish(Outcome::Failed { step: Step::Locks }, orders);
                    } else {
                        self.stage = Stage::Reconnecting { next_at: add(self.now, RECONNECT_EVERY) };
                    }
                }
                _ => {}
            },
        }
    }

    /// The heartbeat was refused (signed out, or removed from the realm):
    /// beating again will not help.
    fn heartbeat_refused(&mut self, orders: &mut Vec<Order>) {
        match self.stage {
            Stage::Settling { until: _ } | Stage::Pulling => {
                self.finish(Outcome::HeartbeatRefused, orders);
            }
            Stage::Running => {
                self.ending = Ending::HeartbeatRefused;
                self.stop_asked = true;
            }
            _ => {}
        }
    }

    // -----------------------------------------------------------------------
    // The world
    // -----------------------------------------------------------------------

    fn begin_pull(&mut self, orders: &mut Vec<Order>) {
        self.stage = Stage::Pulling;
        match self.mode {
            Mode::Host => {
                orders.push(Order::Tell { news: News::Downloading });
                orders.push(Order::Pull);
            }
            Mode::Adopt => orders.push(Order::Adopt),
        }
    }

    fn pull_failed(&mut self, step: Step, orders: &mut Vec<Order>) {
        match self.stage {
            Stage::Pulling => {
                self.ending = Ending::Failed { step };
                self.begin_release(orders);
            }
            _ => {}
        }
    }

    /// The server is gone: exited, killed, or never started.
    fn on_server_gone(&mut self, never_started: bool, orders: &mut Vec<Order>) {
        self.server = Server::Off;
        match self.stage {
            Stage::Running => {
                self.close_tunnel(orders);
                if never_started {
                    self.ending = Ending::Failed { step: Step::StartServer };
                    self.save = Save::Idle;
                    self.begin_release(orders);
                } else {
                    // Whatever runs (a check, a save) answers into nothing.
                    self.save = Save::Idle;
                    self.begin_flush(orders);
                }
            }
            Stage::Fenced => {
                self.stage = Stage::Reconnecting { next_at: self.now };
            }
            Stage::Ending { outcome } => self.finish(outcome, orders),
            _ => {}
        }
    }

    /// The server stopped: save the world, then let go.
    fn begin_flush(&mut self, orders: &mut Vec<Order>) {
        match self.lease {
            Some(lease) => {
                match self.mode {
                    // In the model, adopting is hosting a server that stops
                    // at once.
                    Mode::Adopt => self.note_snap(Action::Load, lease.lock, self.base, None),
                    Mode::Host => {}
                }
                self.note(Action::Stop, lease.lock);
            }
            None => {}
        }
        self.stage = Stage::Flushing;
        self.announce(Said::Saving, orders);
        orders.push(Order::Tell { news: News::Saving });
        self.save_tries = 0;
        self.save = Save::Staging;
        orders.push(Order::Stage { running: false });
    }

    /// Publishes the staged world as the next snapshot under the lease.
    fn publish(&mut self, orders: &mut Vec<Order>) {
        match self.lease {
            Some(lease) => {
                if self.seq >= END_OF_TIME {
                    self.save_failed(false, orders);
                    return;
                }
                let id = SnapId { lock: lease.lock, seq: self.seq + 1 };
                self.note_snap(Action::Publish, lease.lock, Some(id), self.base);
                self.save = Save::Publishing { id };
                orders.push(Order::Publish { id, parent: self.base });
            }
            None => {}
        }
    }

    fn save_done(&mut self, orders: &mut Vec<Order>) {
        match self.stage {
            Stage::Flushing => {
                self.save = Save::Pruning;
                orders.push(Order::Prune);
            }
            _ => {
                self.save = Save::Idle;
                self.next_check = add(self.now, self.settings.check_every);
            }
        }
    }

    fn save_failed(&mut self, retry: bool, orders: &mut Vec<Order>) {
        match self.stage {
            Stage::Flushing => {
                // The last save: worth waiting for, but only while the
                // store is out of reach.
                self.save_tries = add(self.save_tries, 1);
                if retry && self.save_tries < SAVE_TRIES {
                    self.save = Save::Waiting { until: add(self.now, save_wait(self.save_tries)) };
                } else {
                    // The newest world is only here. Not letting go keeps
                    // others out until the lock goes stale, and this
                    // computer can take it straight back to try again.
                    orders.push(Order::Tell { news: News::SaveFailed });
                    self.finish(Outcome::NotSaved, orders);
                }
            }
            _ => {
                orders.push(Order::Tell { news: News::SaveFailed });
                self.save = Save::Idle;
                self.next_check = add(self.now, self.settings.check_every);
            }
        }
    }

    fn begin_release(&mut self, orders: &mut Vec<Order>) {
        self.stage = Stage::Releasing { sent: false };
        orders.push(Order::ListLocks { why: Why::Release });
    }

    fn set_aside(&mut self, orders: &mut Vec<Order>) {
        self.stage = Stage::SettingAside;
        orders.push(Order::SetAside);
    }

    fn stop_server_within(&mut self, within: u64, orders: &mut Vec<Order>) {
        self.server = Server::Stopping { kill_at: add(self.now, within) };
        orders.push(Order::Tell { news: News::Stopping });
        orders.push(Order::StopServer);
    }

    // -----------------------------------------------------------------------
    // The tunnel
    // -----------------------------------------------------------------------

    fn open_tunnel(&mut self, orders: &mut Vec<Order>) {
        self.tunnel = Tunnel::Opening;
        orders.push(Order::Tell { news: News::OpeningTunnel });
        orders.push(Order::OpenTunnel);
    }

    fn close_tunnel(&mut self, orders: &mut Vec<Order>) {
        match self.tunnel {
            Tunnel::Off | Tunnel::Waiting { until: _ } => {}
            _ => orders.push(Order::CloseTunnel),
        }
        self.tunnel = Tunnel::Off;
    }

    fn tunnel_failed(&mut self, orders: &mut Vec<Order>) {
        self.tunnel_tries = add(self.tunnel_tries, 1);
        if self.tunnel_tries < TUNNEL_TRIES {
            orders.push(Order::Tell { news: News::TunnelDown });
            self.tunnel = Tunnel::Waiting { until: add(self.now, TUNNEL_WAIT) };
        } else {
            self.tunnel = Tunnel::Off;
            self.ending = Ending::NoTunnel;
            self.stop_asked = true;
        }
    }

    // -----------------------------------------------------------------------
    // Deadlines
    // -----------------------------------------------------------------------

    /// Does what is due by now.
    fn poll(&mut self, orders: &mut Vec<Order>) {
        let now = self.now;
        match self.lease {
            Some(_) => {
                if !self.checking && now >= self.next_beat {
                    self.checking = true;
                    self.next_beat = add(now, self.settings.timing.beat_every);
                    orders.push(Order::ListLocks { why: Why::Beat });
                }
            }
            None => {}
        }
        match self.stage {
            Stage::Settling { until } => {
                if now >= until {
                    if self.stop_asked {
                        self.begin_release(orders);
                    } else {
                        self.begin_pull(orders);
                    }
                }
            }
            Stage::Reconnecting { next_at } => {
                if self.stop_asked {
                    self.finish(Outcome::KeptHere, orders);
                } else if next_at != NEVER && now >= next_at {
                    orders.push(Order::Tell { news: News::WaitingForRealm });
                    self.stage = Stage::Reconnecting { next_at: NEVER };
                    orders.push(Order::ListLocks { why: Why::Retake });
                }
            }
            Stage::Flushing => match self.save {
                Save::Waiting { until } => {
                    if now >= until {
                        self.save = Save::Staging;
                        orders.push(Order::Stage { running: false });
                    }
                }
                _ => {}
            },
            Stage::Running => self.poll_running(orders),
            _ => {}
        }
        match self.server {
            Server::Stopping { kill_at } => {
                if now >= kill_at {
                    self.server = Server::Killed;
                    orders.push(Order::KillServer);
                }
            }
            _ => {}
        }
    }

    fn poll_running(&mut self, orders: &mut Vec<Order>) {
        let now = self.now;
        let idle = match self.save {
            Save::Idle => true,
            _ => false,
        };
        if self.stop_asked {
            // Stop once no save is under way: the copy must not catch the
            // world mid-change.
            match self.server {
                Server::Starting | Server::Up => {
                    if idle {
                        self.close_tunnel(orders);
                        self.stop_server_within(NEVER, orders);
                    }
                }
                _ => {}
            }
            return;
        }
        match self.server {
            Server::Up => {}
            _ => return,
        }
        if idle && now >= self.next_check && sub(now, self.last_push) >= self.settings.min_gap {
            self.save = Save::Checking;
            self.next_check = NEVER;
            orders.push(Order::CheckWorld);
        }
        match self.tunnel {
            Tunnel::Waiting { until } => {
                if now >= until {
                    self.open_tunnel(orders);
                }
            }
            Tunnel::Probing { passed, since, next_at, out: false, warned } => {
                if now >= next_at {
                    self.tunnel = Tunnel::Probing { passed, since, next_at, out: true, warned };
                    orders.push(Order::ProbeTunnel);
                }
            }
            _ => {}
        }
    }
}

} // verus!
