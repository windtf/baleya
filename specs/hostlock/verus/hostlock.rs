//! The host lock in Verus: the model of specs/hostlock/HostLock.tla, with a
//! proof that at most one server ever serves, for every number of hosts,
//! locks and requests, and every timing that meets `timing_ok`.
//!
//! TLC checks the TLA+ model for two hosts and three locks; this proves the
//! same rule for all sizes. It follows HostLock.tla action by action, with
//! both fixes on (SelfFencing, SettleOwn), and leaves out snapshots, which
//! "one server" does not depend on.
//!
//! Check it with `verus specs/hostlock/verus/hostlock.rs`.
use vstd::prelude::*;

verus! {

pub type Host = int;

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
    pub gen: int,
    pub last_ok: int,
    pub awake: bool,
    pub online: bool,
    pub beating: bool,
    pub take_back: bool,
    pub load_at: int,
}

pub enum Kind {
    Lock,
    Beat,
    Release,
}

/// A request on its way to OneDrive.
pub struct Msg {
    pub kind: Kind,
    pub from: Host,
    pub gen: int,
    pub sent: int,
}

/// A lock's heartbeat: when it last changed, and whether it was let go.
pub struct Heart {
    pub at: int,
    pub released: bool,
}

pub struct Consts {
    pub hosts: Set<Host>,
    pub stale: int,
    pub fence: int,
    pub max_delay: int,
}

/// The timing the design rests on: a lease expires `max_delay` before the
/// lock goes stale (`Timing::expires_after`), and a request lands well
/// within a lease.
pub open spec fn timing_ok(c: Consts) -> bool {
    &&& 0 < c.max_delay
    &&& c.max_delay <= c.fence
    &&& c.fence + c.max_delay <= c.stale
}

/// `top` is the newest lock's number (HostLock.tla's `Highest`); locks
/// 1..top are all taken (LocksOnce), so it is kept as a number.
pub struct State {
    pub now: int,
    pub top: int,
    pub locks: Map<int, Host>,
    pub hb: Map<int, Heart>,
    pub msgs: Set<Msg>,
    pub st: Map<Host, HostSt>,
}

pub open spec fn leased(p: Phase) -> bool {
    p is Loading || p is Running || p is Flushing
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

pub open spec fn free(c: Consts, s: State, h: Host) -> bool {
    s.top == 0 || s.hb[s.top].released || s.now - s.hb[s.top].at > c.stale || s.locks[s.top] == h
}

pub open spec fn own_live(c: Consts, s: State, h: Host) -> bool {
    s.top > 0 && s.locks[s.top] == h && !s.hb[s.top].released && s.now - s.hb[s.top].at <= c.stale
}

pub open spec fn request(kind: Kind, h: Host, g: int, now: int) -> Msg {
    Msg { kind, from: h, gen: g, sent: now }
}

pub open spec fn init(c: Consts, s: State) -> bool {
    &&& s.now == 0
    &&& s.top == 0
    &&& s.locks == Map::<int, Host>::empty()
    &&& s.hb == Map::<int, Heart>::empty()
    &&& s.msgs == Set::<Msg>::empty()
    &&& s.st.dom() == c.hosts
    &&& forall|h: Host| c.hosts.contains(h) ==> #[trigger] s.st[h] == HostSt {
        phase: Phase::Idle, gen: 0, last_ok: 0, awake: true, online: true,
        beating: false, take_back: false, load_at: 0,
    }
}

pub enum Step {
    Take(Host),
    Load(Host),
    Beat(Host),
    Stop(Host),
    Release(Host),
    SelfFence(Host),
    Retake(Host),
    Crash(Host),
    Sleep(Host),
    Wake(Host),
    Disconnect(Host),
    Reconnect(Host),
    Apply(Msg),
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

pub open spec fn take(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& s.st[h].phase is Idle && ready(s, h) && free(c, s, h)
    &&& s2 == State {
        msgs: s.msgs.insert(request(Kind::Lock, h, s.top + 1, s.now)),
        st: s.st.insert(h, HostSt { phase: Phase::Taking, take_back: own_live(c, s, h), ..s.st[h] }),
        ..s
    }
}

pub open spec fn load(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& s.st[h].phase is Loading && ready(s, h) && fresh(c, s, h) && s.now >= s.st[h].load_at
    &&& s2 == with_host(s, h, HostSt { phase: Phase::Running, ..s.st[h] })
}

pub open spec fn beat(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& leased(s.st[h].phase) && ready(s, h) && !s.st[h].beating
    &&& if newer(s, s.st[h].gen) {
        s2 == with_host(s, h, lost(s, h))
    } else {
        s2 == State {
            msgs: s.msgs.insert(request(Kind::Beat, h, s.st[h].gen, s.now)),
            st: s.st.insert(h, HostSt { beating: true, ..s.st[h] }),
            ..s
        }
    }
}

pub open spec fn stop(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& serving(s, h)
    &&& s2 == with_host(s, h, HostSt { phase: Phase::Flushing, ..s.st[h] })
}

pub open spec fn release(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& s.st[h].phase is Flushing && ready(s, h) && fresh(c, s, h) && !s.st[h].beating
    &&& s2 == State {
        msgs: if newer(s, s.st[h].gen) { s.msgs } else {
            s.msgs.insert(request(Kind::Release, h, s.st[h].gen, s.now))
        },
        st: s.st.insert(h, HostSt { phase: Phase::Idle, ..s.st[h] }),
        ..s
    }
}

pub open spec fn self_fence(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& leased(s.st[h].phase) && s.st[h].awake && s.now - s.st[h].last_ok >= c.fence
    &&& s2 == with_host(s, h, HostSt { phase: Phase::Fenced, ..s.st[h] })
}

pub open spec fn retake(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& s.st[h].phase is Fenced && ready(s, h)
    &&& if s.top == s.st[h].gen {
        s2 == State {
            msgs: s.msgs.insert(request(Kind::Lock, h, s.top + 1, s.now)),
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
pub open spec fn wake(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& !s.st[h].awake
    &&& s2 == with_host(s, h, HostSt {
        awake: true,
        phase: if leased(s.st[h].phase) && s.now - s.st[h].last_ok >= c.fence {
            Phase::Fenced
        } else {
            s.st[h].phase
        },
        ..s.st[h]
    })
}

pub open spec fn disconnect(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& s.st[h].online
    &&& s2 == with_host(s, h, HostSt { online: false, ..s.st[h] })
}

pub open spec fn reconnect(c: Consts, s: State, s2: State, h: Host) -> bool {
    &&& !s.st[h].online
    &&& s2 == with_host(s, h, HostSt { online: true, ..s.st[h] })
}

/// OneDrive applies a lock request: it creates the lock if the number is
/// free. The answer reaches the host at once.
pub open spec fn apply_lock(c: Consts, s: State, s2: State, m: Msg) -> bool {
    let rest = s.msgs.remove(m);
    let h = m.from;
    if !s.locks.dom().contains(m.gen) {
        s2 == State {
            top: m.gen,
            locks: s.locks.insert(m.gen, h),
            hb: s.hb.insert(m.gen, Heart { at: s.now, released: false }),
            msgs: rest,
            st: if s.st[h].phase is Taking {
                s.st.insert(h, HostSt {
                    phase: Phase::Loading, gen: m.gen, last_ok: m.sent,
                    load_at: if s.st[h].take_back { m.sent + c.max_delay + 1 } else { 0 },
                    ..s.st[h]
                })
            } else if s.st[h].phase is Retaking {
                s.st.insert(h, HostSt { phase: Phase::Flushing, gen: m.gen, last_ok: m.sent, ..s.st[h] })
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

pub open spec fn apply_beat(c: Consts, s: State, s2: State, m: Msg) -> bool {
    let h = m.from;
    s2 == State {
        hb: s.hb.insert(m.gen, Heart { at: s.now, ..s.hb[m.gen] }),
        msgs: s.msgs.remove(m),
        st: if s.st[h].gen == m.gen && s.st[h].beating {
            s.st.insert(h, HostSt { beating: false, last_ok: m.sent, ..s.st[h] })
        } else {
            s.st
        },
        ..s
    }
}

pub open spec fn apply_release(c: Consts, s: State, s2: State, m: Msg) -> bool {
    s2 == State {
        hb: s.hb.insert(m.gen, Heart { released: true, ..s.hb[m.gen] }),
        msgs: s.msgs.remove(m),
        ..s
    }
}

pub open spec fn apply(c: Consts, s: State, s2: State, m: Msg) -> bool {
    &&& s.msgs.contains(m)
    &&& match m.kind {
        Kind::Lock => apply_lock(c, s, s2, m),
        Kind::Beat => apply_beat(c, s, s2, m),
        Kind::Release => apply_release(c, s, s2, m),
    }
}

/// A request is lost: it never reaches OneDrive. The host gives up on it.
pub open spec fn drop_msg(c: Consts, s: State, s2: State, m: Msg) -> bool {
    let h = m.from;
    &&& s.msgs.contains(m)
    &&& s2 == State {
        msgs: s.msgs.remove(m),
        st: if m.kind is Beat && s.st[h].gen == m.gen {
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
pub open spec fn tick(c: Consts, s: State, s2: State) -> bool {
    &&& forall|m: Msg| #[trigger] s.msgs.contains(m) ==> s.now + 1 - m.sent <= c.max_delay
    &&& forall|h: Host| c.hosts.contains(h) ==>
        !(#[trigger] s.st[h].awake && leased(s.st[h].phase) && s.now + 1 - s.st[h].last_ok > c.fence)
    &&& s2 == State { now: s.now + 1, ..s }
}

pub open spec fn host_step(c: Consts, s: State, s2: State, h: Host, step: Step) -> bool {
    c.hosts.contains(h) && match step {
        Step::Take(_) => take(c, s, s2, h),
        Step::Load(_) => load(c, s, s2, h),
        Step::Beat(_) => beat(c, s, s2, h),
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
        Step::Take(h) | Step::Load(h) | Step::Beat(h) | Step::Stop(h) | Step::Release(h)
        | Step::SelfFence(h) | Step::Retake(h) | Step::Crash(h) | Step::Sleep(h) | Step::Wake(h)
        | Step::Disconnect(h) | Step::Reconnect(h) => host_step(c, s, s2, h, step),
        Step::Apply(m) => apply(c, s, s2, m),
        Step::Drop(m) => drop_msg(c, s, s2, m),
        Step::Tick => tick(c, s, s2),
    }
}

pub open spec fn next(c: Consts, s: State, s2: State) -> bool {
    exists|step: Step| next_by(c, s, s2, step)
}

/// The promise: at most one server serves players at a time.
pub open spec fn one_server(c: Consts, s: State) -> bool {
    forall|h1: Host, h2: Host|
        c.hosts.contains(h1) && c.hosts.contains(h2) && #[trigger] serving(s, h1) && #[trigger] serving(s, h2)
            ==> h1 == h2
}

// ---------------------------------------------------------------------------
// The proof: an invariant that holds at the start, is kept by every step,
// and gives one_server.
// ---------------------------------------------------------------------------

/// A host whose lock is newest-but-one or older.
pub open spec fn behind(s: State, h: Host) -> bool {
    leased(s.st[h].phase) && s.st[h].gen < s.top
}

pub open spec fn beat_in_flight(s: State, g: int) -> bool {
    exists|m: Msg| #[trigger] s.msgs.contains(m) && m.kind is Beat && m.gen == g
}

pub open spec fn inv_store(c: Consts, s: State) -> bool {
    &&& s.top >= 0
    &&& forall|g: int| #[trigger] s.locks.dom().contains(g) <==> 1 <= g <= s.top
    &&& forall|g: int| 1 <= g <= s.top ==> #[trigger] s.hb.dom().contains(g)
    &&& forall|g: int| 1 <= g <= s.top ==> #[trigger] s.hb[g].at <= s.now
    &&& forall|g: int| 1 <= g <= s.top ==> c.hosts.contains(#[trigger] s.locks[g])
    &&& s.st.dom() == c.hosts
}

pub open spec fn msg_ok(c: Consts, s: State, m: Msg) -> bool {
    &&& c.hosts.contains(m.from)
    &&& m.sent <= s.now
    &&& s.now - m.sent <= c.max_delay
    &&& match m.kind {
        Kind::Lock => 1 <= m.gen <= s.top + 1,
        _ => 1 <= m.gen <= s.top && s.locks[m.gen] == m.from,
    }
    // A heartbeat was sent within a lease of the lock's last landing.
    &&& m.kind is Beat ==> m.sent - s.hb[m.gen].at <= c.fence
    // A lock request for the next number from a host that is not the
    // holder was sent once the holder's lock had gone stale, or was let go;
    // nothing of the holder's can refresh it since.
    &&& (m.kind is Lock && m.gen == s.top + 1 && s.top >= 1 && s.locks[s.top] != m.from
         && !s.hb[s.top].released) ==> stale_since(c, s, m.sent)
    // A host waiting for its own lock holds no lease under it.
    &&& (m.kind is Lock && m.gen == s.top + 1) ==> !leased(s.st[m.from].phase)
    // A host that let go holds no lease under that lock.
    &&& m.kind is Release ==> !(leased(s.st[m.from].phase) && s.st[m.from].gen == m.gen)
}

/// The newest lock was stale at `t`, and nothing of its holder's can
/// refresh it since.
pub open spec fn stale_since(c: Consts, s: State, t: int) -> bool {
    &&& t - s.hb[s.top].at > c.stale
    &&& !beat_in_flight(s, s.top)
    &&& forall|h: Host| c.hosts.contains(h) && leased(#[trigger] s.st[h].phase) && s.st[h].gen == s.top
        ==> t - s.st[h].last_ok > c.stale
}

pub open spec fn inv_msgs(c: Consts, s: State) -> bool {
    forall|m: Msg| #[trigger] s.msgs.contains(m) ==> msg_ok(c, s, m)
}

pub open spec fn host_ok(c: Consts, s: State, h: Host) -> bool {
    let x = s.st[h];
    &&& (leased(x.phase) || x.phase is Fenced || x.phase is Retaking) ==>
        1 <= x.gen <= s.top && s.locks[x.gen] == h
    &&& leased(x.phase) ==> x.last_ok <= s.hb[x.gen].at
    &&& (leased(x.phase) && x.awake) ==> s.now - x.last_ok <= c.fence
    // A host behind a newer lock can no longer serve: its lease ran out,
    // and no heartbeat of its own can renew it.
    &&& behind(s, h) ==> s.now - x.last_ok > c.fence
    &&& behind(s, h) ==> !beat_in_flight(s, x.gen)
    // A lock that was let go is held by nobody.
    &&& leased(x.phase) ==> !s.hb[x.gen].released
}

pub open spec fn inv_hosts(c: Consts, s: State) -> bool {
    forall|h: Host| #[trigger] c.hosts.contains(h) ==> host_ok(c, s, h)
}

pub open spec fn inv(c: Consts, s: State) -> bool {
    &&& inv_store(c, s)
    &&& inv_msgs(c, s)
    &&& inv_hosts(c, s)
}

proof fn init_establishes(c: Consts, s: State)
    requires init(c, s),
    ensures inv(c, s),
{
}

proof fn inv_gives_one_server(c: Consts, s: State)
    requires timing_ok(c), inv(c, s),
    ensures one_server(c, s),
{
    assert forall|h1: Host, h2: Host|
        c.hosts.contains(h1) && c.hosts.contains(h2) && #[trigger] serving(s, h1) && #[trigger] serving(s, h2)
        implies h1 == h2 by {
        assert(s.st[h1].gen == s.top);
        assert(s.st[h2].gen == s.top);
    }
}

/// A step that sends no heartbeat leaves none in flight that was not before.
proof fn no_new_beats(s: State, s2: State)
    requires forall|m: Msg| #[trigger] s2.msgs.contains(m) && m.kind is Beat ==> s.msgs.contains(m),
    ensures forall|g: int| #[trigger] beat_in_flight(s2, g) ==> beat_in_flight(s, g),
{
    assert forall|g: int| #[trigger] beat_in_flight(s2, g) implies beat_in_flight(s, g) by {
        let mb = choose|mb: Msg| #[trigger] s2.msgs.contains(mb) && mb.kind is Beat && mb.gen == g;
        assert(s.msgs.contains(mb));
    }
}

/// The newest lock is free to take over at `s.now`, by its staleness: the
/// whole proof turns on this. Every heartbeat its holder sent has landed
/// (`max_delay`), and the holder's lease ran out (`fence`) before then.
proof fn stale_gives_stale_since(c: Consts, s: State)
    requires
        timing_ok(c), inv(c, s), s.top >= 1,
        s.now - s.hb[s.top].at > c.stale,
    ensures stale_since(c, s, s.now),
{
    if beat_in_flight(s, s.top) {
        let mb = choose|mb: Msg| #[trigger] s.msgs.contains(mb) && mb.kind is Beat && mb.gen == s.top;
        assert(msg_ok(c, s, mb));
    }
    assert forall|k: Host| c.hosts.contains(k) && leased(#[trigger] s.st[k].phase) && s.st[k].gen == s.top
        implies s.now - s.st[k].last_ok > c.stale by {
        assert(host_ok(c, s, k));
    }
}

proof fn keeps_take(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), take(c, s, s2, h),
    ensures inv(c, s2),
{
    let m0 = request(Kind::Lock, h, s.top + 1, s.now);
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    no_new_beats(s, s2);
    if s.top >= 1 && s.locks[s.top] != h && !s.hb[s.top].released {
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
}

proof fn keeps_load(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), load(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
}

proof fn keeps_beat(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), beat(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    assert(host_ok(c, s, h));
    if newer(s, s.st[h].gen) {
        assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
            assert(msg_ok(c, s, m));
        }
        assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
            assert(host_ok(c, s, k));
        }
    } else {
        let g = s.st[h].gen;
        let m0 = request(Kind::Beat, h, g, s.now);
        assert(g == s.top);
        // Only lock `g`'s heartbeats can be new.
        assert forall|g2: int| g2 != g && #[trigger] beat_in_flight(s2, g2) implies beat_in_flight(s, g2) by {
            let mb = choose|mb: Msg| #[trigger] s2.msgs.contains(mb) && mb.kind is Beat && mb.gen == g2;
            assert(s.msgs.contains(mb));
        }
        assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
            if m != m0 {
                assert(msg_ok(c, s, m));
                // No takeover can be under way: h holds the newest lock,
                // awake and within its lease.
                if m.kind is Lock && m.gen == s.top + 1 && s.top >= 1 && s.locks[s.top] != m.from
                    && !s.hb[s.top].released {
                    assert(s.locks[s.top] == h);
                    assert(m.sent - s.st[h].last_ok > c.stale);
                    assert(false);
                }
            }
        }
        assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
            assert(host_ok(c, s, k));
        }
    }
}

proof fn keeps_stop(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), stop(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
}

proof fn keeps_release(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), release(c, s, s2, h),
    ensures inv(c, s2),{
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    assert(host_ok(c, s, h));
    no_new_beats(s, s2);
    assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
        if s.msgs.contains(m) {
            assert(msg_ok(c, s, m));
        }
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
    }
}

proof fn keeps_self_fence(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), self_fence(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
}

proof fn keeps_retake(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), retake(c, s, s2, h),
    ensures inv(c, s2),{
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    assert(host_ok(c, s, h));
    no_new_beats(s, s2);
    assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
        if s.msgs.contains(m) {
            assert(msg_ok(c, s, m));
        }
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
    }
}

proof fn keeps_crash(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), crash(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
}

proof fn keeps_sleep(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), sleep(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| c.hosts.contains(k) implies
        (#[trigger] s2.st[k]).phase == s.st[k].phase && s2.st[k].gen == s.st[k].gen
        && s2.st[k].last_ok == s.st[k].last_ok by {}
}

proof fn keeps_wake(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), wake(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
}

proof fn keeps_disconnect(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), disconnect(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    assert forall|k: Host| c.hosts.contains(k) implies
        (#[trigger] s2.st[k]).phase == s.st[k].phase && s2.st[k].gen == s.st[k].gen
        && s2.st[k].last_ok == s.st[k].last_ok by {}
}

proof fn keeps_reconnect(c: Consts, s: State, s2: State, h: Host)
    requires timing_ok(c), inv(c, s), c.hosts.contains(h), reconnect(c, s, s2, h),
    ensures inv(c, s2),
{
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    assert forall|k: Host| c.hosts.contains(k) implies
        (#[trigger] s2.st[k]).phase == s.st[k].phase && s2.st[k].gen == s.st[k].gen
        && s2.st[k].last_ok == s.st[k].last_ok by {}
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
    no_new_beats(s, s2);
    if !s.locks.dom().contains(m.gen) {
        // The lock is created: it is the next number, and its taker the
        // newest holder. The holder before falls behind.
        let g = m.gen;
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
        assert forall|m2: Msg| #[trigger] s2.msgs.contains(m2) implies msg_ok(c, s2, m2) by {
            assert(msg_ok(c, s, m2));
            if m2.kind is Release && m2.from == h {
                assert(m2.gen <= s.top);
            }
        }
        // The holder before, if it still holds a lease under its lock, is
        // past the end of it, and nothing can renew it.
        if s.top >= 1 && s.locks[s.top] != h && !s.hb[s.top].released {
            assert(stale_since(c, s, m.sent));
        }
        assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
            assert(host_ok(c, s, k));
            if k != h && leased(s.st[k].phase) && s.st[k].gen == s.top {
                assert(s.locks[s.top] == k);
                if !s.hb[s.top].released {
                    assert(stale_since(c, s, m.sent));
                    assert(m.sent - s.st[k].last_ok > c.stale);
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
    }
}

proof fn keeps_apply_beat(c: Consts, s: State, s2: State, m: Msg)
    requires timing_ok(c), inv(c, s), s.msgs.contains(m), m.kind is Beat, apply_beat(c, s, s2, m),
    ensures inv(c, s2),
{
    let h = m.from;
    let g = m.gen;
    assert(msg_ok(c, s, m));
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    assert forall|g2: int| g2 != g implies #[trigger] s2.hb[g2] == s.hb[g2] by {}
    assert(beat_in_flight(s, g));
    no_new_beats(s, s2);
    assert forall|g2: int| #[trigger] s2.locks.dom().contains(g2) <==> 1 <= g2 <= s2.top by {
        assert(s.locks.dom().contains(g2) <==> 1 <= g2 <= s.top);
    }
    assert forall|g2: int| 1 <= g2 <= s2.top implies #[trigger] s2.hb.dom().contains(g2) by {
        assert(s.hb.dom().contains(g2));
    }
    assert forall|g2: int| 1 <= g2 <= s2.top implies #[trigger] s2.hb[g2].at <= s2.now by {
        assert(s.hb[g2].at <= s.now);
    }
    assert forall|m2: Msg| #[trigger] s2.msgs.contains(m2) implies msg_ok(c, s2, m2) by {
        assert(msg_ok(c, s, m2));
        // A takeover of lock g cannot be under way: its heartbeat was
        // still in flight.
        if m2.kind is Lock && m2.gen == s.top + 1 && s.top >= 1 && s.locks[s.top] != m2.from
            && !s.hb[s.top].released {
            assert(stale_since(c, s, m2.sent));
            assert(g != s.top);
        }
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
        if k != h && leased(s.st[k].phase) && s.st[k].gen == g {
            assert(s.locks[g] == k);
        }
    }
}

proof fn keeps_apply_release(c: Consts, s: State, s2: State, m: Msg)
    requires timing_ok(c), inv(c, s), s.msgs.contains(m), m.kind is Release, apply_release(c, s, s2, m),
    ensures inv(c, s2),
{
}

proof fn keeps_drop(c: Consts, s: State, s2: State, m: Msg)
    requires timing_ok(c), inv(c, s), drop_msg(c, s, s2, m),
    ensures inv(c, s2),{
    let h = m.from;
    assert(s2.st.dom() =~= s.st.dom());
    assert forall|k: Host| k != h implies #[trigger] s2.st[k] == s.st[k] by {}
    assert(msg_ok(c, s, m));
    assert(host_ok(c, s, h));
    no_new_beats(s, s2);
    assert forall|m: Msg| #[trigger] s2.msgs.contains(m) implies msg_ok(c, s2, m) by {
        if s.msgs.contains(m) {
            assert(msg_ok(c, s, m));
        }
    }
    assert forall|k: Host| #[trigger] c.hosts.contains(k) implies host_ok(c, s2, k) by {
        assert(host_ok(c, s, k));
    }
}

proof fn keeps_tick(c: Consts, s: State, s2: State)
    requires timing_ok(c), inv(c, s), tick(c, s, s2),
    ensures inv(c, s2),
{
}

proof fn next_keeps(c: Consts, s: State, s2: State, step: Step)
    requires timing_ok(c), inv(c, s), next_by(c, s, s2, step),
    ensures inv(c, s2),
{
    match step {
        Step::Take(h) => keeps_take(c, s, s2, h),
        Step::Load(h) => keeps_load(c, s, s2, h),
        Step::Beat(h) => keeps_beat(c, s, s2, h),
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
        },
        Step::Drop(m) => keeps_drop(c, s, s2, m),
        Step::Tick => keeps_tick(c, s, s2),
    }
}

proof fn theorem_one_server(c: Consts, s: State, s2: State)
    requires timing_ok(c), inv(c, s), next(c, s, s2),
    ensures inv(c, s2), one_server(c, s2),
{
    let step = choose|step: Step| next_by(c, s, s2, step);
    next_keeps(c, s, s2, step);
    inv_gives_one_server(c, s2);
}

} // verus!

fn main() {}
