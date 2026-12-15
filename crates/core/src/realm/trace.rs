//! What the host lock does, step by step, so a run can be checked against
//! the model in `specs/hostlock` (trace validation).
//!
//! Each step names the action of `HostLock.tla` it stands for. The code
//! records a step where it does what the action does; tests record the
//! steps that happen to the code from outside, such as a crash or a cut
//! connection. Steps are kept only while a test is [`Recording`]; otherwise
//! recording one costs a look at an empty slot.
//!
//! The model checker then replays the steps in `TraceHostLock.tla`. If the
//! model cannot take them in that order, at those times, the code does
//! something the model does not allow, or the model is out of date.

use crate::ids::{Generation, ManifestId};
use baleya_lock::SnapId;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// One step: what happened, to whom, and when.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// Since recording started.
    pub at: Duration,
    pub action: &'static str,
    /// The computer's machine id.
    pub host: String,
    /// The lock the step is about, if any.
    pub generation: Generation,
    /// A snapshot the step names: the one published, or the one read.
    pub snapshot: Option<ManifestId>,
    /// The snapshot a published one is built on.
    pub parent: Option<ManifestId>,
    /// For a step of the store (see [`Step::store`]): when the request it
    /// is about was sent. Zero otherwise.
    pub sent: Duration,
}

impl Step {
    /// A step only a simulated store can record: a request of this `kind`,
    /// `sent` at that time, reached the store (`landed`), or never will.
    pub fn store(
        at: u64,
        host: &str,
        kind: Request,
        landed: bool,
        generation: u64,
        sent: u64,
    ) -> Step {
        use Request as R;
        let action = match (kind, landed) {
            (R::Lock, true) => "LandLock",
            (R::Beat, true) => "LandBeat",
            (R::Snap, true) => "LandSnap",
            (R::Release, true) => "LandRelease",
            (R::Lock, false) => "LoseLock",
            (R::Beat, false) => "LoseBeat",
            (R::Snap, false) => "LoseSnap",
            (R::Release, false) => "LoseRelease",
        };
        Step {
            at: Duration::from_millis(at),
            action,
            host: host.to_string(),
            generation: Generation::from(generation),
            snapshot: None,
            parent: None,
            sent: Duration::from_millis(sent),
        }
    }

    fn of_store(&self) -> bool {
        self.action.starts_with("Land") || self.action.starts_with("Lose")
    }
}

/// A request to the store, as `HostLock.tla` names its kinds.
#[derive(Clone, Copy, Debug)]
pub enum Request {
    Lock,
    Beat,
    Snap,
    Release,
}

struct Steps {
    started: Instant,
    steps: Vec<Step>,
}

static STEPS: Mutex<Option<Steps>> = Mutex::new(None);
/// One recording at a time: steps carry no test's name.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn steps() -> MutexGuard<'static, Option<Steps>> {
    STEPS.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a step says beyond its action and host.
#[derive(Clone, Copy, Default)]
pub(crate) struct About {
    pub generation: Generation,
    pub snapshot: Option<ManifestId>,
    pub parent: Option<ManifestId>,
}

/// Records the steps a lock machine logged; `at` turns its clock into an
/// instant.
pub(crate) fn machine_steps(
    log: Vec<baleya_lock::Logged>,
    host: &str,
    at: impl Fn(u64) -> Instant,
) {
    for step in log {
        let about = About {
            generation: Generation::from(step.lock),
            snapshot: step.snap.map(manifest_id),
            parent: step.parent.map(manifest_id),
        };
        step_at(at(step.at), action_name(step.action), host, about);
    }
}

pub(crate) fn snap_id(id: ManifestId) -> SnapId {
    SnapId {
        lock: id.generation.number(),
        seq: id.seq,
    }
}

pub(crate) fn manifest_id(id: SnapId) -> ManifestId {
    ManifestId {
        generation: Generation::from(id.lock),
        seq: id.seq,
    }
}

/// The name of a machine step, as `TraceHostLock.tla` knows it.
fn action_name(action: baleya_lock::Action) -> &'static str {
    use baleya_lock::Action as A;
    match action {
        A::Take => "Take",
        A::Retake => "Retake",
        A::RetakeHeld => "RetakeHeld",
        A::Took => "Took",
        A::Refused => "Refused",
        A::LockDropped => "LockDropped",
        A::GaveUp => "GaveUp",
        A::Load => "Load",
        A::Beat => "Beat",
        A::BeatOk => "BeatOk",
        A::BeatDropped => "BeatDropped",
        A::Said => "Said",
        A::Lost => "Lost",
        A::Publish => "Publish",
        A::Published => "Published",
        A::PublishTaken => "PublishTaken",
        A::PublishDropped => "PublishDropped",
        A::Stop => "Stop",
        A::Release => "Release",
        A::ReleaseLost => "ReleaseLost",
        A::Released => "Released",
        A::SelfFence => "SelfFence",
    }
}

/// Records a step that happens now.
pub(crate) fn step(action: &'static str, host: &str, about: About) {
    step_at(Instant::now(), action, host, about);
}

/// Records a step that happened at `at`: a request counts from when it
/// was sent, even if its answer decides which step it was.
pub(crate) fn step_at(at: Instant, action: &'static str, host: &str, about: About) {
    if let Some(recording) = steps().as_mut() {
        recording.steps.push(Step {
            at: at.saturating_duration_since(recording.started),
            action,
            host: host.to_string(),
            generation: about.generation,
            snapshot: about.snapshot,
            parent: about.parent,
            sent: Duration::ZERO,
        });
    }
}

/// Records a step that happens to a computer from outside.
pub fn outside(action: Outside, host: &str) {
    step(action.name(), host, About::default());
}

/// What can happen to a computer from outside.
#[derive(Clone, Copy, Debug)]
pub enum Outside {
    Crash,
    Disconnect,
    Reconnect,
    Sleep,
    Wake,
}

impl Outside {
    /// Its action in `HostLock.tla`.
    pub fn name(self) -> &'static str {
        match self {
            Outside::Crash => "Crash",
            Outside::Disconnect => "Disconnect",
            Outside::Reconnect => "Reconnect",
            Outside::Sleep => "Sleep",
            Outside::Wake => "Wake",
        }
    }

    /// The step, at `at` milliseconds into the run.
    pub fn at(self, host: &str, at: u64) -> Step {
        Step {
            at: Duration::from_millis(at),
            action: self.name(),
            host: host.to_string(),
            generation: Generation::NONE,
            snapshot: None,
            parent: None,
            sent: Duration::ZERO,
        }
    }
}

/// The steps a lock machine logged, at its clock's times: for a test that
/// runs machines on a clock of its own.
pub fn logged_steps(log: Vec<baleya_lock::Logged>, host: &str) -> Vec<Step> {
    log.into_iter()
        .map(|step| Step {
            at: Duration::from_millis(step.at),
            action: action_name(step.action),
            host: host.to_string(),
            generation: Generation::from(step.lock),
            snapshot: step.snap.map(manifest_id),
            parent: step.parent.map(manifest_id),
            sent: Duration::ZERO,
        })
        .collect()
}

/// Keeps the steps of this process while it lives. Only one lives at a
/// time; a second waits for the first to end.
pub struct Recording {
    _one: MutexGuard<'static, ()>,
}

impl Recording {
    pub fn start() -> Self {
        let one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        *steps() = Some(Steps {
            started: Instant::now(),
            steps: Vec::new(),
        });
        Self { _one: one }
    }

    /// The steps so far, in the order they happened.
    pub fn steps(&self) -> Vec<Step> {
        let mut steps = steps()
            .as_ref()
            .map(|s| s.steps.clone())
            .unwrap_or_default();
        // Stable: steps recorded at the same moment keep their order.
        steps.sort_by_key(|s| s.at);
        steps
    }

    /// The steps as a TLA+ module named `module`, for `TraceHostLock.tla`:
    /// the hosts, the steps, and the timing in milliseconds.
    pub fn to_tla(&self, module: &str, timing: super::hostlock::Timing) -> String {
        to_tla(&self.steps(), module, timing)
    }
}

/// Steps, in order, as a TLA+ module named `module` for
/// `TraceHostLock.tla`: the hosts, the steps, and the timing in
/// milliseconds.
pub fn to_tla(steps: &[Step], module: &str, timing: super::hostlock::Timing) -> String {
    {
        let mut hosts: Vec<&str> = steps.iter().map(|s| s.host.as_str()).collect();
        hosts.sort();
        hosts.dedup();
        let id = |id: Option<ManifestId>| match id {
            Some(id) => format!("<<{}, {}>>", id.generation.number(), id.seq),
            None => "<<0, 0>>".to_string(),
        };
        let mut out = format!("---- MODULE {module} ----\n");
        out += "\\* Recorded by baleya_core::realm::trace. Times in milliseconds.\n";
        out += &format!(
            "TraceHosts == {{{}}}\n",
            hosts
                .iter()
                .map(|h| format!("{h:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        out += &format!("TraceStale == {}\n", timing.stale_after.as_millis());
        out += &format!("TraceFence == {}\n", timing.expires_after().as_millis());
        out += &format!("TraceMaxDelay == {}\n", timing.max_delay.as_millis());
        out += &format!("TraceWatch == {}\n", timing.watch_every().as_millis());
        // A simulated store records when each request lands or is lost; a
        // real one does not, and the replay must guess.
        let sees = if steps.iter().any(Step::of_store) {
            "TRUE"
        } else {
            "FALSE"
        };
        out += &format!("TraceSeesStore == {sees}\n");
        let max_gen = steps
            .iter()
            .map(|s| s.generation.number())
            .max()
            .unwrap_or(0);
        let max_seq = steps
            .iter()
            .filter_map(|s| s.snapshot.map(|id| id.seq))
            .max()
            .unwrap_or(0);
        out += &format!("TraceMaxGen == {}\n", max_gen + 1);
        out += &format!("TraceMaxSeq == {}\n", max_seq + 1);
        out += "Trace == <<\n";
        let lines: Vec<String> = steps
            .iter()
            .map(|s| {
                format!(
                    "  [at |-> {}, action |-> {:?}, host |-> {:?}, gen |-> {}, snap |-> {}, parent |-> {}, sent |-> {}]",
                    s.at.as_millis(),
                    s.action,
                    s.host,
                    s.generation.number(),
                    id(s.snapshot),
                    id(s.parent),
                    s.sent.as_millis(),
                )
            })
            .collect();
        out += &lines.join(",\n");
        out += "\n>>\n====\n";
        out
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        *steps() = None;
    }
}
