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

## The promise

**The realm's world only ever moves forward.** Each snapshot that becomes
the realm's newest was built on top of the snapshot before it, by the one
computer that held the lock while building it.

The lock does not promise that only one server ever runs. A laptop that
sleeps while hosting is still "running" when it wakes, for up to 30
seconds, after someone else has taken over. What the design promises is
that such a laptop can never publish a world that others will load.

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

## Holding the lock in code: the lease

Taking the lock returns a `Lease`, and a lease is the only way to hold one.
It makes the right procedure the easy one:

- Its heartbeat starts at once and runs in the background, every 30
  seconds, for as long as the lease lives. No caller can forget it.
- `lease.release()` lets go, so anyone may host at once. It reports
  `Released::Lost` if someone had already taken over; then it releases
  nothing.
- Dropping a lease, as an error or panic does, stops the heartbeat but does
  not let go. Others wait two minutes, and this computer can take its own
  lock straight back. `lease.abandon()` does the same on purpose: when the
  last upload fails, the newest world is only on this computer, so others
  must not start from an older one.
- `lease.ended()` finishes only when the heartbeat stops by itself: the lock
  was lost (`Ended::Lost`), or the heartbeat task failed (`Ended::Failed`).
  Hosting waits on it alongside the server, so a lost lock stops the server
  at once.

## Design review

These are the questions Mercury asks of any design, answered for this one.

**What is the blast radius if it fails?** One realm. Each realm has its own
folder, locks and snapshots, and nothing is shared between realms.

**Which operations must be idempotent, and how are they?**

- *Taking the lock.* If OneDrive creates the lock file but the reply is lost,
  taking fails and the player tries again. The second try finds a lock from
  this same computer and account, with no heartbeat yet, and takes the next
  number at once. A computer always may take back its own lock.
- *Heartbeats and state changes* overwrite one file with the whole state, so
  sending one twice changes nothing.
- *Releasing* twice is harmless: the second time writes "released" again,
  or finds a newer lock and does nothing.
- *Publishing a snapshot* creates a file that must not exist; on a clash the
  host takes the next number in its own generation.

**What happens to work in flight when the lock is lost?** The server is
killed at once and nothing more is uploaded. Play since the last upload is
lost. Uploads happen at most once a minute while the world changes, and a
host only loses its lock after two minutes of silence, so the loss is
bounded by how long the laptop was asleep or offline.

**What does rollback look like?** Old snapshots are kept (the newest ten).
Restoring one by hand means copying its manifest to a new, higher name under
a newly taken lock; Baleya does not do this yet.

**Which failures does it absorb, and which would it amplify?**

| What goes wrong | What happens |
|---|---|
| The host crashes or is force-quit | The lock goes stale in two minutes; the same computer can take it back at once. |
| The host's laptop sleeps | Others may take over after two minutes. On waking, its next heartbeat or upload finds the newer lock, and it stops without uploading. |
| The network drops for under two minutes | Heartbeats fail and are retried; nobody can take over; nothing is lost. |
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
  one computer, so the second takes over from the first, which stops within
  30 seconds.
- **Cleanup during a takeover.** If a host somehow kept talking to OneDrive
  while its heartbeats failed for two minutes, it could prune a blob that a
  new host is reusing. Rule 8 checks the lock first, which makes this need a
  takeover inside a few seconds' window.

## Tests

- `hostlock.rs` unit tests: one winner among ten takers; a computer takes
  back its own lock; a live lease keeps the lock past the stale time; a
  dropped lease goes stale; damaged files never lock a realm for good; a
  lease that lost its lock releases nothing; the host's name comes from the
  store.
- `snapshot.rs` unit tests: a host that lost the lock can neither upload nor
  prune; a damaged newest snapshot falls back; a newer one is never skipped.
- `tests/hostlock_live.rs` (real OneDrive): three rounds of ten computers
  racing, each with exactly one winner; a quiet host loses its lock and
  learns so.
- `tests/realm_host.rs` (real server, real store): a full host, save and
  hand-back.
