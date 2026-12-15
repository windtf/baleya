--------------------------- MODULE TraceHostLock ---------------------------
(***************************************************************************)
(* Trace validation: does a real run of Baleya do only what HostLock.tla   *)
(* allows?                                                                 *)
(*                                                                         *)
(* A test records each step the code takes (baleya_core::realm::trace)     *)
(* into a module named Trace: the hosts, the timing, and the steps, with   *)
(* times in milliseconds. This module replays the steps one by one, each   *)
(* through the action of HostLock it stands for, at the time it happened.  *)
(* Between steps, the model may take steps the code cannot see: OneDrive   *)
(* applying a request, and players changing the world.                    *)
(*                                                                         *)
(* TLC searches for a way to replay the whole trace. Finding one, it       *)
(* reports Unfinished as violated: that is the good outcome. If no way     *)
(* exists, TLC reports no error, and the last step it printed as matched   *)
(* is where the code and the model part ways.                              *)
(*                                                                         *)
(* Where the code and the model differ on purpose, a step below says so.   *)
(***************************************************************************)
EXTENDS Naturals, Sequences, TLC, Trace

VARIABLES now, locks, hb, snaps, msgs, st, forked, i

model == <<now, locks, hb, snaps, msgs, st, forked>>

HL == INSTANCE HostLock WITH
    Hosts <- TraceHosts, Stale <- TraceStale - 1, Fence <- TraceFence - 1,
    MaxDelay <- TraceMaxDelay, MaxGen <- TraceMaxGen, MaxSeq <- TraceMaxSeq,
    SelfFencing <- TRUE, SettleOwn <- TRUE
\* Times are whole milliseconds, cut down from finer clocks, so an age can
\* read up to one less than it was: Stale and Fence are one less to match.

\* The code looks at its lease's age every TraceWatch, and then needs a
\* moment to act. The model fences at once.
Late == TraceWatch + 100

Init == HL!Init /\ i = 0

Next1 == Trace[i + 1]

\* Requests on their way.
Pending(kind, h, g) == {m \in msgs : m.kind = kind /\ m.from = h /\ m.gen = g}

\* Time passes to t, as HL!Tick allows: every request still on its way
\* lands within MaxDelay, and every host fences in time.
TimeTo(t) ==
    /\ t > now
    /\ \A m \in msgs : t - m.sent <= TraceMaxDelay
    /\ \A h \in TraceHosts :
        ~(st[h].awake /\ st[h].phase \in HL!Leased
          /\ t - st[h].lastOk > TraceFence + Late)
    /\ now' = t
    /\ UNCHANGED <<locks, hb, snaps, msgs, st, forked, i>>

\* What the code cannot see.
Unseen ==
    \/ \E m \in msgs : HL!Apply(m)
    \/ \E h \in TraceHosts : HL!Play(h)

\* A request answered: it landed (an Unseen step), or it is still on its
\* way and the answer came first; the model has the answer come with the
\* landing, so it must have landed.
Landed(kind, h, g) == Pending(kind, h, g) = {} /\ UNCHANGED model

\* A request failed: it never lands, or it landed and the answer was lost.
Failed(kind, h, g) ==
    \/ \E m \in Pending(kind, h, g) : HL!Drop(m)
    \/ Landed(kind, h, g)

Sends(kind, h, g) == \E m \in msgs' : m.kind = kind /\ m.from = h /\ m.gen = g /\ m \notin msgs

Do(e) ==
    LET h == e.host
        g == e.gen
    IN CASE e.action = "Take" ->
              HL!Take(h) /\ Sends("lock", h, g)
         [] e.action = "Retake" ->
              HL!Retake(h) /\ Sends("lock", h, g)
         [] e.action = "RetakeHeld" ->
              HL!Retake(h) /\ st'[h].phase = "idle"
         [] e.action = "Took" ->
              /\ Landed("lock", h, g)
              /\ locks[g] = h /\ st[h].gen = g
              /\ st[h].phase \in {"loading", "flushing"}
         [] e.action = "Refused" ->
              /\ Landed("lock", h, g)
              /\ locks[g] /= h /\ st[h].phase = "idle"
         [] e.action = "LockDropped" ->
              \E m \in Pending("lock", h, g) : HL!Drop(m)
         \* The code gives up on a lock it holds without letting go, as a
         \* crash does.
         [] e.action \in {"GaveUp", "Crash"} ->
              HL!Crash(h)
         [] e.action = "Load" ->
              HL!Load(h) /\ HL!Newest = e.snap
         [] e.action = "Beat" ->
              \/ HL!Beat(h) /\ Sends("beat", h, g)
              \* Offline, the code still tries; the request fails at once.
              \/ ~HL!Ready(h) /\ UNCHANGED model
         [] e.action = "BeatOk" ->
              Landed("beat", h, g)
         [] e.action \in {"BeatDropped", "BeatAbandoned"} ->
              Failed("beat", h, g)
         [] e.action = "Lost" ->
              /\ st[h].phase \in HL!Leased /\ HL!Newer(st[h].gen)
              /\ st' = HL!Lost(h)
              /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>
         [] e.action = "Publish" ->
              /\ HL!Publish(h)
              /\ \E m \in msgs' \ msgs : m.kind = "snap" /\ m.id = e.snap /\ m.parent = e.parent
         [] e.action = "Published" ->
              Landed("snap", h, g)
         [] e.action = "PublishDropped" ->
              Failed("snap", h, g)
         [] e.action = "Stop" ->
              HL!Stop(h)
         [] e.action = "Release" ->
              HL!Release(h) /\ Sends("release", h, g)
         [] e.action = "ReleaseLost" ->
              HL!Release(h) /\ HL!Newer(st[h].gen)
         [] e.action = "Released" ->
              Landed("release", h, g)
         [] e.action = "SelfFence" ->
              \/ HL!SelfFence(h)
              \* Noticed twice: by the heartbeat and by an upload.
              \/ st[h].phase \in {"fenced", "retaking"} /\ UNCHANGED model
         \* The code also writes the heartbeat to say what the server is
         \* doing (HostLock::set_state). The model leaves this out: it only
         \* makes the lock look fresher, while the lease still counts from
         \* the last heartbeat. Here it refreshes the heartbeat as it lands.
         [] e.action = "Said" ->
              /\ g \in HL!Gens /\ locks[g] = h
              /\ hb' = [hb EXCEPT ![g].at = now]
              /\ UNCHANGED <<now, locks, snaps, msgs, st, forked>>
         [] e.action = "Disconnect" -> HL!Disconnect(h)
         [] e.action = "Reconnect" -> HL!Reconnect(h)
         [] OTHER -> FALSE

\* Prints how far the replay got, the first time it gets there.
Reached(n) ==
    IF n > TLCGet(1) THEN TLCSet(1, n) /\ PrintT(<<"matched", n, Trace[n].action, Trace[n].host>>)
    ELSE TRUE

Replay ==
    /\ i < Len(Trace)
    /\ now = Next1.at
    /\ Do(Next1)
    /\ i' = i + 1
    /\ Reached(i + 1)

Next ==
    \/ Replay
    \/ i < Len(Trace) /\ TimeTo(Next1.at)
    \/ i < Len(Trace) /\ Unseen /\ UNCHANGED i

Spec == Init /\ TLCSet(1, 0) /\ [][Next]_<<model, i>>

\* Violated once the whole trace is replayed: the good outcome.
Unfinished == i < Len(Trace)

OneServer == HL!OneServer
NoFork == HL!NoFork
=============================================================================
