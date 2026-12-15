//! Proofs B and C: the machine takes only steps the model allows.
//!
//! **B, the code.** Each order that matters to the promises leaves the
//! machine through one function whose `requires` is a rule of the design:
//! `send_take` (rule 1), `send_retake` (rule 2), `renew` (rule 3),
//! `send_start` (rule 5), `send_publish` (rule 6), and also `send_pull`,
//! `send_release` and `send_beat`. Verus checks every call. `handle`
//! itself ensures rule 4: no lease too old to act on outlives a call, and
//! `next_deadline` wakes the machine by the end of the lease.
//!
//! **C, the whole.** The lemmas here show that a machine keeping those
//! rules takes model steps, given what we trust and do not prove:
//!
//! - OneDrive keeps its contract (`model::next`): a created file lands at
//!   most once and within `max_delay`, and a listing shows what landed.
//! - The shell reports honestly (`listed`) and calls `handle` by each
//!   `next_deadline`; a call that comes late is, to the model, a host that
//!   slept and woke.
//! - The clock: the machine's time never runs slow.
//!
//! A host decides on a listing it read a moment ago, not on the store as
//! it is when its request leaves. `take_guard_lasts` shows the difference
//! never matters: what made the lock free stays true until the lock's
//! number is taken, and then the request is refused.
#[allow(unused_imports)]
use crate::machine::*;
#[allow(unused_imports)]
use crate::model;
#[allow(unused_imports)]
use vstd::prelude::*;

verus! {

/// The model's constants for a machine's timing.
pub open spec fn consts(t: Timing, hosts: Set<model::Host>) -> model::Consts {
    model::Consts {
        hosts,
        stale: t.stale_after as int,
        fence: t.fence_spec(),
        max_delay: t.max_delay as int,
    }
}

/// The timing the machine checks (`Timing::valid`) is the timing the
/// model's proofs rest on.
pub proof fn timing_is_model(t: Timing, hosts: Set<model::Host>)
    requires t.valid_spec(),
    ensures model::timing_ok(consts(t, hosts)),
{
}

/// An honest listing: what the shell reports for `ListLocks` is the
/// newest lock of the store `s`, as host `h` sees it. "Live" means the
/// same to both.
pub open spec fn listed(t: Timing, s: model::State, h: model::Host, newest: Option<Newest>) -> bool {
    match newest {
        None => s.top == 0,
        Some(n) => {
            &&& s.top >= 1 && n.lock == s.top
            &&& n.ours == (s.locks[s.top] == h)
            &&& (!n.released && n.age <= t.stale_after)
                == (!s.hb[s.top].released && s.now - s.hb[s.top].at <= t.stale_after)
        }
    }
}

/// Rule 1 is the model's `take`: the lock is free, the number is the
/// next, and a host taking back its own live lock waits.
pub proof fn take_is_model_take(
    t: Timing, hosts: Set<model::Host>, s: model::State, h: model::Host,
    newest: Option<Newest>, lock: u64, back: bool,
)
    requires rule_take(t, newest, lock, back), listed(t, s, h, newest), s.top >= 0,
    ensures
        model::free(consts(t, hosts), s, h),
        lock == s.top + 1,
        model::own_live(consts(t, hosts), s, h) ==> back,
        back ==> s.top > 0 && s.locks[s.top] == h,
{
}

/// What made a lock free to take stays so while its number is not taken,
/// and a live lock of one's own never comes back to life.
pub proof fn take_guard_lasts(c: model::Consts, s: model::State, s2: model::State, h: model::Host)
    requires
        model::timing_ok(c), model::inv(c, s), model::next(c, s, s2), s2.top == s.top,
        model::free(c, s, h),
    ensures
        model::free(c, s2, h),
        model::own_live(c, s2, h) ==> model::own_live(c, s, h),
        s.top > 0 ==> s2.locks[s.top] == s.locks[s.top],
{
    model::locks_only_grow(c, s, s2);
    if s.top > 0 {
        if s.hb[s.top].released {
            model::released_stays(c, s, s2, s.top);
        }
        if s.now - s.hb[s.top].at > c.stale {
            model::stale_stays(c, s, s2);
        }
    }
}

/// Rule 2 is the model's `retake`: nobody took a lock since this host's
/// ran out.
pub proof fn retake_is_model_retake(
    t: Timing, s: model::State, h: model::Host, newest: Option<Newest>, fenced: u64, lock: u64,
)
    requires rule_retake(newest, fenced, lock), listed(t, s, h, newest),
    ensures s.top == fenced, lock == s.top + 1,
{
}

/// A lease the machine finds fresh is fresh in the model, where the host's
/// lease counts from the same send time on the same clock.
pub proof fn fresh_is_model_fresh(m: LockMachine, hosts: Set<model::Host>, s: model::State, h: model::Host)
    requires
        m.fresh_spec(),
        s.now == m.now as int,
        s.st[h].last_ok == m.lease->0.last_ok as int,
    ensures model::fresh(consts(m.settings.timing, hosts), s, h),
{
}

/// The machine waits at least as long as the model before reading the
/// realm or letting go of a lock it took back.
pub proof fn settle_is_model_settle(t: Timing, sent: u64)
    requires t.valid_spec(),
    ensures add_spec(sent as int, t.max_delay + 1) >= sent + t.max_delay + 1
        || add_spec(sent as int, t.max_delay + 1) == u64::MAX,
{
}

} // verus!
