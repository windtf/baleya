# The host lock, proved in Verus

`hostlock.rs` is the model in `../HostLock.tla`, written again for
[Verus](https://github.com/verus-lang/verus), with a proof that **at most
one server ever serves**. TLC checks the TLA+ model for two hosts and three
locks. This proof covers any number of hosts, locks and requests in flight,
and any timing in which:

- a request lands within `max_delay` of being sent,
- `max_delay` is no longer than a lease (`fence`), and
- a lease ends `max_delay` before the lock goes stale (`fence + max_delay <= stale`).

Baleya's timing (`Timing::default`: 30 s, 90 s, 120 s) meets all three.

## What it covers

The model follows `HostLock.tla` action by action, with both fixes on
(self-fencing, and waiting before taking back a live lock). It leaves out
snapshots and players: "one server" does not depend on them. The other
promise, that no snapshot is left behind, is still only checked by TLC.

The proof is an invariant that holds at the start (`init_establishes`), is
kept by every step (`next_keeps`), and gives the promise
(`inv_gives_one_server`). The heart of it is `stale_gives_stale_since`:
once a lock is stale, every heartbeat its holder sent has landed, and the
holder's lease ran out before then, so it has already stopped its server.

## Checking that the proof can fail

Each of these changes to the design makes the proof fail, as it should:

| Change | Result |
|---|---|
| No self-fencing: time may pass a lease's end | rejected |
| No margin: `stale` may equal `fence` | rejected |
| Anyone may take a live lock | rejected |
| A waking host does not check its lease | rejected |
| `assert(false)` at the end of the theorem | rejected |

## Running it

Verus `0.2026.12.11.db8bdff` with Rust 1.100.1:

```sh
verus specs/hostlock/verus/hostlock.rs
# verification results:: 23 verified, 0 errors   (about 2 seconds)
```

## What it does not cover

This proves the design, as `HostLock.tla` states it. It does not prove that
`crates/core/src/realm/hostlock.rs` follows the design; the trace checks
(`../TraceHostLock.tla`) test that on real runs. Proving the code itself,
as ReFlex does, would mean first moving the lock's decisions out of the
async code into a plain state machine.
