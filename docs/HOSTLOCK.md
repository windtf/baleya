# The host lock

A realm is one world that several friends take turns hosting. Its files
live in the owner's OneDrive. If two computers ran the world at once, each
would build its own future, and one would later overwrite the other. Players
would lose hours of building, without a single error message. The host lock
is what stops this. Because its failures are silent and cost players' work,
it gets a written argument here, in the way Mercury's engineers describe in
[A couple million lines of Haskell](https://blog.haskell.org/a-couple-million-lines-of-haskell/):
say what must always hold, what keeps it true, and what happens when
things break.

The code is `crates/core/src/realm/hostlock.rs`; the uploads it guards are
in `realm/snapshot.rs`, and hosting itself in `realm/host.rs`.

## The promises

1. **One server at a time.** At most one computer's server serves a realm's
   players at any moment.
2. **The world only moves forward.** Each snapshot that becomes the realm's
   newest was built on top of the snapshot newest before it. No published
   work is silently left behind.

Both rest on one assumption about OneDrive: it carries out a request at
most 30 seconds (`Timing::max_delay`) after it is sent, or never.

A TLA+ model of this design, in `specs/hostlock`, checks both promises
across every order of crashes, sleeps, lost connections, and late or lost
requests; see "The model" below.

## The one tool OneDrive gives us

OneDrive has exactly one operation where two computers racing are sure to
get one winner: creating a file that must not exist yet
(`conflictBehavior=fail`). Overwriting a file only if it has not changed
(`If-Match`) is not reliable: in our tests, two writers both won 5 races in
20. So the lock never overwrites anything two computers might fight over.

## Files

```text
<realm>/locks/000043.json       who took lock 43; created once, never changed
<realm>/heartbeat/000043.json   lock 43's heartbeat; written only by its holder
<realm>/manifests/000043-00000007.json   snapshot 7 made under lock 43
<realm>/blobs/...               file contents, shared by snapshots
```

Lock numbers are called *generations*. The highest generation is the
current lock.

## Life of a lock

```text
free ──take──▶ Starting ──tunnel up──▶ Running ──stop──▶ Saving ──release──▶ free
                  ▲                       │
                  └──────tunnel down──────┘

any state ──no heartbeat for 2 minutes (crash, sleep, no network)──▶ free
```

The heartbeat carries the state, which is what other players see: starting,
running (with the address friends join), or saving.

## Rules, and what keeps each one true

1. **Each generation has one holder.** Taking the lock means creating
   `locks/<next>.json`. If two computers try the same number, OneDrive lets
   one create it and tells the other "already exists"; the loser looks
   again.
2. **Generations only grow.** A taker always creates the highest existing
   number plus one.
3. **Only the holder writes its heartbeat.** The heartbeat file is named by
   generation, and only the computer that created that lock writes to it.
   Overwriting is safe here because nobody else ever writes the file.
4. **A lock is free only if it is released or stale.** "Stale" means its
   heartbeat has not changed for two minutes, measured on OneDrive's clock
   (the `Date` OneDrive sends), never on a player's computer. A wrong clock
   on one laptop cannot free a lock early.
5. **The newest generation's snapshots win.** A snapshot's name starts with
   its generation, and the realm's newest snapshot is the one with the
   highest name. So once a new host publishes, nothing an older host
   publishes can ever be newest again. *This is the real guard.* Rules 1–4
   only make collisions rare and short; rule 5 makes them harmless.
6. **A host that lost the lock publishes nothing.** Before publishing a
   snapshot, the host checks for a newer lock, and stops at once if it finds
   one (`UploadError::LockLost`). This saves a wasted upload and tells the
   player clearly. Rule 5 still holds if this check comes too late.
7. **Who hosts is who OneDrive says.** The lock file names its taker, but
   any member could write any name there. Where OneDrive records who created
   the file, that wins.
8. **Only the holder cleans up.** Deleting old snapshots and unused blobs
   (`snapshot::prune`) takes the lock and does nothing if it was lost. Blobs
   younger than an hour are kept anyway, since a host may be uploading them
   for a snapshot it has not published yet.
9. **A host out of touch stops before anyone may take over.** A lease is
   as old as the newest heartbeat the host knows landed, counted from when
   that heartbeat was *sent*. At 90 seconds (two minutes stale, minus the
   30 seconds a request may take) the lease *expires*: the host stops its
   server, keeps the world, and publishes nothing more under that lock.
   Its last requests land by the two-minute mark, before anyone else may
   take over. The age is read on two clocks, and the larger wins: the
   steady clock ignores changes to the time of day, but on some systems
   stops while the computer sleeps; the wall clock does not.
10. **An expired host uploads only under a new lock.** Back in touch, it
    takes the next lock, but only if the newest lock is still its own
    (`hostlock::retake`). Creating that lock is the one race OneDrive
    settles, so it cannot also be taken by someone else. If someone did
    take a lock meanwhile, their world wins, and this computer's world is
    copied aside, to a server folder of its own.
11. **Taking back your own live lock waits for old uploads.** After a
    crash, a computer may take back its own lock without waiting for it to
    go stale (see idempotence, below). But an upload it sent just before
    crashing may still be on its way, and would land on top of the world
    it is about to download. So `take` waits 35 seconds
    (`Timing::settle`) before handing over a lease taken back that way.
12. **A live lock of your own is taken back only after a crash.** The lock
    cannot tell a crash from a second Baleya on the same computer (the app
    and the command line share the account and the machine id), and a
    second host would download over the world the first is running. So
    hosting first takes the realm's folder (`server::folder`), an
    operating-system file lock that a second Baleya cannot take while the
    first lives, and that the operating system lets go of when it dies.
    A live lock of your own then always means a crash.
13. **Baleya never kills a server on its own.** Whenever hosting ends,
    whether by Stop, by a fence or by a failure, the host sends the server
    `stop` and waits as long as its save takes. A fenced server serves
    nobody while it saves, because its tunnel closes first. Only a person
    can end it at once (`Event::ForceStop`), and play since the last save
    is then lost. If `stop` cannot reach the console, Baleya does nothing
    else and says so, on every system alike.

## Holding the lock in code: a machine and a shell

Every decision about the lock lives in one pure type, `LockMachine`, in
its own crate, `crates/lock`. It reads no clock, touches no file and awaits
nothing. The world tells it what happened (`Event`), and it answers with
what to do (`Order`):

```rust
impl LockMachine {
    fn handle(&mut self, now: u64, event: Event) -> Vec<Order>;
    fn next_deadline(&self) -> u64;
}
```

Time comes in as milliseconds with each event. The machine decides when to
take the lock, when to beat, when its lease is fresh enough to start the
server or publish a snapshot, when to fence, set the world aside, or let
go. It also decides what each snapshot builds on.

Around it sits a shell, `crates/core/src/realm/host/shell.rs`. A loop
waits for the next event or for `next_deadline`, calls `handle`, and runs
each order through `host/work.rs`: OneDrive requests, the server process,
the tunnel, copying and uploading the world. The shell holds no lease and
makes no choice beyond routing, so a reader can check it by eye. Its one
clock is `host/clock.rs`: the larger of the steady and the wall clock, so
time asleep counts.

What the shell cannot do, a check in CI makes sure of
(`scripts/check-shell.sh`): it fails if the shell reads any clock but
`Clock::now`, names a lease, a lock number or staleness, or grows past
about 300 lines of code; and if the machine's crate gains async, files,
clocks, or a dependency other than `vstd`.

Each order that matters to the promises leaves the machine through one
function whose precondition is a rule: `send_take` (rule 1), `send_retake`
(rule 2), `renew` (the lease counts from a heartbeat's send time),
`send_start` (only on a fresh lease), `send_publish` (only on a fresh
lease, as the next number under the lock), and `send_release`. `handle`
promises that no lease too old to act on outlives a call. The proofs below
check all of this.

## Design review

These are the questions Mercury asks of any design, answered for this one.

**What is the blast radius if it fails?** One realm. Each realm has its own
folder, locks and snapshots, and nothing is shared between realms.

**Which operations must be idempotent, and how are they?**

- *Taking the lock.* If OneDrive creates the lock file but the reply is lost,
  taking fails and the player tries again. The second try finds a lock from
  this same computer and account, with no heartbeat yet, and takes the next
  number, after waiting out rule 11. A computer always may take back its
  own lock.
- *Heartbeats and state changes* overwrite one file with the whole state, so
  sending one twice changes nothing.
- *Releasing* twice is harmless: the second time writes "released" again,
  or finds a newer lock and does nothing.
- *Publishing a snapshot* creates a file that must not exist; on a clash the
  host takes the next number in its own generation.

**What happens to work in flight when the connection goes?** After 90
seconds the server stops and saves to disk, and nothing more is uploaded
under the old lock. Back online, the host uploads the saved world under a
new lock, so nothing is lost, unless someone else took over meanwhile;
then that world is copied aside, not lost either.

**And when the lock is lost?** That can now happen only to a computer that
slept through its lease, or whose clock was stopped. It asks the server to
stop, lets it save to disk, and uploads nothing; play since the last upload is in the server
folder only. Minecraft itself writes the world to disk every five minutes,
so a crash loses play since then.

**What does rollback look like?** Old snapshots are kept (the newest ten).
Restoring one by hand means copying its manifest to a new, higher name under
a newly taken lock; Baleya does not do this yet.

**Which failures does it absorb, and which would it amplify?**

| What goes wrong | What happens |
|---|---|
| The host crashes or is force-quit | The lock goes stale in two minutes; the same computer can take it back, after waiting 35 seconds for its old uploads (rule 11). |
| The host's laptop sleeps | On waking, the lease is found expired within a second, and the server stops. Others may take over after two minutes. |
| The network drops for under 90 seconds | Heartbeats fail and are retried; nobody can take over; nothing is lost. |
| The network drops for longer | At 90 seconds the server stops and keeps the world (rule 9). Back online, the host uploads it under a new lock, or copies it aside if someone took over (rule 10). |
| A request takes longer than 30 seconds to land | Outside the assumption: a late upload could land after a new host read the realm, and that upload's play would be left behind. |
| OneDrive refuses: the host signed out, or was removed from the realm | Trying again cannot help, so the heartbeat stops and hosting ends. The last upload is refused too, so the lock is kept, not released, and goes stale in two minutes. |
| Two friends click Host at the same moment | One creates the next lock file; the other is told who is hosting. |
| A heartbeat file is damaged | It counts as a heartbeat written when the file last changed, so the lock still goes stale. |
| A lock file is damaged | It still counts as a lock, taken by whoever OneDrive says created it, or by "Someone". It goes stale like any other. A damaged newer lock still tells the old host it lost. |
| The newest snapshot file is damaged | Hosting uses the one before it, with a warning in the log. A snapshot written by a newer Baleya is never skipped: you are asked to update instead. |
| The upload after stopping fails | The lock is kept, not released, so nobody starts from an older world. This computer can take it back and try again. |
| OneDrive's listing lags | A new lock may show up late. A taker who misses it tries that number, is told it exists, and looks again; an old host learns it lost a little later. Rule 5 covers the gap. |

## Known limits

- **Copying Baleya's data folder to another computer** copies its install ID
  (`machine-id`). The two computers then count as one, and each takes the
  lock back from the other at once. Delete `machine-id` on the copy.
- **Two Baleya windows on one computer** (say the app and the CLI) count as
  one computer, so the second takes over from the first after 35 seconds
  (rule 11), and the first stops at its next heartbeat.
- **Waking from sleep.** The server and Baleya wake together. The server
  may run for up to a second before Baleya sees the expired lease and
  stops it. Nothing from that second is ever uploaded.
- **Cleanup during a takeover.** Pruning checks the lease first (rule 8),
  and an expired lease prunes nothing.

## The model

`specs/hostlock/HostLock.tla` is a TLA+ model of this design: hosts that
take, beat, publish, stop, release, expire and take again, while crashing,
sleeping, losing their network, and seeing requests land late or never.
The TLC model checker tries every order of these events and checks both
promises.

- `Today.cfg` is the design before rules 9 to 11. TLC finds both promises
  broken: two servers after a quiet host's lock goes stale (the bug that
  led to rule 9), and a world left behind by an upload that lands after
  its sender crashed and took its lock back (rule 11, found by the model).
- `Fixed.cfg` has rules 9 to 11, and TLC finds no way to break either
  promise: it tries about 10 million distinct states, in some 20 minutes
  on four cores. CI runs both files when the lock code or the model
  changes (`.github/workflows/spec.yml`).
- `Deep.cfg` allows more snapshots per lock; it takes longer, so run it by
  hand after changing the lock.

Time counts in steps of 30 seconds: stale after 3, a lease expires after 2,
a request lands within 1. Run it with Java and `tla2tools.jar`:

```sh
java -cp tla2tools.jar tlc2.TLC -workers auto -deadlock \
  -config specs/hostlock/Fixed.cfg specs/hostlock/HostLock.tla
```

The model is only as good as its likeness to the code. Each action names
the function it stands for; keep them in step when either changes.

### Watching the store

The proofs and the model take some things on trust about OneDrive: a file
can be created only once, a listing or read shows every file written
before it began, and a snapshot builds on the newest one. If OneDrive broke
one of these, the proofs would still pass and the realm could still lose a
save. So the live tests wrap their store in `testing::Watched`, which sees
every request and fails the test the moment the store breaks one of them.

The live tests used to record each step the code took and replay it on
the TLA+ model instead. The Verus proofs now check the code itself, so the
replay checked again what was already proved, and it could not see the
store at all. It was dropped. While it ran, it found two things. The
model had drifted from the code (see "What the simulation found"). And
the model had a rule the code did not check: a host starts its server
only while its lease is fresh. If the lease ran out while the realm
downloaded, the lock may already be someone else's. Now the machine checks
it, and proof B checks the machine: the only way to start a server is
`send_start`, whose precondition is a fresh lease.

Places where the code and the model differ on purpose:

- The code also rewrites its heartbeat to say what the server is doing.
  The model leaves this out: it only makes the lock look fresher, and the
  lease still counts from the last heartbeat.
- The code lists the locks, then asks for a number; the model does both at
  once. If someone takes that number in between, the request fails.
- A request whose answer was lost may still have landed. The code cannot
  tell, so it acts as if it failed: it uploads the world again, or gives
  up on the lock and lets it go stale.
- In the model, a host hears the answer to its heartbeat the moment it
  lands. The code hears later, and until it does, it counts its lease from
  the heartbeat before. So it may fence before the model would: fencing
  early is always safe.
- The model fences a millisecond early, to allow for clocks cut to whole
  milliseconds.
- The code looks at its lease's age every `watch_every`, not at every
  moment, so it may fence that much late. The real margin covers this: a
  lease expires `max_delay` before the lock goes stale.

## The proofs

The TLA+ model checks the design for a few hosts and small numbers. The
Verus proofs in `crates/lock` check it for any number of hosts and any
timing that meets the rules, and then check the code that runs.

- **A, the design** (`model.rs`). The protocol keeps both promises: at most
  one host serves, and no snapshot is lost. Requests land late or never,
  answers get lost after their request landed, and hosts crash, sleep and
  lose their network. Verus checks 36 obligations.
- **B, the code** (`machine.rs`). Each guarded order above has its rule
  as a precondition, and Verus checks every call. `handle` ensures that a
  lease too old to act on never outlives a call, and `next_deadline` that
  the shell wakes the machine before the lease runs out. It also ensures
  that no answer to any event but `ForceStop` holds `KillServer` (rule 13).
- **C, the whole** (`refine.rs`). Lemmas tie B to A: the timing the
  machine checks is the timing A rests on, an honest listing means the
  same as the model's store, and a rule the machine checks is the model's
  step. A host decides on a listing it read a moment ago, not on the store
  as it is when its request leaves; `take_guard_lasts` shows that the
  difference never matters.

What we trust and do not prove: OneDrive keeps its contract (a
create-if-absent lands once or not at all, within `max_delay`); clocks
never run slow by more than that; Minecraft's `stop` ends its writes; and
the shell runs each order and reports each event faithfully.

**Negative controls.** A proof that cannot fail proves nothing. Each control
breaks one rule, in the machine (`control-*`) or in the model
(`model-control-*`), and Verus must reject the crate. `crates/lock/controls.sh`
runs them all and prints where each one fails.

| Control | Rule it breaks |
|---|---|
| `no-fence-on-tick` | fence before the lease could look stale |
| `stale-equals-fence` | the same |
| `take-live-lock` | take only a stale lock |
| `wake-unchecked` | start the server only on a fresh lease |
| `lease-from-answer` | count the lease from the send time |
| `publish-stale` | publish only under a fresh lease |
| `kill-on-fence` | never kill a server unless a person asks |
| `assert-false` | none: the checker runs at all |

Run them with Verus (see [DEVELOPING.md](DEVELOPING.md)):

```sh
cd crates/lock && cargo verus verify -p baleya-lock && ./controls.sh
```

CI runs the proofs and every control (`.github/workflows/proofs.yml`), and
TLC (`.github/workflows/spec.yml`), on every push and pull request.

### What the simulation found

`tests/hostlock_sim.rs` runs three real machines on a pretend OneDrive,
with faults chosen at random from a seed: requests land late or never,
answers get lost, computers crash, sleep and lose their connection. After
every step it checks both promises, and that no machine asks to be woken
again at once. Its first runs
found six bugs that the proofs did not, because each was about doing
something sensible, not about breaking a rule:

- A snapshot whose answer came after a fence, or never came, was forgotten.
  The next snapshot then named an older parent. Now the machine reads the
  realm's newest snapshot before it publishes and builds on that: under a
  live lease, a newer one can only be its own.
- A second heartbeat could leave before the first was answered, and the
  first answer was then thrown away, so the lease counted from too early.
  Now one heartbeat is out at a time, as in the model.
- A heartbeat could land after the release and undo it, so others waited
  two minutes for nothing. Now the release waits for every heartbeat on its
  way.
- After a stop was asked, the machine still listed its next world check as
  due, so the shell would spin until the server exited.
- A lease that ran out after the release was sent was taken for a fence,
  and the player was told the world was kept here. Everything was uploaded
  by then; hosting is simply done.
- When the server ended while a snapshot was still publishing, as after a
  force stop, the final save was built at once and reused that snapshot's
  number, so one of the two was lost. Now the final save waits for the
  publish in flight.

Replaying the runs on the TLA+ model (since dropped; see "Watching the
store") found that the model had drifted from the code.
A host that fenced still counted a heartbeat, or a snapshot, it had sent
under its old lock, so after it took a new lock it could never send
another. The code forgets them, and uploads the world again when a
snapshot was never confirmed. Fixing that in the model uncovered two
more places where the model was behind the code, which a stuck host had
hidden until then: the model built a snapshot on the host's base rather
than on the newest snapshot its world holds, and it did not wait, after
taking its lock back, for snapshots sent under the old lock to land. The
code does both, and so does proof A, which tracks what each world holds.
Now `HostLock.tla` does too, and TLC finds both promises still hold.

## Tests

- `hostlock.rs` unit tests: one winner among ten takers; a computer takes
  back its own lock; a live lease keeps the lock past the stale time; a
  dropped lease goes stale; damaged files never lock a realm for good; a
  lease that lost its lock releases nothing; the host's name comes from the
  store; a host out of touch expires before anyone may take over, and
  takes a new lock when back, unless someone took over; taking back a live
  lock waits for old uploads.
- `snapshot.rs` unit tests: a host that lost the lock can neither upload nor
  prune; a damaged newest snapshot falls back; a newer one is never skipped.
- `tests/hostlock_live.rs` (real OneDrive): three rounds of ten computers
  racing, each with exactly one winner; a quiet host loses its lock and
  learns so. OneDrive is watched, so a slip in its promises fails the test.
- `tests/realm_host.rs` (real servers, a headless player): a full host,
  save and hand-back; a build survives a change of host; a friend follows
  the realm through real tunnels; a crashed host hands over its last save;
  a host cut off stops in time and saves when back. Each runs on a
  watched store.
- `tests/hostlock_sim.rs`: real lock machines on a pretend OneDrive, with
  random faults; both promises are checked after every step.
- `crates/lock`: the Verus proofs and their negative controls.
- `specs/hostlock`: the model, checked by TLC (see above).
