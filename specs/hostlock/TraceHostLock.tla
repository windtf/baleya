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

VARIABLES now, locks, hb, snaps, msgs, st, forked, i,
    \* When each host's lease began, as far as it has heard: the model's
    \* lastOk moves when a heartbeat lands, the code's when it hears so.
    known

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

Init == HL!Init /\ i = 0 /\ known = [h \in TraceHosts |-> 0]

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
    /\ UNCHANGED <<locks, hb, snaps, msgs, st, forked, i, known>>

\* Whether the code still waits for the answer to m. One it no longer waits
\* for (it crashed, or fenced, since) leaves no trace if m is lost.
Waits(m) ==
    CASE m.kind = "lock" -> st[m.from].phase \in {"taking", "retaking"}
      [] m.kind = "beat" -> st[m.from].phase \in HL!Leased /\ st[m.from].gen = m.gen
      [] m.kind = "snap" -> st[m.from].publishing /\ st[m.from].gen = m.gen
      [] OTHER -> TRUE

\* What the code cannot see. A simulated store records when each request
\* lands or is lost (TraceSeesStore), so its replay need not guess.
Unseen ==
    /\ ~TraceSeesStore
    /\ \/ \E m \in msgs : HL!Apply(m)
       \/ \E m \in msgs : ~Waits(m) /\ HL!Drop(m)

\* The steps of a simulated store, and the kind of request each is about.
StoreKind == [LandLock |-> "lock", LandBeat |-> "beat", LandSnap |-> "snap",
              LandRelease |-> "release", LoseLock |-> "lock", LoseBeat |-> "beat",
              LoseSnap |-> "snap", LoseRelease |-> "release"]
Lands == {"LandLock", "LandBeat", "LandSnap", "LandRelease"}

\* The request a store step is about. None, if the model never sent it: a
\* heartbeat that only says what the server is doing (see Said), or a
\* request sent offline, which the model does not send.
About(e) ==
    {m \in msgs : m.kind = StoreKind[e.action] /\ m.from = e.host
                  /\ m.gen = e.gen /\ m.sent = e.sent}

Store(e) ==
    IF About(e) = {} THEN UNCHANGED model
    ELSE \E m \in About(e) : IF e.action \in Lands THEN HL!Apply(m) ELSE HL!Drop(m)

\* A request answered: it landed (an Unseen step), or it is still on its
\* way and the answer came first; the model has the answer come with the
\* landing, so it must have landed.
Landed(kind, h, g) == Pending(kind, h, g) = {} /\ UNCHANGED model

\* A request failed: it never lands, or it landed and the answer was lost.
Failed(kind, h, g) ==
    \/ \E m \in Pending(kind, h, g) : HL!Drop(m)
    \/ Landed(kind, h, g)

\* The code lists the locks, then asks for the next number. The model does
\* both at once. Between the two, someone else may take that number; the
\* request is then bound to fail, and the model lets it be sent.
Doomed(h, from, to, g) ==
    /\ st[h].phase = from /\ HL!Ready(h) /\ g \in HL!Taken
    /\ HL!Send(HL!Request("lock", h, g))
    /\ st' = [st EXCEPT ![h].phase = to, ![h].takeBack = FALSE]
    /\ UNCHANGED <<now, locks, hb, snaps, forked>>

\* The listing came back just before the connection dropped: the request
\* is sent offline and fails at once.
Offline(h, from, to, g) ==
    /\ st[h].phase = from /\ ~HL!Ready(h)
    /\ HL!Send(HL!Request("lock", h, g))
    /\ st' = [st EXCEPT ![h].phase = to, ![h].takeBack = FALSE]
    /\ UNCHANGED <<now, locks, hb, snaps, forked>>

\* The code's own test of its lease: younger than the fence time. The model
\* fences a millisecond early, for clocks cut to whole milliseconds; a host
\* may still act on a lease that old.
Fresh(h) == now - st[h].lastOk < TraceFence

\* HL!Release, but the host may be offline: the listing came back just
\* before the connection dropped, and the request fails at once.
ReleaseOn(h) ==
    /\ st[h].phase = "flushing" /\ st[h].awake /\ Fresh(h)
    /\ ~st[h].dirty /\ ~st[h].publishing /\ ~st[h].beating /\ now >= st[h].loadAt
    /\ IF HL!Newer(st[h].gen)
       THEN UNCHANGED msgs
       ELSE HL!Send(HL!Request("release", h, st[h].gen))
    /\ st' = [st EXCEPT ![h].phase = "idle"]
    /\ UNCHANGED <<now, locks, hb, snaps, forked>>

\* HostLock's Publish, as the code does it. The code publishes only a world
\* that changed, so the step itself says players changed it (HL!Play), and
\* the replay need not guess when. Before publishing, it reads the
\* realm's newest snapshot and builds on that. Under a live lease the newest
\* is the host's base, or its own snapshot whose answer was lost; either
\* way the world here holds it.
PublishOn(h, id, parent) ==
    \* Awake, but maybe offline: then the request fails at once, and the
    \* listing before it came back just before the connection dropped.
    /\ st[h].phase \in {"running", "flushing"} /\ st[h].awake /\ Fresh(h)
    /\ now >= st[h].loadAt
    /\ ~st[h].publishing
    /\ parent = HL!Newest
    /\ id[1] = st[h].gen /\ id[2] > st[h].seq /\ ~HL!Newer(st[h].gen)
    /\ HL!Send([HL!Request("snap", h, st[h].gen) EXCEPT !.id = id, !.parent = parent])
    /\ st' = [st EXCEPT ![h].seq = id[2], ![h].dirty = FALSE,
                        ![h].publishing = TRUE, ![h].base = parent,
                        ![h].mine = @ \cup {id}]
    /\ UNCHANGED <<now, locks, hb, snaps, forked>>

Sends(kind, h, g) == \E m \in msgs' : m.kind = kind /\ m.from = h /\ m.gen = g /\ m \notin msgs

Do(e) ==
    LET h == e.host
        g == e.gen
    IN CASE e.action = "Take" ->
              \/ HL!Take(h) /\ Sends("lock", h, g)
              \/ Doomed(h, "idle", "taking", g)
              \/ Offline(h, "idle", "taking", g)
         [] e.action = "Retake" ->
              \/ HL!Retake(h) /\ Sends("lock", h, g)
              \/ Doomed(h, "fenced", "retaking", g)
              \/ Offline(h, "fenced", "retaking", g)
         [] e.action = "RetakeHeld" ->
              \/ HL!Retake(h) /\ st'[h].phase = "idle"
              \* Listed just before the connection dropped.
              \/ /\ st[h].phase = "fenced" /\ ~HL!Ready(h) /\ HL!Highest /= st[h].gen
                 /\ st' = [st EXCEPT ![h].phase = "idle", ![h].dirty = FALSE]
                 /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>
         [] e.action = "Took" ->
              /\ Landed("lock", h, g)
              /\ locks[g] = h /\ st[h].gen = g
              \* "fenced": the host slept with the answer on its way, and
              \* the model fenced it as it woke; the code fences next.
              /\ st[h].phase \in {"loading", "flushing", "fenced"}
         [] e.action = "Refused" ->
              /\ Landed("lock", h, g)
              /\ locks[g] /= h /\ st[h].phase = "idle"
         \* No answer: the request never landed, or it landed and its answer
         \* was lost. Either way the code gives up on the lock without
         \* letting go, as a crash does; one that landed goes stale.
         [] e.action = "LockDropped" ->
              \/ \E m \in Pending("lock", h, g) : HL!Drop(m)
              \/ /\ Pending("lock", h, g) = {}
                 /\ \/ st[h].phase = "loading" /\ st[h].gen = g /\ HL!Crash(h)
                    \* Taking back after fencing: the code stays fenced with
                    \* the lock it had, and tries again.
                    \/ /\ st[h].phase = "flushing" /\ st[h].gen = g
                       /\ st' = [st EXCEPT ![h].phase = "fenced", ![h].gen = g - 1]
                       /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>
                    \* Someone else had the number.
                    \/ st[h].phase = "idle" /\ locks[g] /= h /\ UNCHANGED model
                    \/ /\ st[h].phase = "idle" /\ locks[g] /= h /\ st[h].gen = g - 1
                       /\ st' = [st EXCEPT ![h].phase = "fenced"]
                       /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>
                    \* Taking back, and the request was lost: the model
                    \* fenced the host again when it was lost.
                    \/ st[h].phase = "fenced" /\ st[h].gen /= g /\ UNCHANGED model
                    \* It landed, and the host fenced on waking before it
                    \* heard. Taking back, it stays fenced with the lock it
                    \* had; taking anew, it gives up, as a crash does.
                    \/ /\ st[h].phase = "fenced" /\ st[h].gen = g
                       /\ \/ /\ st' = [st EXCEPT ![h].gen = g - 1]
                             /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>
                          \/ HL!Crash(h)
         \* The code gives up on a lock it holds without letting go, as a
         \* crash does.
         [] e.action \in {"GaveUp", "Crash"} ->
              \/ HL!Crash(h)
              \* Not hosting yet, as far as the model can tell.
              \/ st[h].phase = "idle" /\ UNCHANGED model
         \* HL!Load, but the host may be offline: the realm was read just
         \* before the connection dropped, and starting the server needs no
         \* network.
         [] e.action = "Load" ->
              /\ HL!Newest = e.snap
              /\ st[h].phase = "loading" /\ st[h].awake /\ Fresh(h)
              /\ now >= st[h].loadAt
              /\ st' = [st EXCEPT ![h].phase = "running", ![h].base = HL!Newest,
                                  ![h].dirty = FALSE, ![h].mine = {}]
              /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>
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
         [] e.action = "Publish" -> PublishOn(h, e.snap, e.parent)
         [] e.action = "Published" ->
              Landed("snap", h, g)
         \* The name was taken: an earlier try of the same snapshot landed.
         [] e.action = "PublishTaken" ->
              Landed("snap", h, g)
         \* If it landed, the code cannot know: it uploads the world again.
         [] e.action = "PublishDropped" ->
              \/ \E m \in Pending("snap", h, g) : HL!Drop(m)
              \/ /\ Pending("snap", h, g) = {}
                 /\ st' = [st EXCEPT ![h].dirty = TRUE, ![h].publishing = FALSE]
                 /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>
         [] e.action = "Stop" ->
              HL!Stop(h)
         [] e.action = "Release" ->
              \/ ReleaseOn(h) /\ Sends("release", h, g)
              \* Asked to stop before the server started: nothing was played,
              \* so there is nothing to upload first.
              \/ /\ st[h].phase = "loading" /\ HL!Ready(h) /\ Fresh(h)
                 /\ ~st[h].beating /\ now >= st[h].loadAt /\ ~HL!Newer(g)
                 /\ HL!Send(HL!Request("release", h, g))
                 /\ st' = [st EXCEPT ![h].phase = "idle"]
                 /\ UNCHANGED <<now, locks, hb, snaps, forked>>
         [] e.action = "ReleaseLost" ->
              ReleaseOn(h) /\ HL!Newer(st[h].gen)
         [] e.action = "Released" ->
              Landed("release", h, g)
         \* The code fences when the lease it knows of runs out. That can be
         \* before the model's does: a heartbeat may have landed that the
         \* code has not heard of yet. Fencing early is always safe.
         [] e.action = "SelfFence" ->
              \/ /\ st[h].phase \in HL!Leased /\ st[h].awake
                 /\ now - known[h] >= TraceFence - 1
                 /\ st' = [st EXCEPT ![h].phase = "fenced", ![h].beating = FALSE,
                                     ![h].publishing = FALSE,
                                     ![h].dirty = @ \/ st[h].publishing]
                 /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>
              \* Noticed twice: by the heartbeat and by an upload.
              \/ st[h].phase \in {"fenced", "retaking"} /\ UNCHANGED model
         \* The code also writes the heartbeat to say what the server is
         \* doing. The model leaves this out: it could only make the lock
         \* look fresher, so leaving it out lets the model allow more, never
         \* less, and the lease still counts from the last heartbeat.
         [] e.action = "Said" -> UNCHANGED model
         [] e.action = "Sleep" -> HL!Sleep(h)
         [] e.action = "Wake" -> HL!Wake(h)
         [] e.action = "Disconnect" -> HL!Disconnect(h)
         [] e.action = "Reconnect" -> HL!Reconnect(h)
         [] e.action \in DOMAIN StoreKind -> Store(e)
         [] OTHER -> FALSE

\* What a step tells its host about its lease: a lock taken, or a heartbeat
\* that landed. Either landed already, so the model's lastOk holds it.
Heard(e) ==
    IF e.action \in {"Took", "BeatOk"}
    THEN [known EXCEPT ![e.host] = st[e.host].lastOk]
    ELSE known

\* Prints how far the replay got, the first time it gets there.
Reached(n) ==
    IF n > TLCGet(1) THEN TLCSet(1, n) /\ PrintT(<<"matched", n, Trace[n].action, Trace[n].host>>)
    ELSE TRUE

Replay ==
    /\ i < Len(Trace)
    /\ now = Next1.at
    /\ Do(Next1)
    /\ i' = i + 1
    /\ known' = Heard(Next1)
    /\ Reached(i + 1)

Next ==
    \/ Replay
    \/ i < Len(Trace) /\ TimeTo(Next1.at)
    \/ i < Len(Trace) /\ Unseen /\ UNCHANGED <<i, known>>

Spec == Init /\ TLCSet(1, 0) /\ [][Next]_<<model, i, known>>

\* Violated once the whole trace is replayed: the good outcome.
Unfinished == i < Len(Trace)

OneServer == HL!OneServer
NoFork == HL!NoFork
=============================================================================
