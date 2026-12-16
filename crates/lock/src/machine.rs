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

#[cfg(not(feature = "control-no-fence-on-tick"))]
pub open spec fn cfg_control_no_fence_on_tick() -> bool { false }
#[cfg(feature = "control-no-fence-on-tick")]
pub open spec fn cfg_control_no_fence_on_tick() -> bool { true }
#[cfg(not(feature = "control-wake-unchecked"))]
pub open spec fn cfg_control_wake_unchecked() -> bool { false }
#[cfg(feature = "control-wake-unchecked")]
pub open spec fn cfg_control_wake_unchecked() -> bool { true }

/// Times past this are never reached: 146 million years of milliseconds.
pub const END_OF_TIME: u64 = 0x1000_0000_0000_0000;

pub open spec fn add_spec(a: int, b: int) -> int {
    if a + b <= u64::MAX { a + b } else { u64::MAX as int }
}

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
        ensures r == self.fence_spec(),
    {
        #[cfg(not(feature = "control-stale-equals-fence"))]
        let r = sub(self.stale_after, self.max_delay);
        // Control: fence only when others may already take over.
        #[cfg(feature = "control-stale-equals-fence")]
        let r = self.stale_after;
        r
    }

    pub open spec fn fence_spec(&self) -> int {
        if self.stale_after >= self.max_delay { self.stale_after - self.max_delay } else { 0 }
    }

    /// The timing the proofs rest on (`model::timing_ok`): a request lands
    /// within a lease, and a lease ends `max_delay` before the lock goes
    /// stale.
    pub open spec fn valid_spec(&self) -> bool {
        &&& 0 < self.max_delay
        &&& self.max_delay <= self.fence_spec()
        &&& self.fence_spec() + self.max_delay <= self.stale_after
        &&& self.stale_after < END_OF_TIME
    }

    pub fn valid(&self) -> (r: bool)
        ensures r == self.valid_spec(),
    {
        0 < self.max_delay && self.stale_after < END_OF_TIME && self.stale_after >= self.max_delay
            && self.max_delay <= self.stale_after - self.max_delay
    }

    /// How long a host that took back its own live lock waits before it
    /// reads the realm: past the time any upload from before a crash could
    /// land.
    pub fn settle(&self) -> (r: u64)
        ensures self.max_delay < r || r == u64::MAX, r >= self.max_delay + 1 || r == u64::MAX,
    {
        let extra = if self.max_delay / 6 > 0 { self.max_delay / 6 } else { 1 };
        add(self.max_delay, extra)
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
/// the tunnel yet. Probing goes on. Cloudflare can take several minutes to
/// publish a new tunnel, so warning sooner would only cry wolf.
pub const PROBE_LIMIT: u64 = 480_000;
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
    /// The realm's newest snapshot, read with the locks before publishing
    /// ([`Why::Publish`]); `None` for other listings, or if it has none.
    pub snap: Option<SnapId>,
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
    /// The player asked to end the server now, without waiting for it to
    /// save. The only reason the machine ever kills it.
    ForceStop,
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

/// No order in `orders` kills the server.
pub open spec fn no_kill(orders: Seq<Order>) -> bool {
    forall|i: int| 0 <= i < orders.len() ==> !(#[trigger] orders[i] is KillServer)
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
    /// server's own saving while copying. `force` stages it even if it
    /// matches the last confirmed snapshot, because a later one may have
    /// landed unconfirmed.
    Stage { running: bool, force: bool },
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
    /// Asked to stop. It takes as long as it takes: a server that stops
    /// disconnects its players first, then saves the world.
    Stopping,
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

/// A step of the model, as the machine takes it, for the host's debug log.
/// The names are the actions of `HostLock.tla`, or the answers to its
/// requests.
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

/// Rule 1: take a lock only if the newest is free (none, let go, stale, or
/// this computer's own), and only the next number. Taking back its own
/// live lock (`back`), a host waits before reading the realm.
pub open spec fn rule_take(timing: Timing, newest: Option<Newest>, lock: u64, back: bool) -> bool {
    match newest {
        None => lock == 1 && !back,
        Some(n) => {
            let live = !n.released && n.age <= timing.stale_after;
            &&& lock == n.lock + 1
            &&& (!live || n.ours)
            &&& back == live
        }
    }
}

/// Rule 2: retake only if the newest lock is still the one that expired.
pub open spec fn rule_retake(newest: Option<Newest>, fenced: u64, lock: u64) -> bool {
    match newest {
        Some(n) => n.lock == fenced && lock == n.lock + 1,
        None => false,
    }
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
    /// Letting go: the locks are being listed to check for a newer one.
    pub release_listed: bool,
    /// When the last heartbeat that only says what the host does was sent,
    /// until its answer comes; `NEVER` if none is out.
    pub said_out: u64,
    /// The snapshot last sent to be published, until its answer comes,
    /// whatever happens to the lease meanwhile.
    pub publish_out: Option<SnapId>,
    /// The last snapshot number OneDrive confirmed under the current lock.
    /// The lock is let go only once it is `seq`: a snapshot whose answer
    /// was lost may still land.
    pub acked: u64,
    /// Not before this may the realm be read, or the lock let go: past the
    /// landing of anything sent under the lock taken back.
    pub load_at: u64,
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
            publish_out: None,
            release_listed: false,
            said_out: NEVER,
            seq: 0,
            acked: 0,
            load_at: 0,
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

    fn note(&mut self, action: Action, lock: u64)
        ensures final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease == old(self).lease,
            final(self).beat_out == old(self).beat_out,
    {
        self.log.push(Logged { action, at: self.now, lock, snap: None, parent: None });
    }

    fn note_snap(&mut self, action: Action, lock: u64, snap: Option<SnapId>, parent: Option<SnapId>)
        ensures final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease == old(self).lease,
            final(self).beat_out == old(self).beat_out,
    {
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
    pub fn fresh(&self) -> (r: bool)
        ensures r == self.fresh_spec(),
    {
        match self.lease {
            Some(lease) => lease.last_ok <= self.now && self.now - lease.last_ok < self.settings.timing.fence(),
            None => false,
        }
    }

    /// Rule 4's measure: the lease, counted from when the request that
    /// last confirmed it was sent, is younger than the fence.
    pub open spec fn fresh_spec(&self) -> bool {
        match self.lease {
            Some(lease) => lease.last_ok <= self.now
                && self.now - lease.last_ok < self.settings.timing.fence_spec(),
            None => false,
        }
    }

    /// Control: a proof that proves anything proves nothing. Verus must
    /// reject this when the feature is on.
    #[cfg(feature = "control-assert-false")]
    proof fn control_assert_false() {
        assert(false);
    }

    /// When the machine next needs [`Event::Tick`], if nothing else happens
    /// first.
    pub fn next_deadline(&self) -> (at: u64)
        ensures
            // Rule 4: the shell wakes the machine by the end of the lease.
            self.lease is Some ==> at <= add_spec(self.lease->0.last_ok as int, self.settings.timing.fence_spec()),
    {
        let mut at = NEVER;
        match self.lease {
            Some(lease) => {
                at = min(at, add(lease.last_ok, self.settings.timing.fence()));
                if !self.checking && self.beat_out == NEVER && self.beats_now() {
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
        match self.save {
            Save::Waiting { until } => at = min(at, until),
            // As poll_running looks: only while the server is up and no stop
            // was asked, and not before the least gap between saves.
            Save::Idle => match (self.stage, self.server) {
                (Stage::Running, Server::Up) => {
                    if !self.stop_asked {
                        let gap = add(self.last_push, self.settings.min_gap);
                        at = min(at, if gap > self.next_check { gap } else { self.next_check });
                    }
                }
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
    pub fn handle(&mut self, now: u64, event: Event) -> (orders: Vec<Order>)
        requires old(self).settings.timing.valid_spec(), old(self).lease is Some ==> old(self).lease->0.last_ok <= old(self).now,
        ensures
            final(self).settings == old(self).settings,
            final(self).now == if now > old(self).now { now } else { old(self).now },
            // Rule 4: a lease too old to act on never outlives a call.
            final(self).lease is Some ==> final(self).fresh_spec(),
            // The server is killed only when the player asks.
            !(event is ForceStop) ==> no_kill(orders@),
    {
        let mut orders: Vec<Order> = Vec::new();
        if now > self.now {
            self.now = now;
        }
        match self.stage {
            Stage::Done { outcome: _ } => {
                if self.lease.is_some() && !self.fresh() {
                    self.lease = None;
                }
                return orders;
            }
            _ => {}
        }
        let check = self.checks_lease(&event);
        // First of all: a lease too old to act on ends here.
        if check && self.lease.is_some() && !self.fresh() {
            self.fence(&mut orders);
        }
        self.on(event, &mut orders);
        self.poll(&mut orders);
        // And last: a lease confirmed by an answer that came too late.
        if check && self.lease.is_some() && !self.fresh() {
            self.fence(&mut orders);
        }
        orders
    }

    /// Whether this call looks at the lease's age. Always, but for the
    /// negative controls, which each skip one rule to show the proof can
    /// fail.
    fn checks_lease(&self, event: &Event) -> (r: bool)
        ensures
            !cfg_control_no_fence_on_tick() && !cfg_control_wake_unchecked() ==> r,
    {
        let tick = match event {
            Event::Tick => true,
            _ => false,
        };
        let _ = tick;
        #[cfg(feature = "control-no-fence-on-tick")]
        {
            if tick {
                return false;
            }
        }
        #[cfg(feature = "control-wake-unchecked")]
        {
            if !tick {
                return false;
            }
        }
        true
    }

    // -----------------------------------------------------------------------
    // The lease
    // -----------------------------------------------------------------------

    /// The lease ran out: stop serving at once and keep the world. It is
    /// uploaded only under a new lock, if nobody took one meanwhile.
    fn fence(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease is None,
    {
        let lock = match self.lease {
            Some(lease) => lease.lock,
            None => return,
        };
        match self.stage {
            // Everything is uploaded and the release is on its way: there is
            // nothing left to fence. If the release is lost, the lock goes
            // stale.
            Stage::Releasing { sent: true } => {
                self.lease = None;
                self.beat_out = NEVER;
                self.said_out = NEVER;
                self.finish(Outcome::Done, orders);
                return;
            }
            _ => {}
        }
        self.note(Action::SelfFence, lock);
        self.lease = None;
        self.checking = false;
        // Heartbeats are kept per lock: the next lock's release cannot be
        // undone by this one's.
        self.beat_out = NEVER;
        self.said_out = NEVER;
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
                    Server::Stopping | Server::Killed => {
                        self.stage = Stage::Fenced;
                    }
                    Server::Starting | Server::Up => {
                        self.stage = Stage::Fenced;
                        // Control: kill it if it takes long to stop.
                        #[cfg(feature = "control-kill-on-fence")]
                        orders.push(Order::KillServer);
                        self.stop_server(orders);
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

    /// Someone took over: stop the server, upload nothing.
    fn lost(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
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

    fn end_after_server(&mut self, outcome: Outcome, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        match self.server {
            Server::Off => self.finish(outcome, orders),
            Server::Stopping | Server::Killed => self.stage = Stage::Ending { outcome },
            Server::Starting | Server::Up => {
                self.stop_server(orders);
                self.stage = Stage::Ending { outcome };
            }
        }
    }

    fn finish(&mut self, outcome: Outcome, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease is None,
    {
        match self.lease {
            // Let go of without releasing, as a crash does: the lock goes
            // stale, and this computer can take it straight back.
            Some(lease) => self.note(Action::GaveUp, lease.lock),
            // Fenced: the world is kept here, and this computer stops
            // trying to take the lock back.
            None => match self.stage {
                Stage::Fenced | Stage::Reconnecting { next_at: _ } | Stage::Retaking { lock: _, sent: _ } => {
                    self.note(Action::GaveUp, self.fenced)
                }
                _ => {}
            },
        }
        self.lease = None;
        self.checking = false;
        self.save = Save::Idle;
        self.close_tunnel(orders);
        self.stage = Stage::Done { outcome };
    }

    /// Says what the host is doing, in the heartbeat. A lease too old to
    /// act on writes nothing; the next heartbeat says it.
    fn announce(&mut self, said: Said, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease == old(self).lease,
    {
        self.said = said;
        match self.lease {
            Some(lease) => {
                if self.fresh() {
                    self.note(Action::Said, lease.lock);
                    self.send_beat(said, orders);
                    self.said_out = self.now;
                }
            }
            None => {}
        }
    }

    // -----------------------------------------------------------------------
    // The guarded orders. Each one's `requires` is a rule of the design
    // (docs/HOSTLOCK.md); Verus checks it at every call.
    // -----------------------------------------------------------------------

    /// A heartbeat, under a fresh lease.
    fn send_beat(&mut self, said: Said, orders: &mut Vec<Order>)
        requires old(self).fresh_spec(),
        ensures
            no_kill(old(orders)@) ==> no_kill(final(orders)@),
            final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease == old(self).lease,
            final(self).beat_out == old(self).beat_out,
    {
        match self.lease {
            Some(lease) => orders.push(Order::WriteBeat { lock: lease.lock, said, sent: self.now }),
            None => {}
        }
    }

    /// The lease's heartbeat: under a fresh lease, and only once the last
    /// one was answered (the model's `beating`).
    fn beat(&mut self, orders: &mut Vec<Order>)
        requires old(self).fresh_spec(), old(self).beat_out == NEVER,
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease == old(self).lease,
    {
        match self.lease {
            Some(lease) => {
                self.note(Action::Beat, lease.lock);
                self.send_beat(self.said, orders);
                self.beat_out = self.now;
            }
            None => {}
        }
    }

    /// Rule 1.
    fn send_take(&mut self, newest: Option<Newest>, lock: u64, back: bool, orders: &mut Vec<Order>)
        requires rule_take(old(self).settings.timing, newest, lock, back),
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease == old(self).lease,
    {
        let _ = newest;
        self.note(Action::Take, lock);
        self.stage = Stage::Taking { lock, sent: self.now, take_back: back };
        orders.push(Order::CreateLock { lock });
    }

    /// Rule 2.
    fn send_retake(&mut self, newest: Option<Newest>, lock: u64, orders: &mut Vec<Order>)
        requires rule_retake(newest, old(self).fenced, lock),
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease == old(self).lease,
    {
        let _ = newest;
        self.note(Action::Retake, lock);
        self.stage = Stage::Retaking { lock, sent: self.now };
        orders.push(Order::CreateLock { lock });
    }

    /// Rule 3: the lease counts from when the confirmed heartbeat was sent.
    fn renew(&mut self, lock: u64, sent: u64)
        requires
            old(self).lease is Some, old(self).lease->0.lock == lock,
            sent == old(self).beat_out, sent <= old(self).now,
        ensures
            final(self).now == old(self).now, final(self).settings == old(self).settings,
            final(self).lease is Some, final(self).lease->0.lock == lock,
            final(self).lease->0.last_ok == if sent > old(self).lease->0.last_ok { sent } else { old(self).lease->0.last_ok },
    {
        match self.lease {
            Some(lease) => {
                if sent > lease.last_ok {
                    self.lease = Some(Lease { lock, last_ok: sent });
                }
            }
            None => {}
        }
    }

    /// Reads the realm, once anything sent under a lock taken back landed.
    fn send_pull(&mut self, orders: &mut Vec<Order>)
        requires old(self).lease is Some, old(self).now >= old(self).load_at,
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease == old(self).lease,
    {
        self.stage = Stage::Pulling;
        // Cloudflare takes minutes to route a new tunnel, so open it now,
        // while the realm downloads and the server boots. Friends are told
        // the server is starting until it is; probing waits until it is up.
        if self.settings.tunnel {
            match self.tunnel {
                Tunnel::Off => self.open_tunnel(orders),
                _ => {}
            }
        }
        match self.mode {
            Mode::Host => {
                orders.push(Order::Tell { news: News::Downloading });
                orders.push(Order::Pull);
            }
            Mode::Adopt => orders.push(Order::Adopt),
        }
    }

    /// Rule 5: start the server only on a fresh lease, once the realm is read.
    fn send_start(&mut self, orders: &mut Vec<Order>)
        requires old(self).fresh_spec(), old(self).stage == Stage::Pulling,
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease == old(self).lease,
    {
        match self.lease {
            Some(lease) => self.note_snap(Action::Load, lease.lock, self.base, None),
            None => {}
        }
        self.stage = Stage::Running;
        self.server = Server::Starting;
        orders.push(Order::Tell { news: News::StartingServer });
        orders.push(Order::StartServer);
    }

    /// Rule 6: publish only under a fresh lease, as the next snapshot of
    /// the lock, on top of the snapshot the world here builds on.
    fn send_publish(&mut self, id: SnapId, orders: &mut Vec<Order>)
        requires
            old(self).fresh_spec(),
            old(self).stage == Stage::Running || old(self).stage == Stage::Flushing,
            id.lock == old(self).lease->0.lock, id.seq == old(self).seq + 1,
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease == old(self).lease,
    {
        self.note_snap(Action::Publish, id.lock, Some(id), self.base);
        self.save = Save::Publishing { id };
        self.publish_out = Some(id);
        orders.push(Order::Publish { id, parent: self.base });
    }

    /// Lets go, under a fresh lease, once the last snapshot is confirmed and
    /// anything sent under a lock taken back has landed.
    fn send_release(&mut self, orders: &mut Vec<Order>)
        requires
            old(self).fresh_spec(), old(self).acked == old(self).seq, old(self).now >= old(self).load_at,
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease == old(self).lease,
    {
        match self.lease {
            Some(lease) => {
                self.note(Action::Release, lease.lock);
                self.stage = Stage::Releasing { sent: true };
                orders.push(Order::Release { lock: lease.lock });
            }
            None => {}
        }
    }

    /// Holds lock `lock`, confirmed by the request sent at `sent`. Taking
    /// back its own lock (`back`), the host waits for what it sent before.
    fn hold(&mut self, lock: u64, sent: u64, back: bool, orders: &mut Vec<Order>)
        requires sent <= old(self).now,
        ensures
            no_kill(old(orders)@) ==> no_kill(final(orders)@),
            final(self).now == old(self).now, final(self).settings == old(self).settings,
            final(self).lease == Some(Lease { lock, last_ok: sent }),
            final(self).load_at == if back { add_spec(sent as int, old(self).settings.timing.max_delay + 1) } else { 0 }
                || (back && final(self).load_at >= add_spec(sent as int, old(self).settings.timing.max_delay + 1)),
    {
        self.note(Action::Took, lock);
        self.lease = Some(Lease { lock, last_ok: sent });
        self.load_at = if back { add(sent, self.settings.timing.settle()) } else { 0 };
        self.acked = 0;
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

    fn on(&mut self, event: Event, orders: &mut Vec<Order>)
        ensures !(event is ForceStop) ==> (no_kill(old(orders)@) ==> no_kill(final(orders)@)), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        match event {
            Event::Start => match self.stage {
                Stage::Idle => self.look(orders),
                _ => {}
            },
            Event::Tick => {}
            Event::StopAsked => self.on_stop(orders),
            Event::ForceStop => {
                self.on_stop(orders);
                match self.server {
                    Server::Starting | Server::Up | Server::Stopping => {
                        self.close_tunnel(orders);
                        self.server = Server::Killed;
                        orders.push(Order::KillServer);
                    }
                    Server::Off | Server::Killed => {}
                }
            }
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
                    if sent == self.said_out {
                        self.said_out = NEVER;
                        self.list_release(orders);
                    }
                    if lease.lock == lock && sent == self.beat_out && sent <= self.now {
                        self.note(Action::BeatOk, lock);
                        // Control: count the lease from the answer.
                        #[cfg(feature = "control-lease-from-answer")]
                        let sent = self.now;
                        self.renew(lock, sent);
                        self.beat_out = NEVER;
                        self.list_release(orders);
                    }
                }
                None => {}
            },
            Event::BeatFailed { lock, sent, denied } => match self.lease {
                Some(lease) => {
                    if sent == self.said_out {
                        self.said_out = NEVER;
                        self.list_release(orders);
                    }
                    if lease.lock == lock {
                        if sent == self.beat_out {
                            self.beat_out = NEVER;
                            self.note(Action::BeatDropped, lock);
                            self.list_release(orders);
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
                    } else if self.fresh() {
                        self.send_start(orders);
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
                }
                _ => {}
            },
            Event::ServerExited => self.on_server_gone(false, orders),
            Event::WorldChecked { changed } => match (self.stage, self.save) {
                (Stage::Running, Save::Checking) => {
                    if changed {
                        self.last_push = self.now;
                        self.save = Save::Staging;
                        orders.push(Order::Stage { running: true, force: false });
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
                        self.publish_out = None;
                        self.note_snap(Action::Published, id.lock, Some(id), None);
                        self.base = Some(id);
                        self.seq = id.seq;
                        self.acked = id.seq;
                        orders.push(Order::Tell { news: News::Saved });
                        self.save_done(orders);
                    }
                }
                // Answered after the lease ran out: the world here now
                // builds on it all the same.
                _ => {
                    if self.answers_publish(id) {
                        self.note_snap(Action::Published, id.lock, Some(id), None);
                        self.base = Some(id);
                    }
                }
            },
            Event::ManifestExists { id } => match self.save {
                Save::Publishing { id: out } => {
                    if out.lock == id.lock && out.seq == id.seq {
                        self.publish_out = None;
                        self.note_snap(Action::PublishTaken, id.lock, Some(id), None);
                        self.seq = id.seq;
                        self.publish(orders);
                    }
                }
                _ => {
                    if self.answers_publish(id) {
                        self.note_snap(Action::PublishTaken, id.lock, Some(id), None);
                        self.base = Some(id);
                    }
                }
            },
            Event::ManifestFailed { id, retry } => match self.save {
                Save::Publishing { id: out } => {
                    if out.lock == id.lock && out.seq == id.seq {
                        self.publish_out = None;
                        self.note_snap(Action::PublishDropped, id.lock, Some(id), None);
                        self.seq = id.seq;
                        self.save_failed(retry, orders);
                    }
                }
                _ => {
                    if self.answers_publish(id) {
                        self.note_snap(Action::PublishDropped, id.lock, Some(id), None);
                    }
                }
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
                (Stage::Pulling | Stage::Running, Tunnel::Opening) => self.tunnel = Tunnel::Registering,
                _ => {}
            },
            Event::TunnelOpenFailed => match (self.stage, self.tunnel) {
                (Stage::Pulling | Stage::Running, Tunnel::Opening) => self.tunnel_failed(orders),
                _ => {}
            },
            Event::TunnelConnected => match (self.stage, self.tunnel) {
                (Stage::Pulling | Stage::Running, Tunnel::Registering) => {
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
                Stage::Pulling | Stage::Running => match self.tunnel {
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

    fn on_stop(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        self.stop_asked = true;
        match self.stage {
            Stage::Idle => self.finish(Outcome::Done, orders),
            Stage::Reconnecting { next_at: _ } => self.finish(Outcome::KeptHere, orders),
            // Running: the server stops once no save is under way (`poll`).
            _ => {}
        }
    }

    fn look(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        self.stage = Stage::Looking;
        orders.push(Order::ListLocks { why: Why::Take });
    }

    fn on_locks_take(&mut self, newest: Option<Newest>, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        match self.stage {
            Stage::Looking => {}
            _ => return,
        }
        let stale = self.settings.timing.stale_after;
        let (lock, take_back) = match newest {
            None => (1u64, false),
            Some(n) => {
                let live = !n.released && n.age <= stale;
                #[cfg(not(feature = "control-take-live-lock"))]
                {
                    if live && !n.ours {
                        self.finish(Outcome::Held, orders);
                        return;
                    }
                }
                if n.lock >= END_OF_TIME {
                    self.finish(Outcome::Failed { step: Step::Locks }, orders);
                    return;
                }
                (n.lock + 1, live)
            }
        };
        self.send_take(newest, lock, take_back, orders);
    }

    fn on_lock_created(&mut self, lock: u64, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        match self.stage {
            Stage::Taking { lock: want, sent, take_back } => {
                if want != lock || sent > self.now {
                    return;
                }
                self.hold(lock, sent, take_back, orders);
                self.announce(Said::Starting, orders);
                if take_back {
                    // Our own live lock, from before a crash: an upload sent
                    // just before may still land. Read the realm, or let
                    // go, only after.
                    self.stage = Stage::Settling { until: self.load_at };
                } else if self.stop_asked {
                    self.begin_release(orders);
                } else {
                    self.begin_pull(orders);
                }
            }
            Stage::Retaking { lock: want, sent } => {
                if want != lock || sent > self.now {
                    return;
                }
                self.hold(lock, sent, true, orders);
                orders.push(Order::Tell { news: News::BackInTouch });
                // Uploads sent before the lease ran out may still land.
                self.stage = Stage::Flushing;
                self.announce(Said::Saving, orders);
                self.save_tries = 0;
                self.save = Save::Waiting { until: self.load_at };
            }
            _ => {}
        }
    }

    fn on_lock_exists(&mut self, lock: u64, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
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

    fn on_lock_failed(&mut self, lock: u64, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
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

    fn on_locks_beat(&mut self, newest: Option<Newest>, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        if !self.checking {
            return;
        }
        self.checking = false;
        match self.lease {
            Some(_) => {
                if self.is_newer(newest) {
                    self.lost(orders);
                } else if self.beats_now() && self.fresh() && self.beat_out == NEVER {
                    self.beat(orders);
                } else {
                    self.list_release(orders);
                }
            }
            None => {}
        }
    }

    fn on_locks_publish(&mut self, newest: Option<Newest>, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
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
            // Under a live lease only this computer publishes, so a newer
            // snapshot than the one the world builds on is its own: one
            // whose answer came too late, or never. Build on it.
            match newest {
                Some(n) => match n.snap {
                    Some(snap) => self.adopt_own(snap),
                    None => {}
                },
                None => {}
            }
            self.publish(orders);
        }
    }

    /// Whether `id` is the snapshot last sent to be published; it is not
    /// out any more.
    fn answers_publish(&mut self, id: SnapId) -> (r: bool)
        ensures final(self).now == old(self).now, final(self).settings == old(self).settings,
            final(self).lease == old(self).lease, final(self).beat_out == old(self).beat_out,
            final(self).stage == old(self).stage, final(self).save == old(self).save,
    {
        match self.publish_out {
            Some(out) => {
                if out.lock == id.lock && out.seq == id.seq {
                    self.publish_out = None;
                    true
                } else {
                    false
                }
            }
            None => false,
        }
    }

    /// Builds on `snap`, this computer's own snapshot, if it is newer than
    /// the base.
    fn adopt_own(&mut self, snap: SnapId)
        ensures final(self).now == old(self).now, final(self).settings == old(self).settings,
            final(self).lease == old(self).lease, final(self).stage == old(self).stage,
            final(self).save == old(self).save,
    {
        let newer = match self.base {
            Some(base) => snap.lock > base.lock || (snap.lock == base.lock && snap.seq > base.seq),
            None => true,
        };
        if newer {
            self.base = Some(snap);
            match self.lease {
                Some(lease) => {
                    if snap.lock == lease.lock && snap.seq > self.seq {
                        self.seq = snap.seq;
                    }
                }
                None => {}
            }
        }
    }

    fn on_locks_release(&mut self, newest: Option<Newest>, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        match self.stage {
            Stage::Releasing { sent: false } => {}
            _ => return,
        }
        self.release_listed = false;
        match self.lease {
            Some(lease) => {
                if self.is_newer(newest) {
                    self.note(Action::ReleaseLost, lease.lock);
                    self.lost(orders);
                } else if self.beat_out != NEVER || self.said_out != NEVER || self.checking {
                    // A heartbeat left meanwhile: list again once it is
                    // answered, so it cannot land after the release.
                    self.list_release(orders);
                } else if self.fresh() && self.acked == self.seq && self.now >= self.load_at {
                    self.send_release(orders);
                } else {
                    // Not yet safe to let go: keep the lock until it goes
                    // stale, as a crash would.
                    self.finish(Outcome::Failed { step: Step::Release }, orders);
                }
            }
            None => {}
        }
    }

    fn on_locks_retake(&mut self, newest: Option<Newest>, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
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
                    self.send_retake(newest, lock, orders);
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

    fn on_locks_failed(&mut self, why: Why, denied: bool, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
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
                    } else {
                        self.list_release(orders);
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
    fn heartbeat_refused(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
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

    fn begin_pull(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        if self.lease.is_some() && self.now >= self.load_at {
            self.send_pull(orders);
        }
    }

    fn pull_failed(&mut self, step: Step, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        match self.stage {
            Stage::Pulling => {
                self.ending = Ending::Failed { step };
                self.begin_release(orders);
            }
            _ => {}
        }
    }

    /// The server is gone: exited, killed, or never started.
    fn on_server_gone(&mut self, never_started: bool, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        self.server = Server::Off;
        match self.stage {
            Stage::Running => {
                self.close_tunnel(orders);
                if never_started {
                    self.ending = Ending::Failed { step: Step::StartServer };
                    self.save = Save::Idle;
                    self.begin_release(orders);
                } else {
                    match self.save {
                        // A snapshot on its way may land: wait for its
                        // answer, so the last save builds on it
                        // (`poll_running` starts it then).
                        Save::Publishing { id: _ } => {}
                        // Whatever else runs (a check, a copy) answers into
                        // nothing.
                        _ => {
                            self.save = Save::Idle;
                            self.begin_flush(orders);
                        }
                    }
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
    fn begin_flush(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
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
        orders.push(Order::Stage { running: false, force: self.acked != self.seq });
    }

    /// Publishes the staged world as the next snapshot under the lease.
    fn publish(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        let running = match self.stage {
            Stage::Running | Stage::Flushing => true,
            _ => false,
        };
        match self.lease {
            Some(lease) => {
                if self.seq >= END_OF_TIME || !running {
                    self.save_failed(false, orders);
                    return;
                }
                #[cfg(not(feature = "control-publish-stale"))]
                {
                    if !self.fresh() {
                        self.save_failed(true, orders);
                        return;
                    }
                }
                let id = SnapId { lock: lease.lock, seq: self.seq + 1 };
                self.send_publish(id, orders);
            }
            None => {}
        }
    }

    fn save_done(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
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

    fn save_failed(&mut self, retry: bool, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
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

    fn begin_release(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        self.stage = Stage::Releasing { sent: false };
        self.release_listed = false;
        self.list_release(orders);
    }

    /// Checks for a newer lock before letting go, once no heartbeat is on
    /// its way: one landing after the release would undo it.
    fn list_release(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
            final(self).lease == old(self).lease, final(self).beat_out == old(self).beat_out,
    {
        match self.stage {
            Stage::Releasing { sent: false } => {
                if !self.release_listed && !self.checking && self.beat_out == NEVER
                    && self.said_out == NEVER
                {
                    self.release_listed = true;
                    orders.push(Order::ListLocks { why: Why::Release });
                }
            }
            _ => {}
        }
    }

    /// Whether the lease is still being kept fresh: not once the release
    /// is on its way.
    fn beats_now(&self) -> bool {
        match self.stage {
            Stage::Releasing { sent: true } | Stage::Done { outcome: _ } => false,
            _ => true,
        }
    }

    fn set_aside(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        self.stage = Stage::SettingAside;
        orders.push(Order::SetAside);
    }

    fn stop_server(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease == old(self).lease,
    {
        self.server = Server::Stopping;
        orders.push(Order::Tell { news: News::Stopping });
        orders.push(Order::StopServer);
    }

    // -----------------------------------------------------------------------
    // The tunnel
    // -----------------------------------------------------------------------

    fn open_tunnel(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease == old(self).lease,
    {
        self.tunnel = Tunnel::Opening;
        orders.push(Order::Tell { news: News::OpeningTunnel });
        orders.push(Order::OpenTunnel);
    }

    fn close_tunnel(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings, final(self).lease == old(self).lease,
    {
        match self.tunnel {
            Tunnel::Off | Tunnel::Waiting { until: _ } => {}
            _ => orders.push(Order::CloseTunnel),
        }
        self.tunnel = Tunnel::Off;
    }

    fn tunnel_failed(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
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
    fn poll(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        let now = self.now;
        match self.lease {
            Some(_) => {
                // One heartbeat at a time: an answer to an older one would
                // be dropped, and the lease would count from too early.
                if !self.checking && self.beat_out == NEVER && self.beats_now() && now >= self.next_beat {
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
                        orders.push(Order::Stage { running: false, force: self.acked != self.seq });
                    }
                }
                _ => {}
            },
            Stage::Running => self.poll_running(orders),
            _ => {}
        }
    }

    fn poll_running(&mut self, orders: &mut Vec<Order>)
        ensures no_kill(old(orders)@) ==> no_kill(final(orders)@), final(self).now == old(self).now, final(self).settings == old(self).settings,
    {
        let now = self.now;
        let idle = match self.save {
            Save::Idle => true,
            _ => false,
        };
        // The server is gone, and the save that was on its way is answered:
        // the last save.
        match self.server {
            Server::Off => {
                match self.save {
                    Save::Idle | Save::Waiting { until: _ } => {
                        self.save = Save::Idle;
                        self.begin_flush(orders);
                    }
                    _ => {}
                }
                return;
            }
            _ => {}
        }
        if self.stop_asked {
            // Stop once no save is under way: the copy must not catch the
            // world mid-change.
            match self.server {
                Server::Starting | Server::Up => {
                    if idle {
                        self.close_tunnel(orders);
                        self.stop_server(orders);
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
