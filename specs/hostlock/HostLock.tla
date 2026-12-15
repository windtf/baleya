------------------------------ MODULE HostLock ------------------------------
(***************************************************************************)
(* The realm host lock, as docs/HOSTLOCK.md describes it and               *)
(* crates/core/src/realm/hostlock.rs, snapshot.rs and host.rs build it.    *)
(*                                                                         *)
(* Several computers ("hosts") share one realm in OneDrive. Each can take  *)
(* the lock, run the server, publish snapshots of the world, and let go.   *)
(* Any of them can crash, sleep, or lose its connection at any moment,     *)
(* and OneDrive can apply a request late or never.                         *)
(*                                                                         *)
(* Two promises are checked:                                               *)
(*   OneServer  At most one server serves players at a time.               *)
(*   NoFork     A snapshot that becomes the realm's newest is built on     *)
(*              the snapshot that was newest before it, so no player's     *)
(*              published work is ever silently left behind.               *)
(*                                                                         *)
(* Two fixes can be switched on. SelfFencing: a host that has gone Fence   *)
(* ticks without a confirmed heartbeat stops its server, and takes a new   *)
(* lock before it uploads again. SettleOwn: a host taking back its own     *)
(* live lock (after a crash) waits out MaxDelay before reading the world.  *)
(* With both off, the model is Baleya before the fixes, and TLC finds     *)
(* both promises broken.                                                   *)
(*                                                                         *)
(* Time is counted in ticks of OneDrive's clock. A heartbeat is due every  *)
(* tick; a lock is stale after Stale ticks without one. Time has no bound: *)
(* every rule looks only at how old things are, never at the clock itself, *)
(* so View (below) counts two states as one when all ages match, with ages *)
(* past every threshold counted alike. That keeps the states finite and    *)
(* the check exact.                                                        *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS
    Hosts,        \* the computers
    Stale,        \* a lock is free once its heartbeat is older than this
    Fence,        \* a host stops serving once its lease is this old
    MaxDelay,     \* OneDrive applies a request at most this long after it is sent
    MaxGen,       \* bounds the model: the last lock number
    MaxSeq,       \* bounds the model: snapshots per lock
    SelfFencing,  \* TRUE: a host stops serving when its lease runs out
    SettleOwn     \* TRUE: taking back its own live lock, a host waits for
                  \* its old uploads to land before it reads the world

Nobody == "nobody"
First == <<0, 0>>                  \* the snapshot the realm was published with
Gens == 1..MaxGen
Ids == ({0} \X {0}) \cup (Gens \X (1..MaxSeq))

VARIABLES
    now,        \* OneDrive's clock
    locks,      \* locks[g]: who created lock g, or Nobody
    hb,         \* hb[g]: when lock g's heartbeat last changed, and if it was released
    snaps,      \* snapshots: [id, parent]
    msgs,       \* requests on their way to OneDrive
    st,         \* each host
    forked      \* history: a snapshot became newest without being built on the one before

vars == <<now, locks, hb, snaps, msgs, st, forked>>

(***************************************************************************)
(* What the store says.                                                    *)
(***************************************************************************)
Taken == {g \in Gens : locks[g] /= Nobody}
Highest == IF Taken = {} THEN 0 ELSE CHOOSE g \in Taken : \A h \in Taken : h <= g
Newer(g) == \E n \in Taken : n > g

Before(a, b) == a[1] < b[1] \/ (a[1] = b[1] /\ a[2] < b[2])
SnapIds == {s.id : s \in snaps} \cup {First}
Newest == CHOOSE m \in SnapIds : \A n \in SnapIds : ~Before(m, n)

\* Who may take a new lock now: rule 4, plus "a computer may always take
\* back its own lock" (hostlock::take).
Free(h) ==
    IF Highest = 0 THEN TRUE
    ELSE \/ hb[Highest].released
         \/ now - hb[Highest].at > Stale
         \/ locks[Highest] = h

(***************************************************************************)
(* Each host.                                                              *)
(*   idle       not hosting                                                *)
(*   taking     asked OneDrive for a new lock                              *)
(*   loading    holds a lock, downloading the newest snapshot              *)
(*   running    holds a lock, the server serves players                    *)
(*   flushing   holds a lock, the server stopped; uploading, then letting go *)
(*   fenced     the lease ran out: the server stopped, its world kept here *)
(*   retaking   fenced, and asked OneDrive for a new lock                  *)
(* lastOk is when the newest confirmed heartbeat (or lock) was sent: the   *)
(* lease runs from there, on the host's own clock.                         *)
(* takeBack: the host is taking back its own lock, which was neither       *)
(* stale nor released. It may have crashed with an upload on its way, so   *)
(* it waits until loadAt, past the time any such upload could still land, *)
(* before it reads the newest snapshot.                                    *)
(***************************************************************************)
Phases == {"idle", "taking", "loading", "running", "flushing", "fenced", "retaking"}
Leased == {"loading", "running", "flushing"}

Init ==
    /\ now = 0
    /\ locks = [g \in Gens |-> Nobody]
    /\ hb = [g \in Gens |-> [at |-> 0, released |-> FALSE]]
    /\ snaps = {}
    /\ msgs = {}
    /\ st = [h \in Hosts |-> [phase |-> "idle", gen |-> 0, seq |-> 0,
                              base |-> First, dirty |-> FALSE, lastOk |-> 0,
                              awake |-> TRUE, online |-> TRUE,
                              beating |-> FALSE, publishing |-> FALSE,
                              takeBack |-> FALSE, loadAt |-> 0, mine |-> {}]]
    /\ forked = FALSE

Serving(h) == st[h].phase = "running" /\ st[h].awake
Ready(h) == st[h].awake /\ st[h].online
Fresh(h) == ~SelfFencing \/ now - st[h].lastOk < Fence

Send(m) == msgs' = msgs \cup {m}
Request(kind, h, g) ==
    [kind |-> kind, from |-> h, gen |-> g, sent |-> now, id |-> First, parent |-> First]

\* The host learns that someone took over: it kills its server at once
\* and drops its world (Ended::Lost, UploadError::LockLost).
Lost(h) == [st EXCEPT ![h].phase = "idle", ![h].dirty = FALSE,
                      ![h].beating = FALSE, ![h].publishing = FALSE]

(***************************************************************************)
(* Host steps.                                                             *)
(***************************************************************************)
\* Our own lock, neither stale nor released.
OwnLive(h) ==
    /\ Highest > 0 /\ locks[Highest] = h
    /\ ~hb[Highest].released /\ now - hb[Highest].at <= Stale

Take(h) ==
    /\ st[h].phase = "idle" /\ Ready(h)
    /\ Highest < MaxGen /\ Free(h)
    /\ Send(Request("lock", h, Highest + 1))
    /\ st' = [st EXCEPT ![h].phase = "taking",
                        ![h].takeBack = (SettleOwn /\ OwnLive(h))]
    /\ UNCHANGED <<now, locks, hb, snaps, forked>>

\* host::start downloads the newest snapshot once it holds the lock.
Load(h) ==
    /\ st[h].phase = "loading" /\ Ready(h) /\ Fresh(h)
    /\ now >= st[h].loadAt
    /\ st' = [st EXCEPT ![h].phase = "running", ![h].base = Newest,
                        ![h].dirty = FALSE, ![h].mine = {}]
    /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>

\* Players change the world.
Play(h) ==
    /\ Serving(h) /\ ~st[h].dirty
    /\ st' = [st EXCEPT ![h].dirty = TRUE]
    /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>

\* HostLock::beat: check for a newer lock, then rewrite the heartbeat.
Beat(h) ==
    /\ st[h].phase \in Leased /\ Ready(h) /\ ~st[h].beating
    /\ IF Newer(st[h].gen)
       THEN st' = Lost(h) /\ UNCHANGED msgs
       ELSE /\ Send(Request("beat", h, st[h].gen))
            /\ st' = [st EXCEPT ![h].beating = TRUE]
    /\ UNCHANGED <<now, locks, hb, snaps, forked>>

\* What the world here holds: the snapshot it loaded, and every one it
\* published since, whether or not it heard that it landed.
Holds(h, id) == id = st[h].base \/ id \in st[h].mine

\* snapshot::upload: check for a newer lock, read the newest snapshot, then
\* publish a snapshot built on it, if the world here holds it. Under a live
\* lease it always does; if not, the snapshot builds on the host's base,
\* and NoFork says so.
Publish(h) ==
    /\ st[h].phase \in {"running", "flushing"} /\ Ready(h) /\ Fresh(h)
    /\ st[h].dirty /\ ~st[h].publishing /\ st[h].seq < MaxSeq /\ now >= st[h].loadAt
    /\ IF Newer(st[h].gen)
       THEN st' = Lost(h) /\ UNCHANGED msgs
       ELSE LET id == <<st[h].gen, st[h].seq + 1>>
                parent == IF Holds(h, Newest) THEN Newest ELSE st[h].base
            IN /\ Send([Request("snap", h, st[h].gen) EXCEPT !.id = id, !.parent = parent])
               /\ st' = [st EXCEPT ![h].seq = @ + 1, ![h].dirty = FALSE,
                                   ![h].publishing = TRUE, ![h].mine = @ \cup {id}]
    /\ UNCHANGED <<now, locks, hb, snaps, forked>>

\* The player clicks Stop: the server stops; the world is uploaded next.
Stop(h) ==
    /\ Serving(h)
    /\ st' = [st EXCEPT ![h].phase = "flushing"]
    /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>

\* Lease::release: after the last upload, stop beating, then let go.
Release(h) ==
    /\ st[h].phase = "flushing" /\ Ready(h) /\ Fresh(h)
    /\ ~st[h].dirty /\ ~st[h].publishing /\ ~st[h].beating /\ now >= st[h].loadAt
    /\ IF Newer(st[h].gen)
       THEN UNCHANGED msgs
       ELSE Send(Request("release", h, st[h].gen))
    /\ st' = [st EXCEPT ![h].phase = "idle"]
    /\ UNCHANGED <<now, locks, hb, snaps, forked>>

\* The fix. The lease is Fence ticks old: stop the server, keep the world.
SelfFence(h) ==
    /\ SelfFencing /\ st[h].phase \in Leased /\ st[h].awake
    /\ now - st[h].lastOk >= Fence
    \* Heartbeats and snapshots are kept per lock: one still on its way no
    \* longer counts. A snapshot not yet confirmed may not have landed, so
    \* the world counts as changed.
    /\ st' = [st EXCEPT ![h].phase = "fenced", ![h].beating = FALSE,
                        ![h].publishing = FALSE,
                        ![h].dirty = @ \/ st[h].publishing]
    /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>

\* Back online after fencing. If nobody took a newer lock, take the next
\* one, so the saved world can be uploaded under a lock nobody else can
\* also be taking. Otherwise someone else hosts: keep the world aside.
Retake(h) ==
    /\ st[h].phase = "fenced" /\ Ready(h)
    /\ IF Highest = st[h].gen /\ Highest < MaxGen
       THEN /\ Send(Request("lock", h, Highest + 1))
            /\ st' = [st EXCEPT ![h].phase = "retaking"]
       ELSE /\ st' = [st EXCEPT ![h].phase = "idle", ![h].dirty = FALSE]
            /\ UNCHANGED msgs
    /\ UNCHANGED <<now, locks, hb, snaps, forked>>

(***************************************************************************)
(* The world around the hosts.                                             *)
(***************************************************************************)
Crash(h) ==
    /\ st[h].phase /= "idle"
    /\ st' = [st EXCEPT ![h].phase = "idle", ![h].dirty = FALSE,
                        ![h].beating = FALSE, ![h].publishing = FALSE]
    /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>

Sleep(h) ==
    /\ st[h].awake
    /\ st' = [st EXCEPT ![h].awake = FALSE]
    /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>

\* Waking, the host checks its lease before its server serves again.
Wake(h) ==
    /\ ~st[h].awake
    /\ st' = [st EXCEPT ![h].awake = TRUE,
                        ![h].phase = IF SelfFencing /\ @ \in Leased
                                        /\ now - st[h].lastOk >= Fence
                                     THEN "fenced" ELSE @]
    /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>

Disconnect(h) ==
    /\ st[h].online
    /\ st' = [st EXCEPT ![h].online = FALSE]
    /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>

Reconnect(h) ==
    /\ ~st[h].online
    /\ st' = [st EXCEPT ![h].online = TRUE]
    /\ UNCHANGED <<now, locks, hb, snaps, msgs, forked>>

(***************************************************************************)
(* OneDrive applies a request. The answer reaches the host at once; a      *)
(* slower answer only makes the host more careful.                         *)
(***************************************************************************)
Waiting(h, phase) == st[h].phase = phase

ApplyLock(m) ==
    /\ m.kind = "lock"
    /\ IF locks[m.gen] = Nobody
       THEN /\ locks' = [locks EXCEPT ![m.gen] = m.from]
            /\ hb' = [hb EXCEPT ![m.gen] = [at |-> now, released |-> FALSE]]
            /\ st' = CASE Waiting(m.from, "taking") ->
                            [st EXCEPT ![m.from].phase = "loading", ![m.from].gen = m.gen,
                                       ![m.from].seq = 0, ![m.from].lastOk = m.sent,
                                       ![m.from].loadAt = IF st[m.from].takeBack
                                                          THEN m.sent + MaxDelay + 1
                                                          ELSE 0]
                       \* Snapshots sent before the lease ran out may still
                       \* land: wait for them before uploading again.
                       [] Waiting(m.from, "retaking") ->
                            [st EXCEPT ![m.from].phase = "flushing", ![m.from].gen = m.gen,
                                       ![m.from].seq = 0, ![m.from].lastOk = m.sent,
                                       ![m.from].loadAt = m.sent + MaxDelay + 1]
                       [] OTHER -> st
       ELSE /\ UNCHANGED <<locks, hb>>
            /\ st' = CASE Waiting(m.from, "taking") ->
                            [st EXCEPT ![m.from].phase = "idle"]
                       [] Waiting(m.from, "retaking") ->
                            [st EXCEPT ![m.from].phase = "idle", ![m.from].dirty = FALSE]
                       [] OTHER -> st
    /\ UNCHANGED <<snaps, forked>>

ApplyBeat(m) ==
    /\ m.kind = "beat"
    /\ hb' = [hb EXCEPT ![m.gen].at = now]
    /\ st' = IF st[m.from].gen = m.gen /\ st[m.from].beating
             THEN [st EXCEPT ![m.from].beating = FALSE, ![m.from].lastOk = m.sent]
             ELSE st
    /\ UNCHANGED <<locks, snaps, forked>>

\* Publishing creates a file that must not exist (rule 5). It becomes the
\* realm's newest snapshot only if its name sorts last.
ApplySnap(m) ==
    /\ m.kind = "snap"
    /\ IF m.id \in SnapIds
       THEN UNCHANGED <<snaps, forked>>
       ELSE /\ snaps' = snaps \cup {[id |-> m.id, parent |-> m.parent]}
            /\ forked' = (forked \/ (Before(Newest, m.id) /\ m.parent /= Newest))
    /\ st' = IF st[m.from].gen = m.gen /\ st[m.from].publishing
             THEN [st EXCEPT ![m.from].publishing = FALSE, ![m.from].base = m.id]
             ELSE st
    /\ UNCHANGED <<locks, hb>>

ApplyRelease(m) ==
    /\ m.kind = "release"
    /\ hb' = [hb EXCEPT ![m.gen].released = TRUE]
    /\ UNCHANGED <<locks, snaps, st, forked>>

Apply(m) ==
    /\ m \in msgs
    /\ msgs' = msgs \ {m}
    /\ \/ ApplyLock(m) \/ ApplyBeat(m) \/ ApplySnap(m) \/ ApplyRelease(m)
    /\ UNCHANGED now

\* A request is lost: it never reaches OneDrive. The host gives up on it.
Drop(m) ==
    /\ m \in msgs
    /\ msgs' = msgs \ {m}
    /\ st' = CASE m.kind = "beat" /\ st[m.from].gen = m.gen ->
                    [st EXCEPT ![m.from].beating = FALSE]
               [] m.kind = "snap" /\ st[m.from].gen = m.gen ->
                    [st EXCEPT ![m.from].publishing = FALSE, ![m.from].dirty = TRUE]
               [] m.kind = "lock" /\ Waiting(m.from, "taking") ->
                    [st EXCEPT ![m.from].phase = "idle"]
               [] m.kind = "lock" /\ Waiting(m.from, "retaking") ->
                    [st EXCEPT ![m.from].phase = "fenced"]
               [] OTHER -> st
    /\ UNCHANGED <<now, locks, hb, snaps, forked>>

\* Time passes. Every request still on its way is applied within MaxDelay,
\* and an awake host fences the moment its lease reaches Fence.
Tick ==
    /\ \A m \in msgs : now + 1 - m.sent <= MaxDelay
    /\ \A h \in Hosts : ~(SelfFencing /\ st[h].awake /\ st[h].phase \in Leased
                          /\ now + 1 - st[h].lastOk > Fence)
    /\ now' = now + 1
    /\ UNCHANGED <<locks, hb, snaps, msgs, st, forked>>

Next ==
    \/ Tick
    \/ \E m \in msgs : Apply(m) \/ Drop(m)
    \/ \E h \in Hosts :
        \/ Take(h) \/ Load(h) \/ Play(h) \/ Beat(h) \/ Publish(h) \/ Stop(h)
        \/ Release(h) \/ SelfFence(h) \/ Retake(h)
        \/ Crash(h) \/ Sleep(h) \/ Wake(h) \/ Disconnect(h) \/ Reconnect(h)

Spec == Init /\ [][Next]_vars

(***************************************************************************)
(* The promises.                                                           *)
(***************************************************************************)
TypeOK ==
    /\ now \in Nat
    /\ \A h \in Hosts : st[h].phase \in Phases
    /\ \A s \in snaps : s.id \in Ids /\ s.parent \in Ids

OneServer == Cardinality({h \in Hosts : Serving(h)}) <= 1

NoFork == ~forked

\* Each lock number has one taker, and numbers only grow (rules 1 and 2):
\* true by construction, checked as a guard against mistakes in this model.
LocksOnce == \A g \in Taken : \A n \in 1..(g - 1) : n \in Taken

\* The hosts are interchangeable, which lets TLC check far fewer states.
Symmetry == Permutations(Hosts)

\* How TLC tells states apart. Only what some rule can still read counts:
\*  - ages, not times, and an age past the largest threshold a rule compares
\*    it with counts the same as any older one;
\*  - only the newest lock's heartbeat, and only the newest snapshot (names
\*    never repeat: each lock has one holder, who numbers upward);
\*  - of what a host's world holds, only whether it holds the newest: the
\*    newest only moves forward, so an older one never becomes it again;
\*  - nothing of what an idle host last held, and a settling wait only
\*    while it lasts.
Age(t, cap) == IF now - t > cap THEN cap + 1 ELSE now - t
Seen(h) ==
    LET s == st[h] IN
    IF s.phase = "idle"
    THEN [awake |-> s.awake, online |-> s.online, beating |-> s.beating]
    ELSE [phase |-> s.phase, gen |-> s.gen, seq |-> s.seq,
          holdsNewest |-> Holds(h, Newest), dirty |-> s.dirty,
          lastOk |-> Age(s.lastOk, Fence), awake |-> s.awake, online |-> s.online,
          beating |-> s.beating, publishing |-> s.publishing,
          wait |-> IF s.loadAt > now THEN s.loadAt - now ELSE 0]
View ==
    << locks,
       IF Highest = 0 THEN <<>> ELSE <<hb[Highest].released, Age(hb[Highest].at, Stale)>>,
       Newest,
       {[kind |-> m.kind, from |-> m.from, gen |-> m.gen, age |-> now - m.sent,
         id |-> m.id, onNewest |-> m.parent = Newest] : m \in msgs},
       [h \in Hosts |-> Seen(h)],
       forked >>
=============================================================================
