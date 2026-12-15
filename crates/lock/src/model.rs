//! Proof A: the host lock's design keeps both promises.
//!
//! This is the model of specs/hostlock/HostLock.tla, written in Verus, with
//! snapshots added. It proves, for any number of hosts, locks, snapshots
//! and requests in flight, and any timing that meets `timing_ok`:
//!
//! - **One server**: at most one host serves the realm at a time.
//! - **No lost saves**: every snapshot ever published is part of the
//!   newest one, so none is overwritten by an older or forked world.
//!
//! A request may land and still look failed to its sender (`Land`): the
//! model never lets a host learn more than OneDrive told it.
#[allow(unused_imports)]
use vstd::prelude::*;

verus! {

pub type Host = int;

/// A snapshot's name: the lock it was published under, and its number
/// under that lock. Names are ordered by lock, then number.
pub struct Snap {
    pub lock: int,
    pub seq: int,
}

pub open spec fn before(a: Snap, b: Snap) -> bool {
    a.lock < b.lock || (a.lock == b.lock && a.seq < b.seq)
}

/// No snapshot yet.
pub open spec fn none() -> Snap {
    Snap { lock: 0, seq: 0 }
}

pub enum Phase {
    Idle,
    Taking,
    Loading,
    Running,
    Flushing,
    Fenced,
    Retaking,
}

/// One host, as in HostLock.tla's `st[h]`.
pub struct HostSt {
    pub phase: Phase,
    pub lock: int,
    /// When the request that last confirmed the lease was sent.
    pub last_ok: int,
    pub awake: bool,
    pub online: bool,
    pub beating: bool,
    /// Not before this may the host read the realm (taking back its own
    /// live lock) or let go of it (after taking back a fenced lock).
    pub load_at: int,
    /// Whether the host has read the realm under this lock.
    pub pulled: bool,
    /// The last snapshot number this host sent under its lock.
    pub seq: int,
    /// The last one OneDrive confirmed.
    pub acked: int,
    /// Every snapshot the host's world includes (ghost).
    pub has: Set<Snap>,
}

pub enum Kind {
    Lock,
    Beat,
    Release,
    Publish,
    /// OneDrive's answer to a heartbeat, on its way back. It carries the
    /// heartbeat's send time.
    Answer,
    /// A heartbeat that only says what the host does; it renews nothing.
    Say,
}

/// A request on its way to OneDrive.
pub struct Msg {
    pub kind: Kind,
    pub from: Host,
    pub lock: int,
    pub sent: int,
    /// A lock request that takes back the sender's own lock: the new
    /// holder waits for its old requests to land.
    pub back: bool,
    /// The snapshot published, or the last one before letting go.
    pub snap: Snap,
    /// What the published snapshot includes (ghost).
    pub has: Set<Snap>,
}

/// A lock's heartbeat: when it last changed, whether it was let go, and
/// when its holder may read the realm.
pub struct Heart {
    pub at: int,
    pub released: bool,
    pub settle: int,
}

pub struct Consts {
    pub hosts: Set<Host>,
    pub stale: int,
    pub fence: int,
    pub max_delay: int,
}

/// The timing the design rests on: a lease expires `max_delay` before the
/// lock goes stale (`Timing::fence`), and a request lands well within a
/// lease.
#[cfg(not(feature = "model-control-stale-equals-fence"))]
pub open spec fn timing_ok(c: Consts) -> bool {
    &&& 0 < c.max_delay
    &&& c.max_delay <= c.fence
    &&& c.fence + c.max_delay <= c.stale
}

/// Control: no margin between the end of a lease and the lock going stale.
#[cfg(feature = "model-control-stale-equals-fence")]
pub open spec fn timing_ok(c: Consts) -> bool {
    &&& 0 < c.max_delay
    &&& c.max_delay <= c.fence
    &&& c.fence <= c.stale
}

/// `top` is the newest lock's number; locks 1..top are all taken.
/// `snaps` holds every snapshot ever published, with what it includes;
/// `newest` is the greatest of them.
pub struct State {
    pub now: int,
    pub top: int,
    pub locks: Map<int, Host>,
    pub hb: Map<int, Heart>,
    pub msgs: Set<Msg>,
    pub st: Map<Host, HostSt>,
    pub snaps: Map<Snap, Set<Snap>>,
    pub newest: Snap,
}

pub open spec fn leased(p: Phase) -> bool {
    p is Loading || p is Running || p is Flushing
}

/// Phases that still hold a world built under the host's lock.
pub open spec fn held(p: Phase) -> bool {
    leased(p) || p is Fenced || p is Retaking
}

pub open spec fn serving(s: State, h: Host) -> bool {
    s.st[h].phase is Running && s.st[h].awake
}

pub open spec fn ready(s: State, h: Host) -> bool {
    s.st[h].awake && s.st[h].online
}

pub open spec fn fresh(c: Consts, s: State, h: Host) -> bool {
    s.now - s.st[h].last_ok < c.fence
}

pub open spec fn newer(s: State, g: int) -> bool {
    s.top > g
}

#[cfg(not(feature = "model-control-take-live-lock"))]
pub open spec fn free(c: Consts, s: State, h: Host) -> bool {
    s.top == 0 || s.hb[s.top].released || s.now - s.hb[s.top].at > c.stale || s.locks[s.top] == h
}

/// Control: anyone may take a live lock.
#[cfg(feature = "model-control-take-live-lock")]
pub open spec fn free(c: Consts, s: State, h: Host) -> bool {
    true
}

pub open spec fn own_live(c: Consts, s: State, h: Host) -> bool {
    s.top > 0 && s.locks[s.top] == h && !s.hb[s.top].released && s.now - s.hb[s.top].at <= c.stale
}

pub open spec fn request(kind: Kind, h: Host, g: int, now: int) -> Msg {
    Msg { kind, from: h, lock: g, sent: now, back: false, snap: none(), has: Set::empty() }
}

pub open spec fn lock_request(h: Host, g: int, now: int, back: bool) -> Msg {
    Msg { kind: Kind::Lock, from: h, lock: g, sent: now, back, snap: none(), has: Set::empty() }
}

pub open spec fn release_request(h: Host, g: int, now: int, seq: int) -> Msg {
    Msg { kind: Kind::Release, from: h, lock: g, sent: now, back: false, snap: Snap { lock: g, seq }, has: Set::empty() }
}

pub open spec fn publish_request(h: Host, g: int, now: int, seq: int, has: Set<Snap>) -> Msg {
    Msg { kind: Kind::Publish, from: h, lock: g, sent: now, back: false, snap: Snap { lock: g, seq }, has }
}

/// What a host's world includes once it has read the newest snapshot.
pub open spec fn pulled_has(s: State) -> Set<Snap> {
    if s.newest.lock == 0 { Set::empty() } else { s.snaps[s.newest].insert(s.newest) }
}

pub open spec fn idle_host() -> HostSt {
    HostSt {
        phase: Phase::Idle, lock: 0, last_ok: 0, awake: true, online: true, beating: false,
        load_at: 0, pulled: false, seq: 0, acked: 0, has: Set::empty(),
    }
}

pub open spec fn init(c: Consts, s: State) -> bool {
    &&& s.now == 0
    &&& s.top == 0
    &&& s.locks == Map::<int, Host>::empty()
    &&& s.hb == Map::<int, Heart>::empty()
    &&& s.msgs == Set::<Msg>::empty()
    &&& s.snaps == Map::<Snap, Set<Snap>>::empty()
    &&& s.newest == none()
    &&& s.st.dom() == c.hosts
    &&& forall|h: Host| c.hosts.contains(h) ==> #[trigger] s.st[h] == idle_host()
}

pub enum Step {
    Take(Host),
    Pull(Host),
    Load(Host),
    Beat(Host),
    Say(Host),
    Publish(Host),
    Stop(Host),
    Release(Host),
    SelfFence(Host),
    Retake(Host),
    Crash(Host),
    Sleep(Host),
    Wake(Host),
    Disconnect(Host),
    Reconnect(Host),
    /// OneDrive carries out a request and its sender hears so.
    Apply(Msg),
    /// OneDrive carries out a request, but the answer is lost.
    Land(Msg),
    /// A request never reaches OneDrive.
    Drop(Msg),
    Tick,
}

/// Sets host h, leaving the rest as it was.
pub open spec fn with_host(s: State, h: Host, x: HostSt) -> State {
    State { st: s.st.insert(h, x), ..s }
}

pub open spec fn lost(s: State, h: Host) -> HostSt {
    HostSt { phase: Phase::Idle, beating: false, ..s.st[h] }
}

/// Where a host whose lease ran out goes: a host that has not read the
/// realm has nothing to keep and gives up.
pub open spec fn fenced_phase(x: HostSt) -> Phase {
    if x.phase is Loading && !x.pulled { Phase::Idle } else { Phase::Fenced }
}

/// The host asks for the next lock. Taking back its own live lock, it
/// will wait for its old requests (`back`); it may wait for its own lock
/// in any case.
pub open spec fn take_with(c: Consts, s: State, s2: State, h: Host, back: bool) -> bool {
    &&& s.st[h].phase is Idle && ready(s, h) && free(c, s, h)
    &&& own_live(c, s, h) ==> back
    &&& back ==> s.top > 0 && s.locks[s.top] == h
    &&& s2 == State {
        msgs: s.msgs.insert(lock_request(h, s.top + 1, s.now, back)),
        st: s.st.insert(h, HostSt { phase: Phase::Taking, ..s.st[h] }),
        ..s
    }
}

pub open spec fn take(c: Consts, s: State, s2: State, h: Host) -> bool {
    exists|back: bool| take_with(c, s, s2, h, back)
}

/// The host writes its heartbeat to say what it does
/// (`Order::WriteBeat` outside the periodic beat).
pub open spec fn say(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& leased(s.st[h].phase) && ready(s, h) && fresh(c, s, h)
    &&& s2 == State { msgs: s.msgs.insert(request(Kind::Say, h, s.st[h].lock, s.now)), ..s }
}

/// The host reads the newest snapshot (`Order::Pull`).
pub open spec fn pull(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& s.st[h].phase is Loading && ready(s, h) && !s.st[h].pulled && s.now >= s.st[h].load_at
    &&& s2 == with_host(s, h, HostSt { pulled: true, has: pulled_has(s), ..s.st[h] })
}

/// The host starts its server (`Order::StartServer`).
pub open spec fn load(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& s.st[h].phase is Loading && ready(s, h) && s.st[h].pulled && fresh(c, s, h)
    &&& s2 == with_host(s, h, HostSt { phase: Phase::Running, ..s.st[h] })
}

pub open spec fn beat(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& leased(s.st[h].phase) && ready(s, h) && !s.st[h].beating
    &&& if newer(s, s.st[h].lock) {
        s2 == with_host(s, h, lost(s, h))
    } else {
        s2 == State {
            msgs: s.msgs.insert(request(Kind::Beat, h, s.st[h].lock, s.now)),
            st: s.st.insert(h, HostSt { beating: true, ..s.st[h] }),
            ..s
        }
    }
}

/// Who may publish: a host serving or saving, under a fresh lease.
#[cfg(not(feature = "model-control-publish-stale"))]
pub open spec fn may_publish(c: Consts, s: State, h: Host) -> bool {
    (s.st[h].phase is Running || s.st[h].phase is Flushing) && fresh(c, s, h)
}

/// Control: a host whose lease ran out publishes anyway.
#[cfg(feature = "model-control-publish-stale")]
pub open spec fn may_publish(c: Consts, s: State, h: Host) -> bool {
    s.st[h].phase is Running || s.st[h].phase is Flushing || s.st[h].phase is Fenced
}

/// The host publishes its world as the next snapshot under its lock
/// (`Order::Publish`).
pub open spec fn publish(c: Consts, s: State, s2: State, h: Host) -> bool {
    let x = s.st[h];
    let snap = Snap { lock: x.lock, seq: x.seq + 1 };
    &&& may_publish(c, s, h) && ready(s, h) && x.pulled
    &&& s2 == State {
        msgs: s.msgs.insert(publish_request(h, x.lock, s.now, x.seq + 1, x.has)),
        st: s.st.insert(h, HostSt { seq: x.seq + 1, has: x.has.insert(snap), ..x }),
        ..s
    }
}

pub open spec fn stop(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& serving(s, h)
    &&& s2 == with_host(s, h, HostSt { phase: Phase::Flushing, ..s.st[h] })
}

/// The host lets go, once its last snapshot is confirmed. Until the
/// answer comes it still has its world, so it waits like a fenced host.
pub open spec fn release(c: Consts, s: State, s2: State, h: Host) -> bool {
    let x = s.st[h];
    &&& (x.phase is Flushing || x.phase is Loading) && ready(s, h) && fresh(c, s, h) && !x.beating
    &&& x.acked == x.seq && s.now >= x.load_at
    &&& s2 == State {
        msgs: if newer(s, x.lock) { s.msgs } else {
            s.msgs.insert(release_request(h, x.lock, s.now, x.seq))
        },
        st: s.st.insert(h, HostSt { phase: fenced_phase(x), ..x }),
        ..s
    }
}

pub open spec fn self_fence(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& leased(s.st[h].phase) && s.st[h].awake && s.now - s.st[h].last_ok >= c.fence
    // Heartbeats are kept per lock: one still on its way no longer counts.
    &&& s2 == with_host(s, h, HostSt { phase: fenced_phase(s.st[h]), beating: false, ..s.st[h] })
}

pub open spec fn retake(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& s.st[h].phase is Fenced && ready(s, h)
    &&& if s.top == s.st[h].lock {
        s2 == State {
            msgs: s.msgs.insert(lock_request(h, s.top + 1, s.now, true)),
            st: s.st.insert(h, HostSt { phase: Phase::Retaking, ..s.st[h] }),
            ..s
        }
    } else {
        s2 == with_host(s, h, HostSt { phase: Phase::Idle, ..s.st[h] })
    }
}

pub open spec fn crash(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& !(s.st[h].phase is Idle)
    &&& s2 == with_host(s, h, HostSt { phase: Phase::Idle, beating: false, ..s.st[h] })
}

pub open spec fn sleep(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& s.st[h].awake
    &&& s2 == with_host(s, h, HostSt { awake: false, ..s.st[h] })
}

/// Waking, the host checks its lease before its server serves again.
#[cfg(not(feature = "model-control-wake-unchecked"))]
pub open spec fn wake(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& !s.st[h].awake
    &&& s2 == with_host(s, h, HostSt {
        awake: true,
        phase: if leased(s.st[h].phase) && s.now - s.st[h].last_ok >= c.fence {
            fenced_phase(s.st[h])
        } else {
            s.st[h].phase
        },
        ..s.st[h]
    })
}

/// Control: a host wakes and serves on, without looking at its lease.
#[cfg(feature = "model-control-wake-unchecked")]
pub open spec fn wake(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& !s.st[h].awake
    &&& s2 == with_host(s, h, HostSt { awake: true, ..s.st[h] })
}

pub open spec fn disconnect(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& s.st[h].online
    &&& s2 == with_host(s, h, HostSt { online: false, ..s.st[h] })
}

pub open spec fn reconnect(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& !s.st[h].online
    &&& s2 == with_host(s, h, HostSt { online: true, ..s.st[h] })
}

/// When the holder of a lock created by `m` may read the realm.
pub open spec fn settle_of(c: Consts, m: Msg) -> int {
    if m.back { m.sent + c.max_delay + 1 } else { 0 }
}

/// OneDrive applies a lock request: it creates the lock if the number is
/// free. The answer reaches the host at once.
pub open spec fn apply_lock(c: Consts, s: State, s2: State, m: Msg) -> bool {
    let rest = s.msgs.remove(m);
    let h = m.from;
    let settle = settle_of(c, m);
    if !s.locks.dom().contains(m.lock) {
        s2 == State {
            top: m.lock,
            locks: s.locks.insert(m.lock, h),
            hb: s.hb.insert(m.lock, Heart { at: s.now, released: false, settle }),
            msgs: rest,
            st: if s.st[h].phase is Taking {
                s.st.insert(h, HostSt {
                    phase: Phase::Loading, lock: m.lock, last_ok: m.sent, load_at: settle,
                    pulled: false, seq: 0, acked: 0, has: Set::empty(),
                    ..s.st[h]
                })
            } else if s.st[h].phase is Retaking && m.lock == s.st[h].lock + 1 {
                s.st.insert(h, HostSt {
                    phase: Phase::Flushing, lock: m.lock, last_ok: m.sent, load_at: settle,
                    seq: 0, acked: 0,
                    ..s.st[h]
                })
            } else {
                s.st
            },
            ..s
        }
    } else {
        s2 == State {
            msgs: rest,
            st: if s.st[h].phase is Taking || s.st[h].phase is Retaking {
                s.st.insert(h, HostSt { phase: Phase::Idle, ..s.st[h] })
            } else {
                s.st
            },
            ..s
        }
    }
}

/// A heartbeat lands; its answer starts back.
pub open spec fn apply_beat(c: Consts, s: State, s2: State, m: Msg) -> bool {
    s2 == State {
        hb: s.hb.insert(m.lock, Heart { at: s.now, ..s.hb[m.lock] }),
        msgs: s.msgs.remove(m).insert(request(Kind::Answer, m.from, m.lock, m.sent)),
        ..s
    }
}

/// When the lease counts from, once the answer to heartbeat `m` arrives.
#[cfg(not(feature = "model-control-lease-from-answer"))]
pub open spec fn renewed(s: State, m: Msg) -> int {
    m.sent
}

/// Control: the lease counts from the answer.
#[cfg(feature = "model-control-lease-from-answer")]
pub open spec fn renewed(s: State, m: Msg) -> int {
    s.now
}

/// The answer reaches the host: its lease now counts from when the
/// heartbeat was sent.
pub open spec fn apply_answer(c: Consts, s: State, s2: State, m: Msg) -> bool {
    let h = m.from;
    s2 == State {
        msgs: s.msgs.remove(m),
        st: if s.st[h].lock == m.lock && s.st[h].beating {
            s.st.insert(h, HostSt { beating: false, last_ok: renewed(s, m), ..s.st[h] })
        } else {
            s.st
        },
        ..s
    }
}

pub open spec fn apply_say(c: Consts, s: State, s2: State, m: Msg) -> bool {
    s2 == State {
        hb: s.hb.insert(m.lock, Heart { at: s.now, ..s.hb[m.lock] }),
        msgs: s.msgs.remove(m),
        ..s
    }
}

pub open spec fn apply_release(c: Consts, s: State, s2: State, m: Msg) -> bool {
    s2 == State {
        hb: s.hb.insert(m.lock, Heart { released: true, ..s.hb[m.lock] }),
        msgs: s.msgs.remove(m),
        ..s
    }
}

/// OneDrive creates the snapshot's manifest, unless that name is taken.
/// The sender hears so only if `told`.
pub open spec fn apply_publish(c: Consts, s: State, s2: State, m: Msg, told: bool) -> bool {
    let h = m.from;
    let new = !s.snaps.dom().contains(m.snap);
    s2 == State {
        snaps: if new { s.snaps.insert(m.snap, m.has) } else { s.snaps },
        newest: if new && before(s.newest, m.snap) { m.snap } else { s.newest },
        msgs: s.msgs.remove(m),
        st: if told && leased(s.st[h].phase) && s.st[h].lock == m.lock && m.snap.seq > s.st[h].acked {
            s.st.insert(h, HostSt { acked: m.snap.seq, ..s.st[h] })
        } else {
            s.st
        },
        ..s
    }
}

pub open spec fn apply(c: Consts, s: State, s2: State, m: Msg) -> bool {
    &&& s.msgs.contains(m)
    &&& match m.kind {
        Kind::Lock => apply_lock(c, s, s2, m),
        Kind::Beat => apply_beat(c, s, s2, m),
        Kind::Release => apply_release(c, s, s2, m),
        Kind::Publish => apply_publish(c, s, s2, m, true),
        Kind::Answer => apply_answer(c, s, s2, m),
        Kind::Say => apply_say(c, s, s2, m),
    }
}

pub open spec fn land(c: Consts, s: State, s2: State, m: Msg) -> bool {
    &&& s.msgs.contains(m)
    &&& m.kind is Publish
    &&& apply_publish(c, s, s2, m, false)
}

/// A request is lost: it never reaches OneDrive. The host gives up on it.
pub open spec fn drop_msg(c: Consts, s: State, s2: State, m: Msg) -> bool {
    let h = m.from;
    &&& s.msgs.contains(m)
    &&& s2 == State {
        msgs: s.msgs.remove(m),
        st: if (m.kind is Beat || m.kind is Answer) && s.st[h].lock == m.lock {
            s.st.insert(h, HostSt { beating: false, ..s.st[h] })
        } else if m.kind is Lock && s.st[h].phase is Taking {
            s.st.insert(h, HostSt { phase: Phase::Idle, ..s.st[h] })
        } else if m.kind is Lock && s.st[h].phase is Retaking {
            s.st.insert(h, HostSt { phase: Phase::Fenced, ..s.st[h] })
        } else {
            s.st
        },
        ..s
    }
}

/// Time passes. Every request lands within `max_delay`, and an awake host
/// fences the moment its lease reaches `fence`.
#[cfg(not(feature = "model-control-no-fence-on-tick"))]
pub open spec fn tick(c: Consts, s: State, s2: State) -> bool {
    &&& forall|m: Msg| #[trigger] s.msgs.contains(m) ==> s.now + 1 - m.sent <= c.max_delay
    &&& forall|h: Host| c.hosts.contains(h) ==>
        !(#[trigger] s.st[h].awake && leased(s.st[h].phase) && s.now + 1 - s.st[h].last_ok > c.fence)
    &&& s2 == State { now: s.now + 1, ..s }
}

/// Control: time runs past the end of a lease.
#[cfg(feature = "model-control-no-fence-on-tick")]
pub open spec fn tick(c: Consts, s: State, s2: State) -> bool {
    &&& forall|m: Msg| #[trigger] s.msgs.contains(m) ==> s.now + 1 - m.sent <= c.max_delay
    &&& s2 == State { now: s.now + 1, ..s }
}

pub open spec fn host_step(c: Consts, s: State, s2: State, h: Host, step: Step) -> bool {
    c.hosts.contains(h) && match step {
        Step::Take(_) => take(c, s, s2, h),
        Step::Pull(_) => pull(c, s, s2, h),
        Step::Load(_) => load(c, s, s2, h),
        Step::Beat(_) => beat(c, s, s2, h),
        Step::Say(_) => say(c, s, s2, h),
        Step::Publish(_) => publish(c, s, s2, h),
        Step::Stop(_) => stop(c, s, s2, h),
        Step::Release(_) => release(c, s, s2, h),
        Step::SelfFence(_) => self_fence(c, s, s2, h),
        Step::Retake(_) => retake(c, s, s2, h),
        Step::Crash(_) => crash(c, s, s2, h),
        Step::Sleep(_) => sleep(c, s, s2, h),
        Step::Wake(_) => wake(c, s, s2, h),
        Step::Disconnect(_) => disconnect(c, s, s2, h),
        Step::Reconnect(_) => reconnect(c, s, s2, h),
        _ => false,
    }
}

pub open spec fn next_by(c: Consts, s: State, s2: State, step: Step) -> bool {
    match step {
        Step::Take(h) | Step::Pull(h) | Step::Load(h) | Step::Beat(h) | Step::Say(h) | Step::Publish(h)
        | Step::Stop(h) | Step::Release(h) | Step::SelfFence(h) | Step::Retake(h)
        | Step::Crash(h) | Step::Sleep(h) | Step::Wake(h) | Step::Disconnect(h)
        | Step::Reconnect(h) => host_step(c, s, s2, h, step),
        Step::Apply(m) => apply(c, s, s2, m),
        Step::Land(m) => land(c, s, s2, m),
        Step::Drop(m) => drop_msg(c, s, s2, m),
        Step::Tick => tick(c, s, s2),
    }
}

pub open spec fn next(c: Consts, s: State, s2: State) -> bool {
    exists|step: Step| next_by(c, s, s2, step)
}

/// Promise 1: at most one server serves players at a time.
pub open spec fn one_server(c: Consts, s: State) -> bool {
    forall|h1: Host, h2: Host|
        c.hosts.contains(h1) && c.hosts.contains(h2) && #[trigger] serving(s, h1) && #[trigger] serving(s, h2)
            ==> h1 == h2
}

/// Promise 2: every snapshot ever published is part of the newest one.
pub open spec fn no_lost_saves(s: State) -> bool {
    forall|x: Snap| #[trigger] s.snaps.dom().contains(x) ==> x == s.newest || s.snaps[s.newest].contains(x)
}

// ---------------------------------------------------------------------------
// The proof: an invariant that holds at the start, is kept by every step,
// and gives both promises.
// ---------------------------------------------------------------------------

/// A host whose lock is newest-but-one or older.
pub open spec fn behind(s: State, h: Host) -> bool {
    leased(s.st[h].phase) && s.st[h].lock < s.top
}

/// A heartbeat or snapshot of lock `g` is on its way.
pub open spec fn in_flight(s: State, g: int) -> bool {
    exists|m: Msg| #[trigger] s.msgs.contains(m) && refreshes(m) && m.lock == g
}

/// Requests that write to a lock's files: heartbeats and snapshots.
pub open spec fn refreshes(m: Msg) -> bool {
    m.kind is Beat || m.kind is Publish || m.kind is Say
}

pub open spec fn inv_store(c: Consts, s: State) -> bool {
    &&& s.now >= 0
    &&& s.top >= 0
    &&& forall|g: int| #[trigger] s.locks.dom().contains(g) <==> 1 <= g <= s.top
    &&& forall|g: int| 1 <= g <= s.top ==> #[trigger] s.hb.dom().contains(g)
    &&& forall|g: int| 1 <= g <= s.top ==> #[trigger] s.hb[g].at <= s.now
    &&& forall|g: int| 1 <= g <= s.top ==> c.hosts.contains(#[trigger] s.locks[g])
    &&& forall|g: int| 1 <= g <= s.top ==>
        #[trigger] s.hb[g].settle == 0 || s.hb[g].settle <= s.hb[g].at + c.max_delay + 1
    &&& s.st.dom() == c.hosts
}

pub open spec fn inv_snaps(s: State) -> bool {
    &&& s.newest.lock == 0 ==> forall|x: Snap| !(#[trigger] s.snaps.dom().contains(x))
    &&& s.newest.lock != 0 ==> s.snaps.dom().contains(s.newest)
    &&& forall|x: Snap| #[trigger] s.snaps.dom().contains(x) ==>
        1 <= x.lock <= s.top && 1 <= x.seq && (x == s.newest || before(x, s.newest))
    &&& forall|x: Snap, y: Snap| #[trigger] s.snaps.dom().contains(x) && #[trigger] s.snaps.dom().contains(y)
        && before(x, y) ==> s.snaps[y].contains(x)
}

/// A snapshot on its way is covered: it is older than the newest (so part
/// of it), or it belongs to the newest lock, which nobody else may take
/// before it lands, or its sender is taking its lock back and waits for it.
pub open spec fn covered(c: Consts, s: State, m: Msg) -> bool {
    ||| before(m.snap, s.newest)
    ||| (m.lock == s.top && !s.hb[s.top].released)
    ||| (m.lock < s.top && s.locks[s.top] == m.from && !s.hb[s.top].released
         && m.sent + c.max_delay < s.hb[s.top].settle)
}

pub open spec fn msg_ok(c: Consts, s: State, m: Msg) -> bool {
    &&& c.hosts.contains(m.from)
    &&& m.sent <= s.now
    &&& s.now - m.sent <= c.max_delay
    &&& match m.kind {
        Kind::Lock => 1 <= m.lock <= s.top + 1,
        _ => 1 <= m.lock <= s.top && s.locks[m.lock] == m.from,
    }
    // A heartbeat or snapshot was sent within a lease of the lock's last
    // landing.
    &&& refreshes(m) ==> m.sent - s.hb[m.lock].at <= c.fence
    // An answer comes back from a heartbeat that landed.
    &&& m.kind is Answer ==> m.sent <= s.hb[m.lock].at
    // A lock request for the next number that does not take back the
    // sender's own live lock was sent once the newest lock had gone
    // stale, or was let go; nothing of its holder's can refresh it since.
    &&& (m.kind is Lock && m.lock == s.top + 1 && s.top >= 1 && !m.back && !s.hb[s.top].released)
        ==> stale_since(c, s, m.sent)
    &&& (m.kind is Lock && m.lock == s.top + 1 && m.back) ==> s.top >= 1 && s.locks[s.top] == m.from
    // A host waiting for its own lock holds no lease under it.
    &&& (m.kind is Lock && m.lock == s.top + 1) ==> !leased(s.st[m.from].phase)
    // A host that let go holds no lease under that lock, and its last
    // snapshot had landed.
    &&& m.kind is Release ==> !(leased(s.st[m.from].phase) && s.st[m.from].lock == m.lock)
    &&& m.kind is Release ==> m.snap.lock == m.lock && m.sent >= s.hb[m.lock].settle
        && (m.snap.seq >= 1 ==> s.snaps.dom().contains(m.snap))
    &&& m.kind is Publish ==> m.snap.lock == m.lock && 1 <= m.snap.seq
        && !s.snaps.dom().contains(m.snap) && covered(c, s, m)
}

/// The newest lock was stale at `t`, and nothing of its holder's can
/// refresh it since.
pub open spec fn stale_since(c: Consts, s: State, t: int) -> bool {
    &&& t - s.hb[s.top].at > c.stale
    &&& !in_flight(s, s.top)
    &&& forall|h: Host| c.hosts.contains(h) && leased(#[trigger] s.st[h].phase) && s.st[h].lock == s.top
        ==> t - s.st[h].last_ok > c.stale
}

pub open spec fn inv_msgs(c: Consts, s: State) -> bool {
    forall|m: Msg| #[trigger] s.msgs.contains(m) ==> msg_ok(c, s, m)
}

pub open spec fn is_pub(m: Msg) -> bool {
    m.kind is Publish
}

/// Snapshots in flight and stored agree: each includes every older one.
pub open spec fn inv_pairs(c: Consts, s: State) -> bool {
    &&& forall|x: Snap, m: Msg| #[trigger] s.snaps.dom().contains(x) && #[trigger] s.msgs.contains(m)
        && is_pub(m) && before(x, m.snap) ==> m.has.contains(x)
    &&& forall|x: Snap, m: Msg| #[trigger] s.snaps.dom().contains(x) && #[trigger] s.msgs.contains(m)
        && is_pub(m) && before(m.snap, x) ==> s.snaps[x].contains(m.snap)
    &&& forall|m1: Msg, m2: Msg| #[trigger] s.msgs.contains(m1) && #[trigger] s.msgs.contains(m2)
        && is_pub(m1) && is_pub(m2) && before(m1.snap, m2.snap) ==> m2.has.contains(m1.snap)
    &&& forall|m1: Msg, m2: Msg| #[trigger] s.msgs.contains(m1) && #[trigger] s.msgs.contains(m2)
        && is_pub(m1) && is_pub(m2) && m1.snap == m2.snap ==> m1 == m2
    // One heartbeat at a time per host and lock.
    &&& forall|m1: Msg, m2: Msg| #[trigger] s.msgs.contains(m1) && #[trigger] s.msgs.contains(m2)
        && (m1.kind is Beat || m1.kind is Answer) && (m2.kind is Beat || m2.kind is Answer)
        && m1.from == m2.from && m1.lock == m2.lock ==> m1 == m2
    // A release follows every snapshot of its lock.
    &&& forall|r: Msg, m: Msg| #[trigger] s.msgs.contains(r) && #[trigger] s.msgs.contains(m)
        && r.kind is Release && is_pub(m) && m.lock == r.lock ==> before(m.snap, r.snap)
    // A lock request was sent after every snapshot its sender has on the way.
    &&& forall|l: Msg, m: Msg| #[trigger] s.msgs.contains(l) && #[trigger] s.msgs.contains(m)
        && l.kind is Lock && l.lock == s.top + 1 && is_pub(m) && m.from == l.from ==> m.sent <= l.sent
}

pub open spec fn host_ok(c: Consts, s: State, h: Host) -> bool {
    let x = s.st[h];
    &&& held(x.phase) ==> 1 <= x.lock <= s.top && s.locks[x.lock] == h
    &&& leased(x.phase) ==> x.last_ok <= s.hb[x.lock].at
    &&& (leased(x.phase) && x.awake) ==> s.now - x.last_ok <= c.fence
    // A host behind a newer lock can no longer serve: its lease ran out,
    // and no heartbeat of its own can renew it.
    &&& behind(s, h) ==> s.now - x.last_ok > c.fence
    &&& behind(s, h) ==> !in_flight(s, x.lock)
    // A lock that was let go is held by nobody.
    &&& leased(x.phase) ==> !s.hb[x.lock].released
    // Snapshots under the host's lock.
    &&& held(x.phase) ==> 0 <= x.acked <= x.seq && x.load_at == s.hb[x.lock].settle
    &&& (held(x.phase) && x.acked >= 1) ==> s.snaps.dom().contains(Snap { lock: x.lock, seq: x.acked })
    &&& held(x.phase) ==> forall|y: Snap| #[trigger] s.snaps.dom().contains(y) && y.lock == x.lock ==> y.seq <= x.seq
    &&& (held(x.phase) && !(x.phase is Loading)) ==> x.pulled
    &&& (x.phase is Loading && !x.pulled) ==> x.seq == 0
    // The newest lock's holder, once it has read the realm, has every
    // stored snapshot in its world.
    &&& (held(x.phase) && x.pulled && x.lock == s.top) ==>
        forall|y: Snap| #[trigger] s.snaps.dom().contains(y) ==> x.has.contains(y)
}

/// Hosts and requests on their way.
pub open spec fn host_msg_ok(c: Consts, s: State, h: Host, m: Msg) -> bool {
    let x = s.st[h];
    // A heartbeat on its way, or its answer, is the one the host waits
    // for, sent since its lease was last confirmed.
    &&& (leased(x.phase) && (m.kind is Beat || m.kind is Answer) && m.from == h && m.lock == x.lock)
        ==> x.beating && m.sent >= x.last_ok
    // An answer cannot bring back a lease that a newer lock ended.
    &&& (behind(s, h) && m.kind is Answer && m.from == h && m.lock == x.lock) ==> s.now - m.sent > c.fence
    &&& (held(x.phase) && is_pub(m) && m.lock == x.lock) ==> m.snap.seq <= x.seq && m.snap.seq != x.acked
    &&& (held(x.phase) && x.pulled && x.lock == s.top && is_pub(m)) ==> x.has.contains(m.snap)
}

pub open spec fn inv_hosts(c: Consts, s: State) -> bool {
    &&& forall|h: Host| #[trigger] c.hosts.contains(h) ==> host_ok(c, s, h)
    &&& forall|h: Host, m: Msg| #[trigger] c.hosts.contains(h) && #[trigger] s.msgs.contains(m)
        ==> host_msg_ok(c, s, h, m)
}

pub open spec fn inv(c: Consts, s: State) -> bool {
    &&& inv_store(c, s)
    &&& inv_snaps(s)
    &&& inv_msgs(c, s)
    &&& inv_pairs(c, s)
    &&& inv_hosts(c, s)
}

proof fn init_establishes(c: Consts, s: State)
    requires init(c, s),
    ensures inv(c, s),
{
    assert(s.snaps.dom() =~= Set::<Snap>::empty());
}

pub proof fn inv_gives_one_server(c: Consts, s: State)
    requires timing_ok(c), inv(c, s),
    ensures one_server(c, s),
{
    assert forall|h1: Host, h2: Host|
        c.hosts.contains(h1) && c.hosts.contains(h2) && #[trigger] serving(s, h1) && #[trigger] serving(s, h2)
        implies h1 == h2 by {
        assert(host_ok(c, s, h1));
        assert(host_ok(c, s, h2));
        assert(s.st[h1].lock == s.top);
        assert(s.st[h2].lock == s.top);
    }
}

pub proof fn inv_gives_no_lost_saves(c: Consts, s: State)
    requires inv(c, s),
    ensures no_lost_saves(s),
{
    assert forall|x: Snap| #[trigger] s.snaps.dom().contains(x) implies
        x == s.newest || s.snaps[s.newest].contains(x) by {
        if x != s.newest {
            assert(s.snaps.dom().contains(s.newest));
        }
    }
}


/// A step that sends nothing new leaves no new heartbeat or snapshot in
/// flight.
proof fn no_new_flight(s: State, s2: State)
    requires forall|m: Msg| #[trigger] s2.msgs.contains(m) && refreshes(m) ==> s.msgs.contains(m),
    ensures forall|g: int| #[trigger] in_flight(s2, g) ==> in_flight(s, g),
{
    assert forall|g: int| #[trigger] in_flight(s2, g) implies in_flight(s, g) by {
        let mb = choose|mb: Msg| #[trigger] s2.msgs.contains(mb) && refreshes(mb) && mb.lock == g;
        assert(s.msgs.contains(mb));
    }
}

/// Steps of one host that change nothing but some of its own fields,
/// keeping what the invariant reads about it.
proof fn keeps_quiet_host(c: Consts, s: State, s2: State, h: Host)
    requires
        timing_ok(c), inv(c, s), c.hosts.contains(h),
        s2 == with_host(s, h, s2.st[h]),
        s2.st[h].lock == s.st[h].lock,
        s2.st[h].last_ok == s.st[h].last_ok,
        // A host out of its lease may forget its heartbeat.
        s2.st[h].beating == s.st[h].beating || (!leased(s2.st[h].phase) && !s2.st[h].beating),
        s2.st[h].load_at == s.st[h].load_at,
        s2.st[h].pulled == s.st[h].pulled,
        s2.st[h].seq == s.st[h].seq,
        s2.st[h].acked == s.st[h].acked,
        s2.st[h].has == s.st[h].has,
        // The phase either stays, or the host drops out of the lease.
        s2.st[h].phase == s.st[h].phase
            || s2.st[h].phase is Idle
            || (s2.st[h].phase is Fenced && leased(s.st[h].phase) && s.st[h].pulled)
            || (s2.st[h].phase is Running && s.st[h].phase is Loading)
            || (s2.st[h].phase is Flushing && s.st[h].phase is Running),
        // Waking or staying awake keeps the lease within its time.
        (leased(s2.st[h].phase) && s2.st[h].awake) ==> s.now - s.st[h].last_ok <= c.fence,
        (held(s2.st[h].phase) && !(s2.st[h].phase is Loading)) ==> s2.st[h].pulled,
    ensures inv(c, s2),
{
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    no_new_flight(s, s2);
    assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
        assert(msg_ok(c, s, m));
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
        if k == h {
            let x = s2.st[h];
            if held(x.phase) && x.pulled && x.lock == s2.top {
                assert forall|y: Snap| #[trigger] s2.snaps.dom().contains(y) implies x.has.contains(y) by {}
            }
            if held(x.phase) {
                assert forall|y: Snap| #[trigger] s2.snaps.dom().contains(y) && y.lock == x.lock implies y.seq <= x.seq by {}
            }
        }
    }
    assert forall|k: Host, m: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m)
        implies host_msg_ok(c, s2, k, m) by {
        assert(host_msg_ok(c, s, k, m));
    }
}

proof fn keeps_load(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), load(c, s, s2, h),
    ensures inv(c, s2),
{
    keeps_quiet_host(c, s, s2, h);
}

proof fn keeps_stop(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), stop(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(host_ok(c, s, h));
    keeps_quiet_host(c, s, s2, h);
}

proof fn keeps_self_fence(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), self_fence(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(host_ok(c, s, h));
    keeps_quiet_host(c, s, s2, h);
}

proof fn keeps_crash(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), crash(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    no_new_flight(s, s2);
    assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
        assert(msg_ok(c, s, m));
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
    }
    assert forall|k: Host, m: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m)
        implies host_msg_ok(c, s2, k, m) by {
        assert(host_msg_ok(c, s, k, m));
    }
}

proof fn keeps_sleep(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), sleep(c, s, s2, h),
    ensures inv(c, s2),
{
    keeps_quiet_host(c, s, s2, h);
}

proof fn keeps_wake(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), wake(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(host_ok(c, s, h));
    keeps_quiet_host(c, s, s2, h);
}

proof fn keeps_disconnect(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), disconnect(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(host_ok(c, s, h));
    keeps_quiet_host(c, s, s2, h);
}

proof fn keeps_reconnect(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), reconnect(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(host_ok(c, s, h));
    keeps_quiet_host(c, s, s2, h);
}

proof fn keeps_tick(c: Consts, s: State, s2: State)
    requires timing_ok(c), inv(c, s), tick(c, s, s2),
    ensures inv(c, s2),
{
    assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
        assert(msg_ok(c, s, m));
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
    }
    assert forall|k: Host, m: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m)
        implies host_msg_ok(c, s2, k, m) by {
        assert(host_msg_ok(c, s, k, m));
    }
}


/// The newest lock is free to take over at `s.now`, by its staleness: the
/// whole proof turns on this. Every heartbeat and snapshot its holder sent
/// has landed (`max_delay`), and the holder's lease ran out (`fence`)
/// before then.
proof fn stale_gives_stale_since(c: Consts, s: State)
    requires
        timing_ok(c), inv(c, s), s.top >= 1,
        s.now - s.hb[s.top].at > c.stale,
    ensures stale_since(c, s, s.now),
{
    if in_flight(s, s.top) {
        let mb = choose|mb: Msg| #[trigger] s.msgs.contains(mb) && refreshes(mb) && mb.lock == s.top;
        assert(msg_ok(c, s, mb));
    }
    assert forall|k: Host| c.hosts.contains(k) && leased(#[trigger] s.st[k].phase) && s.st[k].lock == s.top
        implies s.now - s.st[k].last_ok > c.stale by {
        assert(host_ok(c, s, k));
    }
}

proof fn keeps_take(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), take(c, s, s2, h),
    ensures inv(c, s2),
{
    let back = choose|back: bool| take_with(c, s, s2, h, back);
    let m0 = lock_request(h, s.top + 1, s.now, back);
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    assert forall|g: int| #[trigger] in_flight(s2, g) implies in_flight(s, g) by {
        let mb = choose|mb: Msg| #[trigger] s2.msgs.contains(mb) && refreshes(mb) && mb.lock == g;
        assert(s.msgs.contains(mb));
    }
    if s.top >= 1 && !back && !s.hb[s.top].released {
        stale_gives_stale_since(c, s);
    }
    assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
        if m != m0 {
            assert(msg_ok(c, s, m));
        }
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
    }
    assert forall|k: Host, m: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m)
        implies host_msg_ok(c, s2, k, m) by {
        if m != m0 {
            assert(host_msg_ok(c, s, k, m));
        }
    }
    assert forall|l: Msg, m: Msg| #[trigger] s2.msgs.contains(l) && #[trigger] s2.msgs.contains(m)
        && l.kind is Lock && l.lock == s2.top + 1 && is_pub(m) && m.from == l.from implies m.sent <= l.sent by {
        if m != m0 {
            assert(msg_ok(c, s, m));
        }
    }
}

proof fn keeps_pull(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), pull(c, s, s2, h),
    ensures inv(c, s2),
{
    let x = s.st[h];
    assert(host_ok(c, s, h));
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
        assert(msg_ok(c, s, m));
    }
    if x.lock == s.top {
        // Every stored snapshot is the newest or part of it.
        assert forall|y: Snap| #[trigger] s2.snaps.dom().contains(y) implies pulled_has(s).contains(y) by {
            if y != s.newest {
                assert(s.snaps.dom().contains(s.newest));
            }
        }
        // Every snapshot on its way is older than the newest: those of
        // this lock are none (nothing sent yet), and those of older locks
        // landed while the host waited (`load_at`).
        assert forall|m: Msg| #[trigger] s2.msgs.contains(m) && is_pub(m) implies pulled_has(s).contains(m.snap) by {
            assert(msg_ok(c, s, m));
            assert(host_msg_ok(c, s, h, m));
            if before(m.snap, s.newest) {
                assert(s.snaps.dom().contains(s.newest));
            } else if m.lock == s.top && !s.hb[s.top].released {
                assert(m.from == h);
                assert(false);
            } else {
                assert(s.now >= x.load_at);
                assert(false);
            }
        }
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
    }
    assert forall|k: Host, m: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m)
        implies host_msg_ok(c, s2, k, m) by {
        assert(host_msg_ok(c, s, k, m));
    }
}

proof fn keeps_beat(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), beat(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    assert(host_ok(c, s, h));
    if newer(s, s.st[h].lock) {
        no_new_flight(s, s2);
        assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
            assert(msg_ok(c, s, m));
        }
        assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
            assert(host_ok(c, s, k));
        }
        assert forall|k: Host, m: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m)
            implies host_msg_ok(c, s2, k, m) by {
            assert(host_msg_ok(c, s, k, m));
        }
    } else {
        let g = s.st[h].lock;
        let m0 = request(Kind::Beat, h, g, s.now);
        assert(g == s.top);
        // Only lock `g`'s heartbeats can be new.
        assert forall|g2: int| g2 != g && #[trigger] in_flight(s2, g2) implies in_flight(s, g2) by {
            let mb = choose|mb: Msg| #[trigger] s2.msgs.contains(mb) && refreshes(mb) && mb.lock == g2;
            assert(s.msgs.contains(mb));
        }
        assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
            if m != m0 {
                assert(msg_ok(c, s, m));
                // No takeover can be under way: h holds the newest lock,
                // awake and within its lease.
                if m.kind is Lock && m.lock == s.top + 1 && s.top >= 1 && !m.back && !s.hb[s.top].released {
                    assert(s.locks[s.top] == h);
                    assert(m.sent - s.st[h].last_ok > c.stale);
                    assert(false);
                }
            }
        }
        assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
            assert(host_ok(c, s, k));
        }
        assert forall|k: Host, m: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m)
            implies host_msg_ok(c, s2, k, m) by {
            if m != m0 {
                assert(host_msg_ok(c, s, k, m));
            }
        }
    }
}

proof fn keeps_publish(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), publish(c, s, s2, h),
    ensures inv(c, s2),
{
    let x = s.st[h];
    let g = x.lock;
    let snap = Snap { lock: g, seq: x.seq + 1 };
    let m0 = publish_request(h, g, s.now, x.seq + 1, x.has);
    assert(host_ok(c, s, h));
    // A fresh lease is on the newest lock.
    assert(g == s.top);
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    assert forall|g2: int| g2 != g && #[trigger] in_flight(s2, g2) implies in_flight(s, g2) by {
        let mb = choose|mb: Msg| #[trigger] s2.msgs.contains(mb) && refreshes(mb) && mb.lock == g2;
        assert(s.msgs.contains(mb));
    }
    assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
        if m != m0 {
            assert(msg_ok(c, s, m));
            if m.kind is Lock && m.lock == s.top + 1 && s.top >= 1 && !m.back && !s.hb[s.top].released {
                assert(s.locks[s.top] == h);
                assert(m.sent - s.st[h].last_ok > c.stale);
                assert(false);
            }
        } else {
            assert(!s.snaps.dom().contains(snap));
        }
    }
    // The new snapshot includes every older one.
    assert forall|y: Snap, m: Msg| #[trigger] s2.snaps.dom().contains(y) && #[trigger] s2.msgs.contains(m)
        && is_pub(m) && before(y, m.snap) implies m.has.contains(y) by {
        if m != m0 {
        } else {
        }
    }
    assert forall|y: Snap, m: Msg| #[trigger] s2.snaps.dom().contains(y) && #[trigger] s2.msgs.contains(m)
        && is_pub(m) && before(m.snap, y) implies s2.snaps[y].contains(m.snap) by {
        if m == m0 {
            assert(y.seq <= x.seq);
            assert(false);
        }
    }
    assert forall|m1: Msg, m2: Msg| #[trigger] s2.msgs.contains(m1) && #[trigger] s2.msgs.contains(m2)
        && is_pub(m1) && is_pub(m2) && before(m1.snap, m2.snap) implies m2.has.contains(m1.snap) by {
        if m2 == m0 && m1 != m0 {
            assert(host_msg_ok(c, s, h, m1));
        } else if m1 == m0 && m2 != m0 {
            assert(msg_ok(c, s, m2));
            assert(host_msg_ok(c, s, h, m2));
            assert(false);
        }
    }
    assert forall|m1: Msg, m2: Msg| #[trigger] s2.msgs.contains(m1) && #[trigger] s2.msgs.contains(m2)
        && is_pub(m1) && is_pub(m2) && m1.snap == m2.snap implies m1 == m2 by {
        if m1 == m0 && m2 != m0 {
            assert(msg_ok(c, s, m2));
            assert(host_msg_ok(c, s, h, m2));
        } else if m2 == m0 && m1 != m0 {
            assert(msg_ok(c, s, m1));
            assert(host_msg_ok(c, s, h, m1));
        }
    }
    assert forall|r: Msg, m: Msg| #[trigger] s2.msgs.contains(r) && #[trigger] s2.msgs.contains(m)
        && r.kind is Release && is_pub(m) && m.lock == r.lock implies before(m.snap, r.snap) by {
        if m == m0 {
            assert(msg_ok(c, s, r));
            assert(false);
        }
    }
    assert forall|l: Msg, m: Msg| #[trigger] s2.msgs.contains(l) && #[trigger] s2.msgs.contains(m)
        && l.kind is Lock && l.lock == s2.top + 1 && is_pub(m) && m.from == l.from implies m.sent <= l.sent by {
        if m == m0 {
            assert(msg_ok(c, s, l));
            assert(false);
        }
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
        if k == h {
            assert forall|y: Snap| #[trigger] s2.snaps.dom().contains(y) && y.lock == g implies y.seq <= x.seq + 1 by {}
        }
    }
    assert forall|k: Host, m: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m)
        implies host_msg_ok(c, s2, k, m) by {
        if m != m0 {
            assert(host_msg_ok(c, s, k, m));
        } else if k != h {
            assert(host_ok(c, s, k));
        }
    }
}

proof fn keeps_release(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), release(c, s, s2, h),
    ensures inv(c, s2),
{
    let x = s.st[h];
    let r0 = release_request(h, x.lock, s.now, x.seq);
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    assert(host_ok(c, s, h));
    no_new_flight(s, s2);
    assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
        if s.msgs.contains(m) {
            assert(msg_ok(c, s, m));
        }
    }
    assert forall|r: Msg, m: Msg| #[trigger] s2.msgs.contains(r) && #[trigger] s2.msgs.contains(m)
        && r.kind is Release && is_pub(m) && m.lock == r.lock implies before(m.snap, r.snap) by {
        if r == r0 && s.msgs.contains(m) {
            assert(host_msg_ok(c, s, h, m));
        }
    }
    assert forall|l: Msg, m: Msg| #[trigger] s2.msgs.contains(l) && #[trigger] s2.msgs.contains(m)
        && l.kind is Lock && l.lock == s2.top + 1 && is_pub(m) && m.from == l.from implies m.sent <= l.sent by {
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
    }
    assert forall|k: Host, m: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m)
        implies host_msg_ok(c, s2, k, m) by {
        if s.msgs.contains(m) {
            assert(host_msg_ok(c, s, k, m));
        }
    }
}

proof fn keeps_retake(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), retake(c, s, s2, h),
    ensures inv(c, s2),
{
    let l0 = lock_request(h, s.top + 1, s.now, true);
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    assert(host_ok(c, s, h));
    no_new_flight(s, s2);
    assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
        if s.msgs.contains(m) {
            assert(msg_ok(c, s, m));
        }
    }
    assert forall|l: Msg, m: Msg| #[trigger] s2.msgs.contains(l) && #[trigger] s2.msgs.contains(m)
        && l.kind is Lock && l.lock == s2.top + 1 && is_pub(m) && m.from == l.from implies m.sent <= l.sent by {
        if l != l0 {
        } else {
            assert(msg_ok(c, s, m));
        }
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
    }
    assert forall|k: Host, m: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m)
        implies host_msg_ok(c, s2, k, m) by {
        if s.msgs.contains(m) {
            assert(host_msg_ok(c, s, k, m));
        }
    }
}


proof fn keeps_apply_beat(c: Consts, s: State, s2: State, m: Msg)
    requires timing_ok(c), inv(c, s), s.msgs.contains(m), m.kind is Beat, apply_beat(c, s, s2, m),
    ensures inv(c, s2),
{
    let h = m.from;
    let g = m.lock;
    let a = request(Kind::Answer, h, g, m.sent);
    assert(msg_ok(c, s, m));
    assert(s2.st == s.st);
    assert forall|g2: int| g2 != g implies #[trigger] s2.hb[g2] == s.hb[g2] by {}
    assert(in_flight(s, g));
    no_new_flight(s, s2);
    assert forall|g2: int| #[trigger] s2.locks.dom().contains(g2) <==> 1 <= g2 <= s2.top by {
        assert(s.locks.dom().contains(g2) <==> 1 <= g2 <= s.top);
    }
    assert forall|g2: int| 1 <= g2 <= s2.top implies #[trigger] s2.hb.dom().contains(g2) by {
        assert(s.hb.dom().contains(g2));
    }
    assert forall|g2: int| 1 <= g2 <= s2.top implies #[trigger] s2.hb[g2].at <= s2.now by {
        assert(s.hb[g2].at <= s.now);
    }
    assert forall|g2: int| 1 <= g2 <= s2.top implies
        #[trigger] s2.hb[g2].settle == 0 || s2.hb[g2].settle <= s2.hb[g2].at + c.max_delay + 1 by {
        assert(s.hb[g2].settle == 0 || s.hb[g2].settle <= s.hb[g2].at + c.max_delay + 1);
        assert(s.hb[g2].at <= s.now);
    }
    assert forall|m2: Msg| #[trigger] s2.msgs.contains(m2) implies msg_ok(c, s2, m2) by {
        if m2 != a {
            assert(msg_ok(c, s, m2));
            // A takeover of lock g cannot be under way: its heartbeat was
            // still in flight.
            if m2.kind is Lock && m2.lock == s.top + 1 && s.top >= 1 && !m2.back && !s.hb[s.top].released {
                assert(stale_since(c, s, m2.sent));
                assert(g != s.top);
            }
        }
    }
    assert forall|m1: Msg, m2: Msg| #[trigger] s2.msgs.contains(m1) && #[trigger] s2.msgs.contains(m2)
        && (m1.kind is Beat || m1.kind is Answer) && (m2.kind is Beat || m2.kind is Answer)
        && m1.from == m2.from && m1.lock == m2.lock implies m1 == m2 by {
        if m1 == a && m2 != a {
            assert(s.msgs.contains(m2));
        } else if m2 == a && m1 != a {
            assert(s.msgs.contains(m1));
        }
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
        if leased(s.st[k].phase) && s.st[k].lock == g {
            assert(s.locks[g] == k);
        }
    }
    assert forall|k: Host, m2: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m2)
        implies host_msg_ok(c, s2, k, m2) by {
        if m2 != a {
            assert(host_msg_ok(c, s, k, m2));
        } else {
            assert(host_msg_ok(c, s, k, m));
        }
    }
}

proof fn keeps_apply_answer(c: Consts, s: State, s2: State, m: Msg)
    requires timing_ok(c), inv(c, s), s.msgs.contains(m), m.kind is Answer, apply_answer(c, s, s2, m),
    ensures inv(c, s2),
{
    let h = m.from;
    let g = m.lock;
    assert(msg_ok(c, s, m));
    assert(host_ok(c, s, h));
    assert(host_msg_ok(c, s, h, m));
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    no_new_flight(s, s2);
    assert forall|m2: Msg| #[trigger] s2.msgs.contains(m2) implies msg_ok(c, s2, m2) by {
        assert(msg_ok(c, s, m2));
        if m2.kind is Lock && m2.lock == s.top + 1 && s.top >= 1 && !m2.back && !s.hb[s.top].released {
            assert(stale_since(c, s, m2.sent));
            if leased(s.st[h].phase) && s.st[h].lock == g && g == s.top {
                assert(m.sent <= s.hb[s.top].at);
            }
        }
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
        if k == h && behind(s, h) && s.st[h].beating {
            // The answer of a heartbeat sent before the takeover cannot
            // bring the lease back.
            assert(s.st[h].lock < s.top);
            assert(s.top >= 1);
            assert(m.sent <= s.hb[g].at);
        }
    }
    assert forall|k: Host, m2: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m2)
        implies host_msg_ok(c, s2, k, m2) by {
        assert(host_msg_ok(c, s, k, m2));
        if k == h && s.st[h].lock == g && s.st[h].beating && leased(s.st[h].phase)
            && (m2.kind is Beat || m2.kind is Answer) && m2.from == h && m2.lock == g {
            assert(s.msgs.contains(m2));
            assert(m2 != m);
            assert(false);
        }
    }
}

proof fn keeps_apply_release(c: Consts, s: State, s2: State, m: Msg)
    requires timing_ok(c), inv(c, s), s.msgs.contains(m), m.kind is Release, apply_release(c, s, s2, m),
    ensures inv(c, s2),
{
    let g = m.lock;
    assert(msg_ok(c, s, m));
    assert forall|g2: int| g2 != g implies #[trigger] s2.hb[g2] == s.hb[g2] by {}
    no_new_flight(s, s2);
    assert forall|m2: Msg| #[trigger] s2.msgs.contains(m2) implies msg_ok(c, s2, m2) by {
        assert(msg_ok(c, s, m2));
        if is_pub(m2) {
            if m2.lock == g {
                // It is older than the release's last snapshot, which landed.
                assert(before(m2.snap, m.snap));
                assert(s.snaps.dom().contains(m.snap));
            } else if g == s.top && m2.lock < s.top && s.locks[s.top] == m2.from && !s.hb[s.top].released
                && m2.sent + c.max_delay < s.hb[s.top].settle {
                // It would have landed before the release was sent.
                assert(false);
            }
        }
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
        if leased(s.st[k].phase) && s.st[k].lock == g {
            assert(s.locks[g] == k);
        }
    }
    assert forall|k: Host, m2: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m2)
        implies host_msg_ok(c, s2, k, m2) by {
        assert(host_msg_ok(c, s, k, m2));
    }
}

proof fn keeps_apply_publish(c: Consts, s: State, s2: State, m: Msg, told: bool)
    requires timing_ok(c), inv(c, s), s.msgs.contains(m), m.kind is Publish, apply_publish(c, s, s2, m, told),
    ensures inv(c, s2),
{
    let h = m.from;
    assert(msg_ok(c, s, m));
    assert(!s.snaps.dom().contains(m.snap));
    assert(s2.st.dom() =~= s.st.dom());
    assert(s2.snaps.dom() =~= s.snaps.dom().insert(m.snap));
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    no_new_flight(s, s2);
    // The new newest is the greater of the two.
    assert(s2.newest == s.newest || s2.newest == m.snap);
    assert forall|x: Snap| #[trigger] s2.snaps.dom().contains(x) implies
        1 <= x.lock <= s2.top && 1 <= x.seq && (x == s2.newest || before(x, s2.newest)) by {
        if x != m.snap {
            assert(s.snaps.dom().contains(x));
        }
    }
    assert forall|x: Snap, y: Snap| #[trigger] s2.snaps.dom().contains(x) && #[trigger] s2.snaps.dom().contains(y)
        && before(x, y) implies s2.snaps[y].contains(x) by {
        if x == m.snap && y != m.snap {
            assert(s.snaps.dom().contains(y));
        } else if y == m.snap && x != m.snap {
            assert(s.snaps.dom().contains(x));
        }
    }
    assert forall|x: Snap, m2: Msg| #[trigger] s2.snaps.dom().contains(x) && #[trigger] s2.msgs.contains(m2)
        && is_pub(m2) && before(x, m2.snap) implies m2.has.contains(x) by {
        assert(s.msgs.contains(m2));
    }
    assert forall|x: Snap, m2: Msg| #[trigger] s2.snaps.dom().contains(x) && #[trigger] s2.msgs.contains(m2)
        && is_pub(m2) && before(m2.snap, x) implies s2.snaps[x].contains(m2.snap) by {
        assert(s.msgs.contains(m2));
    }
    assert forall|m2: Msg| #[trigger] s2.msgs.contains(m2) implies msg_ok(c, s2, m2) by {
        assert(msg_ok(c, s, m2));
        if is_pub(m2) {
            assert(m2.snap != m.snap);
        }
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
        assert(host_msg_ok(c, s, k, m));
        let x = s2.st[k];
        if held(x.phase) {
            assert forall|y: Snap| #[trigger] s2.snaps.dom().contains(y) && y.lock == x.lock implies y.seq <= x.seq by {
                if y != m.snap {
                    assert(s.snaps.dom().contains(y));
                }
            }
        }
        if held(x.phase) && x.pulled && x.lock == s2.top {
            assert forall|y: Snap| #[trigger] s2.snaps.dom().contains(y) implies x.has.contains(y) by {
                if y != m.snap {
                    assert(s.snaps.dom().contains(y));
                }
            }
        }
    }
    assert forall|k: Host, m2: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m2)
        implies host_msg_ok(c, s2, k, m2) by {
        assert(host_msg_ok(c, s, k, m2));
        assert(m2 != m);
        if is_pub(m2) {
            assert(m2.snap != m.snap);
        }
    }
}

proof fn keeps_drop(c: Consts, s: State, s2: State, m: Msg)
    requires timing_ok(c), inv(c, s), drop_msg(c, s, s2, m),
    ensures inv(c, s2),
{
    let h = m.from;
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    assert(msg_ok(c, s, m));
    assert(host_ok(c, s, h));
    no_new_flight(s, s2);
    assert forall|m2: Msg| #[trigger] s2.msgs.contains(m2) implies msg_ok(c, s2, m2) by {
        assert(msg_ok(c, s, m2));
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
    }
    assert forall|k: Host, m2: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m2)
        implies host_msg_ok(c, s2, k, m2) by {
        assert(host_msg_ok(c, s, k, m2));
    }
}


proof fn keeps_apply_lock(c: Consts, s: State, s2: State, m: Msg)
    requires timing_ok(c), inv(c, s), s.msgs.contains(m), m.kind is Lock, apply_lock(c, s, s2, m),
    ensures inv(c, s2),
{
    let h = m.from;
    assert(msg_ok(c, s, m));
    assert(host_ok(c, s, h));
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    no_new_flight(s, s2);
    if !s.locks.dom().contains(m.lock) {
        // The lock is created: it is the next number, and its taker the
        // newest holder. The holder before falls behind.
        let g = m.lock;
        assert(g == s.top + 1);
        assert forall|g2: int| g2 != g implies #[trigger] s2.hb[g2] == s.hb[g2] by {}
        assert forall|g2: int| g2 != g implies #[trigger] s2.locks[g2] == s.locks[g2] by {}
        assert forall|g2: int| #[trigger] s2.locks.dom().contains(g2) <==> 1 <= g2 <= s2.top by {
            assert(s.locks.dom().contains(g2) <==> 1 <= g2 <= s.top);
        }
        assert forall|g2: int| 1 <= g2 <= s2.top implies #[trigger] s2.hb.dom().contains(g2) by {
            if g2 != g { assert(s.hb.dom().contains(g2)); }
        }
        assert forall|g2: int| 1 <= g2 <= s2.top implies #[trigger] s2.hb[g2].at <= s2.now by {
            if g2 != g { assert(s.hb[g2].at <= s.now); }
        }
        assert forall|g2: int| 1 <= g2 <= s2.top implies c.hosts.contains(#[trigger] s2.locks[g2]) by {
            if g2 != g { assert(c.hosts.contains(s.locks[g2])); }
        }
        assert forall|g2: int| 1 <= g2 <= s2.top implies
            #[trigger] s2.hb[g2].settle == 0 || s2.hb[g2].settle <= s2.hb[g2].at + c.max_delay + 1 by {
            if g2 != g { assert(s.hb[g2].settle == 0 || s.hb[g2].settle <= s.hb[g2].at + c.max_delay + 1); }
        }
        // The holder before, if it still holds a lease under its lock, is
        // past the end of it, and nothing can renew it.
        let takeover = s.top >= 1 && !m.back && !s.hb[s.top].released;
        if takeover {
            assert(stale_since(c, s, m.sent));
        }
        assert forall|m2: Msg| #[trigger] s2.msgs.contains(m2) implies msg_ok(c, s2, m2) by {
            assert(msg_ok(c, s, m2));
            if m2.kind is Release && m2.from == h {
                assert(m2.lock <= s.top);
            }
            if is_pub(m2) {
                assert(m2.lock <= s.top);
                if before(m2.snap, s.newest) {
                } else if s.top >= 1 && s.hb[s.top].released {
                    assert(false);
                } else if takeover {
                    // Every snapshot of the stale lock, and every older one
                    // its holder was waiting for, landed long ago.
                    if m2.lock == s.top {
                        assert(in_flight(s, s.top));
                        assert(false);
                    } else {
                        assert(s.hb[s.top].settle == 0 || s.hb[s.top].settle <= s.hb[s.top].at + c.max_delay + 1);
                        assert(false);
                    }
                } else {
                    // Taking back its own lock: the new holder waits for
                    // what it sent before.
                    assert(m.back);
                    assert(s.locks[s.top] == h);
                    assert(m2.from == h);
                    assert(m2.sent <= m.sent);
                }
            }
        }
        assert forall|l: Msg, m2: Msg| #[trigger] s2.msgs.contains(l) && #[trigger] s2.msgs.contains(m2)
            && l.kind is Lock && l.lock == s2.top + 1 && is_pub(m2) && m2.from == l.from implies m2.sent <= l.sent by {
            assert(msg_ok(c, s, l));
        }
        assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
            assert(host_ok(c, s, k));
            if k != h && leased(s.st[k].phase) && s.st[k].lock == s.top {
                assert(s.locks[s.top] == k);
                if !s.hb[s.top].released && takeover {
                    assert(stale_since(c, s, m.sent));
                    assert(m.sent - s.st[k].last_ok > c.stale);
                }
                if m.back {
                    assert(false);
                }
            }
            if k == h {
                let x = s2.st[h];
                if held(x.phase) {
                    assert forall|y: Snap| #[trigger] s2.snaps.dom().contains(y) && y.lock == x.lock implies y.seq <= x.seq by {
                        assert(y.lock <= s.top);
                    }
                }
                if held(x.phase) && x.pulled && x.lock == s2.top {
                    // Only a host taking back its fenced lock keeps its
                    // world, and it held the newest lock.
                    assert(s.st[h].phase is Retaking);
                    assert(s.st[h].lock == s.top);
                    assert forall|y: Snap| #[trigger] s2.snaps.dom().contains(y) implies x.has.contains(y) by {}
                }
            }
        }
        assert forall|k: Host, m2: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m2)
            implies host_msg_ok(c, s2, k, m2) by {
            assert(host_msg_ok(c, s, k, m2));
            assert(msg_ok(c, s, m2));
            if k == h && is_pub(m2) {
                assert(m2.lock <= s.top);
                if s.st[h].phase is Retaking && m.lock == s.st[h].lock + 1 {
                    assert(s.st[h].lock == s.top);
                }
            }
        }
    } else {
        // Refused: the number was taken.
        assert forall|m2: Msg| #[trigger] s2.msgs.contains(m2) implies msg_ok(c, s2, m2) by {
            assert(msg_ok(c, s, m2));
        }
        assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
            assert(host_ok(c, s, k));
        }
        assert forall|k: Host, m2: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m2)
            implies host_msg_ok(c, s2, k, m2) by {
            assert(host_msg_ok(c, s, k, m2));
        }
    }
}


proof fn keeps_say(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), say(c, s, s2, h),
    ensures inv(c, s2),
{
    let g = s.st[h].lock;
    let m0 = request(Kind::Say, h, g, s.now);
    assert(host_ok(c, s, h));
    assert(g == s.top);
    assert(s2.st == s.st);
    assert forall|g2: int| g2 != g && #[trigger] in_flight(s2, g2) implies in_flight(s, g2) by {
        let mb = choose|mb: Msg| #[trigger] s2.msgs.contains(mb) && refreshes(mb) && mb.lock == g2;
        assert(s.msgs.contains(mb));
    }
    assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
        if m != m0 {
            assert(msg_ok(c, s, m));
            if m.kind is Lock && m.lock == s.top + 1 && s.top >= 1 && !m.back && !s.hb[s.top].released {
                assert(s.locks[s.top] == h);
                assert(m.sent - s.st[h].last_ok > c.stale);
                assert(false);
            }
        }
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
    }
    assert forall|k: Host, m: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m)
        implies host_msg_ok(c, s2, k, m) by {
        if m != m0 {
            assert(host_msg_ok(c, s, k, m));
        }
    }
}

proof fn keeps_apply_say(c: Consts, s: State, s2: State, m: Msg)
    requires timing_ok(c), inv(c, s), s.msgs.contains(m), m.kind is Say, apply_say(c, s, s2, m),
    ensures inv(c, s2),
{
    let g = m.lock;
    assert(msg_ok(c, s, m));
    assert(s2.st == s.st);
    assert forall|g2: int| g2 != g implies #[trigger] s2.hb[g2] == s.hb[g2] by {}
    assert(in_flight(s, g));
    no_new_flight(s, s2);
    assert forall|g2: int| #[trigger] s2.locks.dom().contains(g2) <==> 1 <= g2 <= s2.top by {
        assert(s.locks.dom().contains(g2) <==> 1 <= g2 <= s.top);
    }
    assert forall|g2: int| 1 <= g2 <= s2.top implies #[trigger] s2.hb.dom().contains(g2) by {
        assert(s.hb.dom().contains(g2));
    }
    assert forall|g2: int| 1 <= g2 <= s2.top implies #[trigger] s2.hb[g2].at <= s2.now by {
        assert(s.hb[g2].at <= s.now);
    }
    assert forall|g2: int| 1 <= g2 <= s2.top implies
        #[trigger] s2.hb[g2].settle == 0 || s2.hb[g2].settle <= s2.hb[g2].at + c.max_delay + 1 by {
        assert(s.hb[g2].settle == 0 || s.hb[g2].settle <= s.hb[g2].at + c.max_delay + 1);
        assert(s.hb[g2].at <= s.now);
    }
    assert forall|m2: Msg| #[trigger] s2.msgs.contains(m2) implies msg_ok(c, s2, m2) by {
        assert(msg_ok(c, s, m2));
        if m2.kind is Lock && m2.lock == s.top + 1 && s.top >= 1 && !m2.back && !s.hb[s.top].released {
            assert(stale_since(c, s, m2.sent));
            assert(g != s.top);
        }
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
        if leased(s.st[k].phase) && s.st[k].lock == g {
            assert(s.locks[g] == k);
        }
    }
    assert forall|k: Host, m2: Msg| #[trigger] c.hosts.contains(k) && #[trigger] s2.msgs.contains(m2)
        implies host_msg_ok(c, s2, k, m2) by {
        assert(host_msg_ok(c, s, k, m2));
    }
}

proof fn next_keeps(c: Consts, s: State, s2: State, step: Step)
    requires timing_ok(c), inv(c, s), next_by(c, s, s2, step),
    ensures inv(c, s2),
{
    match step {
        Step::Take(h) => keeps_take(c, s, s2, h),
        Step::Pull(h) => keeps_pull(c, s, s2, h),
        Step::Load(h) => keeps_load(c, s, s2, h),
        Step::Beat(h) => keeps_beat(c, s, s2, h),
        Step::Say(h) => keeps_say(c, s, s2, h),
        Step::Publish(h) => keeps_publish(c, s, s2, h),
        Step::Stop(h) => keeps_stop(c, s, s2, h),
        Step::Release(h) => keeps_release(c, s, s2, h),
        Step::SelfFence(h) => keeps_self_fence(c, s, s2, h),
        Step::Retake(h) => keeps_retake(c, s, s2, h),
        Step::Crash(h) => keeps_crash(c, s, s2, h),
        Step::Sleep(h) => keeps_sleep(c, s, s2, h),
        Step::Wake(h) => keeps_wake(c, s, s2, h),
        Step::Disconnect(h) => keeps_disconnect(c, s, s2, h),
        Step::Reconnect(h) => keeps_reconnect(c, s, s2, h),
        Step::Apply(m) => match m.kind {
            Kind::Lock => keeps_apply_lock(c, s, s2, m),
            Kind::Beat => keeps_apply_beat(c, s, s2, m),
            Kind::Release => keeps_apply_release(c, s, s2, m),
            Kind::Publish => keeps_apply_publish(c, s, s2, m, true),
            Kind::Answer => keeps_apply_answer(c, s, s2, m),
            Kind::Say => keeps_apply_say(c, s, s2, m),
        },
        Step::Land(m) => keeps_apply_publish(c, s, s2, m, false),
        Step::Drop(m) => keeps_drop(c, s, s2, m),
        Step::Tick => keeps_tick(c, s, s2),
    }
}

/// The invariant holds in every reachable state: at the start, and after
/// any step from a state where it holds.
pub proof fn theorem_start(c: Consts, s: State)
    requires init(c, s),
    ensures inv(c, s), one_server(c, s), no_lost_saves(s),
{
    init_establishes(c, s);
}

/// Both promises hold after every step.
pub proof fn theorem_step(c: Consts, s: State, s2: State)
    requires timing_ok(c), inv(c, s), next(c, s, s2),
    ensures inv(c, s2), one_server(c, s2), no_lost_saves(s2),
{
    let step = choose|step: Step| next_by(c, s, s2, step);
    next_keeps(c, s, s2, step);
    inv_gives_one_server(c, s2);
    inv_gives_no_lost_saves(c, s2);
    // Control: the checker must reject this.
    #[cfg(feature = "model-control-assert-false")]
    assert(false);
}

/// A published snapshot is never changed: OneDrive creates a manifest
/// only where none is.
pub proof fn snapshots_never_change(c: Consts, s: State, s2: State)
    requires next(c, s, s2),
    ensures forall|x: Snap| #[trigger] s.snaps.dom().contains(x) ==>
        s2.snaps.dom().contains(x) && s2.snaps[x] == s.snaps[x],
{
    let step = choose|step: Step| next_by(c, s, s2, step);
}


// ---------------------------------------------------------------------------
// What a host reads stays true until it acts on it. A host decides on what
// it read a moment ago (`Event::Locks`), not on the store as it is when its
// request leaves; these lemmas show the difference never matters.
// ---------------------------------------------------------------------------

/// Locks are only ever added, and a lock's taker never changes.
pub proof fn locks_only_grow(c: Consts, s: State, s2: State)
    requires inv(c, s), next(c, s, s2),
    ensures
        s2.top >= s.top,
        forall|g: int| 1 <= g <= s.top ==> #[trigger] s2.locks[g] == s.locks[g],
{
    let step = choose|step: Step| next_by(c, s, s2, step);
    if let Step::Apply(m) = step {
        if m.kind is Lock && !s.locks.dom().contains(m.lock) {
            assert(msg_ok(c, s, m));
            assert forall|g: int| 1 <= g <= s.top implies #[trigger] s2.locks[g] == s.locks[g] by {
                assert(s.locks.dom().contains(g));
            }
        }
    }
}

/// A lock that was let go stays let go.
pub proof fn released_stays(c: Consts, s: State, s2: State, g: int)
    requires inv(c, s), next(c, s, s2), 1 <= g <= s.top, s.hb[g].released,
    ensures s2.hb[g].released,
{
    let step = choose|step: Step| next_by(c, s, s2, step);
    if let Step::Apply(m) = step {
        if m.kind is Lock && !s.locks.dom().contains(m.lock) {
            assert(msg_ok(c, s, m));
            assert(s.locks.dom().contains(g));
        }
    }
}

/// A newest lock that went stale stays stale: nothing of its holder's can
/// still land on it.
pub proof fn stale_stays(c: Consts, s: State, s2: State)
    requires
        timing_ok(c), inv(c, s), next(c, s, s2), s.top >= 1,
        s.now - s.hb[s.top].at > c.stale,
    ensures s2.hb[s.top].at == s.hb[s.top].at, s2.now >= s.now,
{
    let step = choose|step: Step| next_by(c, s, s2, step);
    if let Step::Apply(m) = step {
        assert(msg_ok(c, s, m));
        if m.kind is Lock && !s.locks.dom().contains(m.lock) {
            assert(s.locks.dom().contains(s.top));
        }
    }
}

} // verus!
