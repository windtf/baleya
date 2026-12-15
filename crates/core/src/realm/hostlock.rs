//! Who is hosting a realm: a lock in the realm's OneDrive folder that only
//! one computer can hold.
//!
//! OneDrive's one reliable "only one of you wins" operation is creating a
//! file that must not exist yet (`conflictBehavior=fail`). Overwriting with
//! `If-Match` is not reliable: in tests two writers both won 5 races in 20.
//! So nothing contested is ever overwritten:
//!
//! ```text
//! <realm>/locks/000043.json       created once by the host that took the lock
//! <realm>/heartbeat/000043.json   written only by that host, every 30 s
//! ```
//!
//! The highest lock number is the current one. To take the lock, a host
//! creates the next number; if two try at once, one gets "already exists".
//! A lock may be taken over when its heartbeat says "released", or has not
//! been refreshed for two minutes. Age is measured on OneDrive's clock, not
//! the players' computers' clocks.

use crate::ids::{AccountId, Generation, TunnelHost};
use crate::realm::store::{Entry, SharedStore};
use crate::realm::trace::{self, About};
use crate::remote::RemoteError;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

const LOCKS: &str = "locks";
const HEARTBEATS: &str = "heartbeat";

/// Timing. The defaults suit real use; tests shorten them.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How often the host refreshes its heartbeat.
    pub beat_every: Duration,
    /// A heartbeat older than this means the host is gone.
    pub stale_after: Duration,
    /// The longest OneDrive may take to carry out a request once it is
    /// sent. The design rests on it: a host that cannot confirm its lease
    /// stops this long before others may take over, so its last requests
    /// land first. See docs/HOSTLOCK.md and specs/hostlock.
    pub max_delay: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            beat_every: Duration::from_secs(30),
            stale_after: Duration::from_secs(120),
            max_delay: Duration::from_secs(30),
        }
    }
}

impl Timing {
    /// How old a lease may get before its host stops serving: early enough
    /// that whatever it sent last lands before anyone may take over.
    pub fn expires_after(&self) -> Duration {
        self.stale_after.saturating_sub(self.max_delay)
    }

    /// How long a host taking back its own live lock waits before it reads
    /// the realm: past the time any upload from before a crash could land.
    pub fn settle(&self) -> Duration {
        self.max_delay + self.max_delay / 6
    }

    /// How often a host looks at its lease's age: often enough to stop
    /// serving within a second of the lease running out.
    pub fn watch_every(&self) -> Duration {
        (self.expires_after() / 20).clamp(Duration::from_millis(10), Duration::from_secs(1))
    }
}

/// Who is asking to host: the signed-in account and this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Me {
    pub account: AccountId,
    /// The name shown to other players.
    pub name: String,
    /// This Baleya install; see [`machine_id`].
    pub machine: String,
}

/// Who took a lock. Written once, when the lock is taken.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockInfo {
    pub generation: Generation,
    pub account: AccountId,
    /// The name shown to other players.
    pub name: String,
    /// One per Baleya install, so a host that crashed can take its own lock
    /// back at once instead of waiting for it to go stale.
    pub machine: String,
}

/// What the host is doing. A realm is running only with a tunnel, since
/// without one nobody else could join it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostState {
    /// Downloading the realm, starting the server, or waiting for the
    /// tunnel.
    Starting,
    /// Friends join through `tunnel`.
    Running { tunnel: TunnelHost },
    /// Stopped; uploading the world before letting go.
    Saving,
    /// Done; anyone may host now.
    Released,
}

/// Written by the host every few seconds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "WireHeartbeat", from = "WireHeartbeat")]
pub struct Heartbeat {
    pub generation: Generation,
    pub state: HostState,
}

/// A heartbeat as stored, the same since Baleya 0.2.0. Its four fields
/// allow mixes that mean nothing ("running" with no tunnel, "released" yet
/// running, a tunnel that is not a quick tunnel); reading one turns it into
/// the closest [`HostState`]. A host that names no usable tunnel cannot be
/// joined yet, so it reads as starting.
#[derive(Serialize, Deserialize)]
struct WireHeartbeat {
    generation: Generation,
    state: WireState,
    tunnel: Option<String>,
    released: bool,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum WireState {
    Starting,
    Running,
    Saving,
}

impl From<Heartbeat> for WireHeartbeat {
    fn from(beat: Heartbeat) -> Self {
        let (state, tunnel, released) = match beat.state {
            HostState::Starting => (WireState::Starting, None, false),
            HostState::Running { tunnel } => (WireState::Running, Some(tunnel.to_string()), false),
            HostState::Saving => (WireState::Saving, None, false),
            HostState::Released => (WireState::Saving, None, true),
        };
        Self {
            generation: beat.generation,
            state,
            tunnel,
            released,
        }
    }
}

impl From<WireHeartbeat> for Heartbeat {
    fn from(wire: WireHeartbeat) -> Self {
        let state = match (wire.released, wire.state, wire.tunnel) {
            (true, ..) => HostState::Released,
            (false, WireState::Running, Some(tunnel)) => match TunnelHost::parse(&tunnel) {
                Some(tunnel) => HostState::Running { tunnel },
                None => {
                    tracing::warn!("a heartbeat names {tunnel:?}, which is not a quick tunnel");
                    HostState::Starting
                }
            },
            (false, WireState::Saving, _) => HostState::Saving,
            (false, _, _) => HostState::Starting,
        };
        Self {
            generation: wire.generation,
            state,
        }
    }
}

/// Who holds a realm's lock right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Holder {
    /// Nobody: never hosted, released, or the host went quiet.
    Nobody { last: Option<LockInfo> },
    /// Someone is hosting (or starting, or saving).
    Host {
        lock: LockInfo,
        heartbeat: Option<Heartbeat>,
    },
}

/// Reads who holds the lock of a realm.
pub async fn holder(store: &SharedStore, timing: Timing) -> Result<Holder> {
    Ok(read_holder(store, timing).await?.0)
}

/// The result of trying to host.
pub enum Take {
    /// You hold the lock, and its heartbeat already runs. See [`Lease`].
    Taken(Lease),
    /// Someone else is hosting.
    Held {
        lock: LockInfo,
        heartbeat: Option<Heartbeat>,
    },
}

/// Tries to take a realm's lock for this computer.
///
/// A computer may always take back its own lock, as after a crash. If that
/// lock was still live, an upload sent just before the crash may still be
/// on its way; so this waits until any such upload has landed
/// ([`Timing::settle`]) before handing over the lease, and nothing reads
/// the realm too early.
pub async fn take(store: &SharedStore, me: &Me, timing: Timing) -> Result<Take> {
    for _ in 0..3 {
        let (holder, highest) = read_holder(store, timing).await?;
        let mut taking_back = false;
        if let Holder::Host { lock, heartbeat } = holder {
            // Our own lock from before a crash: take it back.
            let ours = lock.machine == me.machine && lock.account == me.account;
            if !ours {
                return Ok(Take::Held { lock, heartbeat });
            }
            taking_back = true;
        }
        trace::step("Take", &me.machine, About::lock(highest.next()));
        let Some(lease) = create(store, me, timing, highest.next()).await? else {
            // Someone took this number a moment ago; look again.
            continue;
        };
        if taking_back {
            tokio::time::sleep(timing.settle()).await;
        }
        return Ok(Take::Taken(lease));
    }
    anyhow::bail!("others kept taking the lock at the same moment; try again")
}

/// Takes the next lock after a lease expired ([`Ended::Expired`]), so the
/// world kept on this computer can be uploaded. Only if nobody took a lock
/// since `expired`: if someone did, they may have published a newer world,
/// and this one must not be uploaded over it. Then the answer is
/// [`Take::Held`] with their lock.
pub async fn retake(
    store: &SharedStore,
    me: &Me,
    timing: Timing,
    expired: Generation,
) -> Result<Take> {
    let locks = store.list(LOCKS).await?;
    let (newest, entry) = highest(&locks).context("the realm's locks are gone")?;
    if newest != expired {
        trace::step("RetakeHeld", &me.machine, About::lock(newest));
        let lock = read_lock(store, newest, &entry).await;
        return Ok(Take::Held {
            lock,
            heartbeat: None,
        });
    }
    trace::step("Retake", &me.machine, About::lock(newest.next()));
    match create(store, me, timing, newest.next()).await? {
        Some(lease) => {
            // Uploads sent before the lease expired may still land.
            tokio::time::sleep(timing.settle()).await;
            Ok(Take::Taken(lease))
        }
        None => {
            let locks = store.list(LOCKS).await?;
            let (newest, entry) = highest(&locks).context("the realm's locks are gone")?;
            Ok(Take::Held {
                lock: read_lock(store, newest, &entry).await,
                heartbeat: None,
            })
        }
    }
}

/// Creates lock `generation` and starts its lease. `None` if that number
/// was already taken.
async fn create(
    store: &SharedStore,
    me: &Me,
    timing: Timing,
    generation: Generation,
) -> Result<Option<Lease>> {
    let info = LockInfo {
        generation,
        account: me.account.clone(),
        name: me.name.clone(),
        machine: me.machine.clone(),
    };
    // The lease counts from when the request leaves, not when it lands.
    let sent = Confirmed::now();
    let about = About::lock(generation);
    let created = match store
        .create_new(
            &lock_path(LOCKS, generation),
            serde_json::to_vec_pretty(&info)?,
        )
        .await
    {
        Ok(created) => created,
        Err(error) => {
            trace::step("LockDropped", &me.machine, about);
            return Err(error.into());
        }
    };
    if !created {
        trace::step("Refused", &me.machine, about);
        return Ok(None);
    }
    trace::step("Took", &me.machine, about);
    let lock = Arc::new(HostLock {
        store: store.clone(),
        info,
        timing,
        heartbeat: Mutex::new(Heartbeat {
            generation,
            state: HostState::Starting,
        }),
        confirmed: sent,
    });
    if let Err(error) = lock.write_heartbeat().await {
        // The lock is ours, but nothing keeps it: it goes stale as after
        // a crash.
        trace::step("GaveUp", &me.machine, about);
        return Err(error);
    }
    lock.clean_up_older();
    Ok(Some(Lease::start(lock)))
}

/// When this computer last knew the lock was its own: the moment its newest
/// confirmed heartbeat was sent. Its age is read on two clocks and the
/// larger wins: the steady clock ignores changes to the time of day, but on
/// some systems stops while the computer sleeps; the wall clock keeps going.
struct Confirmed(std::sync::Mutex<(std::time::Instant, std::time::SystemTime)>);

impl Confirmed {
    fn now() -> Self {
        Self(std::sync::Mutex::new(Self::stamp()))
    }

    fn stamp() -> (std::time::Instant, std::time::SystemTime) {
        (std::time::Instant::now(), std::time::SystemTime::now())
    }

    fn set(&self, sent: (std::time::Instant, std::time::SystemTime)) {
        let mut at = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if sent.0 > at.0 {
            *at = sent;
        }
    }

    fn age(&self) -> Duration {
        let (steady, wall) = *self.0.lock().unwrap_or_else(|e| e.into_inner());
        let by_wall = std::time::SystemTime::now()
            .duration_since(wall)
            .unwrap_or_default();
        steady.elapsed().max(by_wall)
    }
}

/// The only way to hold a realm's lock. While a lease lives, its heartbeat
/// runs in the background, so the lock never goes stale while this computer
/// hosts. It ends in one of two ways:
///
/// - [`Lease::release`]: let go, so anyone may host at once.
/// - Dropping it (or [`Lease::abandon`]): stop the heartbeat without letting
///   go. Others wait until the lock goes stale, two minutes, and this
///   computer can take it straight back. This is what an error or a panic
///   does, so a failure never leaves a realm locked for good.
pub struct Lease {
    lock: Arc<HostLock>,
    stop: tokio::sync::watch::Sender<bool>,
    beats: tokio::task::JoinHandle<Beat>,
    ended: Option<Ended>,
}

/// Why a lease's heartbeat stopped by itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ended {
    /// Someone took the lock over (this computer was quiet too long).
    /// Stop hosting at once, and upload nothing.
    Lost(LockInfo),
    /// This computer could not confirm the lock for
    /// [`Timing::expires_after`], so others may take over soon. Stop
    /// serving at once and keep the world; upload it only under a new lock
    /// ([`retake`]).
    Expired,
    /// The heartbeat task failed.
    Failed,
}

/// How a lease ended when this computer let go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Released {
    /// Anyone may host now.
    Released,
    /// Someone had already taken over; nothing was released.
    Lost(LockInfo),
}

impl Lease {
    fn start(lock: Arc<HostLock>) -> Self {
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let beats = tokio::spawn(lock.clone().keep_alive(stopped));
        Self {
            lock,
            stop,
            beats,
            ended: None,
        }
    }

    /// The lock, shared, for code that reports or uploads while the lease
    /// lives. Holding it does not keep the lock: only the lease does.
    pub fn shared(&self) -> Arc<HostLock> {
        self.lock.clone()
    }

    /// Finishes only when the heartbeat stops by itself. Safe to use in
    /// `select!`, and to call again: it gives the same answer.
    pub async fn ended(&mut self) -> Ended {
        if let Some(ended) = &self.ended {
            return ended.clone();
        }
        let ended = match (&mut self.beats).await {
            Ok(Beat::Lost(by)) => Ended::Lost(by),
            Ok(Beat::Expired) => Ended::Expired,
            Ok(Beat::Held) | Err(_) => Ended::Failed,
        };
        self.ended = Some(ended.clone());
        ended
    }

    /// Stops the heartbeat. Says how it ended if it had stopped by itself.
    async fn stop_beating(&mut self) -> Option<Ended> {
        let _ = self.stop.send(true);
        match &self.ended {
            Some(ended) => Some(ended.clone()),
            None => match (&mut self.beats).await {
                Ok(Beat::Lost(by)) => Some(Ended::Lost(by)),
                Ok(Beat::Expired) => Some(Ended::Expired),
                _ => None,
            },
        }
    }

    /// Lets go, so anyone may host at once. Call after the last upload.
    pub async fn release(mut self) -> Result<Released> {
        match self.stop_beating().await {
            Some(Ended::Lost(by)) => return Ok(Released::Lost(by)),
            Some(Ended::Expired) => {
                anyhow::bail!("the lock could not be confirmed in time, so it was not let go")
            }
            _ => {}
        }
        Ok(match self.lock.release().await? {
            Beat::Held => Released::Released,
            Beat::Lost(by) => Released::Lost(by),
            Beat::Expired => {
                anyhow::bail!("the lock could not be confirmed in time, so it was not let go")
            }
        })
    }

    /// Stops the heartbeat without letting go; see [`Lease`]. Returns the
    /// newer lock if someone had taken over.
    pub async fn abandon(mut self) -> Option<LockInfo> {
        match self.stop_beating().await {
            Some(Ended::Lost(by)) => Some(by),
            _ => None,
        }
    }
}

/// A lease is used as its lock: to say what the host is doing, and to
/// upload as its holder.
impl std::ops::Deref for Lease {
    type Target = HostLock;
    fn deref(&self) -> &HostLock {
        &self.lock
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        self.beats.abort();
    }
}

/// A lock this computer holds.
pub struct HostLock {
    store: SharedStore,
    info: LockInfo,
    timing: Timing,
    heartbeat: Mutex<Heartbeat>,
    confirmed: Confirmed,
}

/// Proof that a lease was young enough to act on when this was made. Only
/// [`HostLock::fresh`] makes one. It says nothing about later, so it is
/// made just before the step it allows, which uses it up; from then on the
/// heartbeat watches the lease, and ends it in time ([`Ended::Expired`]).
#[must_use]
pub struct Fresh<'a> {
    lock: &'a HostLock,
}

impl Fresh<'_> {
    pub fn lock(&self) -> &HostLock {
        self.lock
    }
}

/// What a heartbeat found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Beat {
    Held,
    /// Someone took the lock over, so this computer must stop hosting at
    /// once and must not upload. Happens only if this computer went quiet
    /// for longer than `stale_after` (asleep, or offline).
    Lost(LockInfo),
    /// The lock could not be confirmed for [`Timing::expires_after`]: others
    /// may take over soon, so this computer must stop serving, and must not
    /// upload under this lock.
    Expired,
}

impl HostLock {
    pub fn info(&self) -> &LockInfo {
        &self.info
    }

    pub fn generation(&self) -> Generation {
        self.info.generation
    }

    pub fn store(&self) -> &SharedStore {
        &self.store
    }

    /// Whether the lease is too old to act on; see [`Beat::Expired`].
    pub fn expired(&self) -> bool {
        self.confirmed.age() >= self.timing.expires_after()
    }

    /// Proof that the lease is young enough to act on, now; `None` if it
    /// is not. See [`Fresh`].
    pub fn fresh(&self) -> Option<Fresh<'_>> {
        if self.expired() {
            self.step("SelfFence");
            return None;
        }
        Some(Fresh { lock: self })
    }

    /// Refreshes the heartbeat, after checking the lock is still ours.
    async fn beat(&self) -> Result<Beat> {
        if let Some(newer) = self.newer_lock().await? {
            return Ok(Beat::Lost(newer));
        }
        self.write_heartbeat().await?;
        Ok(Beat::Held)
    }

    /// Checks the lock is still ours, and the lease young enough to act
    /// on, without writing.
    /// A newer lock is reported first, since it says who took over.
    pub async fn check(&self) -> Result<Beat> {
        match self.newer_lock().await {
            Ok(Some(newer)) => Ok(Beat::Lost(newer)),
            // Looked at last, closest to whatever the caller does next.
            Ok(None) if self.expired() => Ok(Beat::Expired),
            Ok(None) => Ok(Beat::Held),
            Err(_) if self.expired() => Ok(Beat::Expired),
            Err(error) => Err(error),
        }
    }

    /// Says what the host is doing, at once. To let go, use
    /// [`HostLock::release`].
    pub async fn set_state(&self, state: HostState) -> Result<()> {
        let releasing = state == HostState::Released;
        let sent = std::time::Instant::now();
        self.heartbeat.lock().await.state = state;
        self.write_heartbeat().await?;
        if !releasing {
            trace::step_at(
                sent,
                "Said",
                &self.info.machine,
                About::lock(self.info.generation),
            );
        }
        Ok(())
    }

    fn step(&self, action: &'static str) {
        trace::step(
            action,
            &self.info.machine,
            About::lock(self.info.generation),
        );
    }

    /// Lets go: anyone may host now. Does nothing if someone took over.
    async fn release(&self) -> Result<Beat> {
        if self.expired() {
            self.step("SelfFence");
            return Ok(Beat::Expired);
        }
        if let Some(newer) = self.newer_lock().await? {
            self.step("ReleaseLost");
            return Ok(Beat::Lost(newer));
        }
        self.step("Release");
        self.set_state(HostState::Released).await?;
        self.step("Released");
        Ok(Beat::Held)
    }

    /// Beats every `beat_every` until the lock is lost, `stop` fires, or
    /// OneDrive refuses (then it returns `Held`, which a [`Lease`] reports
    /// as [`Ended::Failed`]). Network errors are retried; if they last past
    /// [`Timing::expires_after`], the lease expires ([`Beat::Expired`])
    /// before anyone else may take the lock.
    async fn keep_alive(self: Arc<Self>, mut stop: tokio::sync::watch::Receiver<bool>) -> Beat {
        let mut tick = tokio::time::interval(self.timing.beat_every);
        tick.tick().await;
        // Looks at the lease's age often, also while a heartbeat request
        // hangs, so an expired lease is noticed within a second, even right
        // after the computer wakes from sleep.
        let mut watch = tokio::time::interval(self.timing.watch_every());
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = watch.tick() => {
                    if self.expired() {
                        self.step("SelfFence");
                        return Beat::Expired;
                    }
                    continue;
                }
                _ = stop.changed() => return Beat::Held,
            }
            let sent = Confirmed::stamp();
            let beat = self.beat();
            tokio::pin!(beat);
            let about = About::lock(self.info.generation);
            let step_sent = |action| trace::step_at(sent.0, action, &self.info.machine, about);
            let result = loop {
                tokio::select! {
                    result = &mut beat => break result,
                    _ = watch.tick() => {
                        if self.expired() {
                            step_sent("Beat");
                            self.step("SelfFence");
                            return Beat::Expired;
                        }
                    }
                    _ = stop.changed() => {
                        step_sent("Beat");
                        self.step("BeatAbandoned");
                        return Beat::Held;
                    }
                }
            };
            match &result {
                Ok(Beat::Held) => {
                    step_sent("Beat");
                    self.step("BeatOk");
                }
                Ok(Beat::Lost(_)) => self.step("Lost"),
                Ok(Beat::Expired) => {}
                Err(_) => {
                    step_sent("Beat");
                    self.step("BeatDropped");
                }
            }
            match result {
                Ok(Beat::Held) => self.confirmed.set(sent),
                Ok(other) => return other,
                // Refused (signed out, or removed from the realm): beating
                // again will not help. The lease ends as failed.
                Err(error) if matches!(RemoteError::find(&error), Some(RemoteError::Denied(_))) => {
                    tracing::warn!("the host lock can no longer be refreshed: {error:#}");
                    return Beat::Held;
                }
                // Out of reach: keep trying. If it lasts past
                // `expires_after`, the lease expires.
                Err(error) => tracing::warn!("could not refresh the host lock: {error:#}"),
            }
        }
    }

    async fn write_heartbeat(&self) -> Result<()> {
        let heartbeat = self.heartbeat.lock().await.clone();
        self.store
            .put(
                &lock_path(HEARTBEATS, self.info.generation),
                serde_json::to_vec_pretty(&heartbeat)?,
            )
            .await
            .context("could not update the host lock")?;
        Ok(())
    }

    /// A lock newer than ours, if someone took over.
    async fn newer_lock(&self) -> Result<Option<LockInfo>> {
        let locks = self.store.list(LOCKS).await?;
        let Some((generation, entry)) = highest(&locks) else {
            return Ok(None);
        };
        if generation <= self.info.generation {
            return Ok(None);
        }
        // A newer lock file is proof enough that someone took over, even
        // if it cannot be read.
        Ok(Some(read_lock(&self.store, generation, &entry).await))
    }

    /// Deletes earlier locks and heartbeats, in the background.
    fn clean_up_older(self: &Arc<Self>) {
        let this = self.clone();
        tokio::spawn(async move {
            for folder in [LOCKS, HEARTBEATS] {
                let Ok(items) = this.store.list(folder).await else {
                    continue;
                };
                for item in items {
                    if Generation::from_file_name(&item.name)
                        .is_some_and(|g| g < this.info.generation)
                    {
                        let _ = this.store.delete(&format!("{folder}/{}", item.name)).await;
                    }
                }
            }
        });
    }
}

/// Who holds the lock, and the highest lock number.
async fn read_holder(store: &SharedStore, timing: Timing) -> Result<(Holder, Generation)> {
    let locks = store.list(LOCKS).await?;
    let Some((generation, lock_entry)) = highest(&locks) else {
        return Ok((Holder::Nobody { last: None }, Generation::NONE));
    };
    let lock = read_lock(store, generation, &lock_entry).await;
    let beat_path = lock_path(HEARTBEATS, generation);
    let (heartbeat, refreshed) = match store.stat(&beat_path).await? {
        Some(entry) => match store.read(&beat_path).await? {
            Some(bytes) => match serde_json::from_slice::<Heartbeat>(&bytes) {
                Ok(heartbeat) => (Some(heartbeat), entry.modified),
                // A damaged heartbeat must not keep the realm locked
                // forever: count it as fresh when written, so it goes
                // stale like any other.
                Err(error) => {
                    tracing::warn!("{beat_path} is damaged: {error}");
                    (None, entry.modified)
                }
            },
            None => (None, lock_entry.modified),
        },
        // Taken a moment ago; its first heartbeat is on the way.
        None => (None, lock_entry.modified),
    };
    let age = store.now().duration_since(refreshed);
    let stale = age > jiff::SignedDuration::try_from(timing.stale_after).unwrap_or_default();
    let released = heartbeat
        .as_ref()
        .is_some_and(|h| h.state == HostState::Released);
    let holder = if stale || released {
        Holder::Nobody { last: Some(lock) }
    } else {
        Holder::Host { lock, heartbeat }
    };
    Ok((holder, generation))
}

/// Reads who took lock `generation`. The lock file says who, but any member
/// could write any name there, so where the store records who created the
/// file, that wins. A lock file that cannot be read still counts as a lock:
/// it is reported as taken by its creator, or by someone unknown.
async fn read_lock(store: &SharedStore, generation: Generation, entry: &Entry) -> LockInfo {
    let path = lock_path(LOCKS, generation);
    let written = match store.read(&path).await {
        Ok(Some(bytes)) => serde_json::from_slice::<LockInfo>(&bytes)
            .map_err(|error| tracing::warn!("{path} is damaged: {error}"))
            .ok(),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!("could not read {path}: {error:#}");
            None
        }
    };
    let mut lock = written.unwrap_or_else(|| LockInfo {
        generation,
        account: AccountId::new("unknown"),
        name: "Someone".into(),
        // Matches no install, so no computer takes it back as its own.
        machine: String::new(),
    });
    lock.generation = generation;
    if let Some(author) = &entry.author {
        lock.account = AccountId::new(&author.id);
        if !author.name.is_empty() {
            lock.name = author.name.clone();
        }
    }
    lock
}

fn lock_path(folder: &str, generation: Generation) -> String {
    format!("{folder}/{}", generation.file_name())
}

fn highest(entries: &[Entry]) -> Option<(Generation, Entry)> {
    entries
        .iter()
        .filter_map(|entry| Some((Generation::from_file_name(&entry.name)?, entry)))
        .max_by_key(|(generation, _)| *generation)
        .map(|(generation, entry)| (generation, entry.clone()))
}

/// A random ID for this Baleya install, made once and kept in
/// `<root>/machine-id`.
pub fn machine_id(dirs: &crate::paths::Dirs) -> Result<String> {
    let file = dirs.root().join("machine-id");
    if let Ok(id) = std::fs::read_to_string(&file) {
        let id = id.trim();
        if !id.is_empty() {
            return Ok(id.to_string());
        }
    }
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the operating system's random source");
    let id = hex::encode(bytes);
    std::fs::create_dir_all(dirs.root())?;
    std::fs::write(&file, &id).with_context(|| format!("could not write {}", file.display()))?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_id_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = crate::paths::Dirs::new(dir.path());
        let id = machine_id(&dirs).unwrap();
        assert_eq!(id.len(), 32);
        assert_eq!(machine_id(&dirs).unwrap(), id);
    }

    /// Heartbeats on OneDrive must read the same in every Baleya version.
    #[test]
    fn heartbeats_read_as_baleya_0_2_0_wrote_them() {
        let read = |text: &str| serde_json::from_str::<Heartbeat>(text).unwrap().state;
        let running =
            r#"{"generation":3,"state":"running","tunnel":"a.trycloudflare.com","released":false}"#;
        assert_eq!(
            read(running),
            HostState::Running {
                tunnel: TunnelHost::parse("a").unwrap()
            }
        );
        let beat = Heartbeat {
            generation: 3.into(),
            state: read(running),
        };
        assert_eq!(serde_json::to_string(&beat).unwrap(), running);
        // Mixes the old format allowed, read as what they mean.
        let no_tunnel = r#"{"generation":3,"state":"running","tunnel":null,"released":false}"#;
        assert_eq!(read(no_tunnel), HostState::Starting);
        let let_go = r#"{"generation":3,"state":"running","tunnel":null,"released":true}"#;
        assert_eq!(read(let_go), HostState::Released);
        // A tunnel that is not a quick tunnel is never joined.
        let elsewhere =
            r#"{"generation":3,"state":"running","tunnel":"evil.example.com","released":false}"#;
        assert_eq!(read(elsewhere), HostState::Starting);
    }

    fn me(machine: &str) -> Me {
        Me {
            account: AccountId::new("acct"),
            name: "Alex".into(),
            machine: machine.into(),
        }
    }

    use crate::realm::store::Result as StoreResult;

    /// A store that, like OneDrive, records who created each file: here
    /// always the same account.
    struct Signed(crate::realm::store::LocalStore);

    #[async_trait::async_trait]
    impl crate::realm::store::Store for Signed {
        fn now(&self) -> jiff::Timestamp {
            self.0.now()
        }
        async fn list(&self, dir: &str) -> StoreResult<Vec<Entry>> {
            let mut entries = self.0.list(dir).await?;
            for entry in &mut entries {
                entry.author = Some(crate::realm::store::Author {
                    id: "A38CE7A03FF8BCC4".into(),
                    name: "Reyne".into(),
                });
            }
            Ok(entries)
        }
        async fn stat(&self, path: &str) -> StoreResult<Option<Entry>> {
            self.0.stat(path).await
        }
        async fn read(&self, path: &str) -> StoreResult<Option<Vec<u8>>> {
            self.0.read(path).await
        }
        async fn create_new(&self, path: &str, bytes: Vec<u8>) -> StoreResult<bool> {
            self.0.create_new(path, bytes).await
        }
        async fn put(&self, path: &str, bytes: Vec<u8>) -> StoreResult<()> {
            self.0.put(path, bytes).await
        }
        async fn upload_new(&self, path: &str, file: &std::path::Path) -> StoreResult<bool> {
            self.0.upload_new(path, file).await
        }
        async fn download(&self, path: &str, to: &std::path::Path) -> StoreResult<()> {
            self.0.download(path, to).await
        }
        async fn delete(&self, path: &str) -> StoreResult<()> {
            self.0.delete(path).await
        }
    }

    #[tokio::test]
    async fn the_host_is_who_the_store_says_not_who_the_lock_says() {
        let dir = tempfile::tempdir().unwrap();
        let store: SharedStore = Arc::new(Signed(crate::realm::store::LocalStore::new(dir.path())));
        let timing = Timing::default();
        let liar = Me {
            account: AccountId::new("b0b"),
            name: "Bob".into(),
            machine: "m1".into(),
        };
        let Take::Taken(_lock) = take(&store, &liar, timing).await.unwrap() else {
            panic!("the realm was free");
        };
        let Holder::Host { lock, .. } = holder(&store, timing).await.unwrap() else {
            panic!("someone hosts");
        };
        assert_eq!(lock.name, "Reyne");
        assert_eq!(lock.account, AccountId::new("A38CE7A03FF8BCC4"));
    }

    #[tokio::test]
    async fn one_host_at_a_time_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let store: SharedStore = Arc::new(crate::realm::store::LocalStore::new(dir.path()));
        let timing = Timing {
            beat_every: Duration::from_millis(100),
            stale_after: Duration::from_secs(2),
            max_delay: Duration::from_millis(300),
        };
        let attempts = (0..10).map(|i| {
            let store = store.clone();
            tokio::spawn(async move { take(&store, &me(&format!("m{i}")), timing).await })
        });
        let mut winners = Vec::new();
        for attempt in futures_util::future::join_all(attempts).await {
            if let Take::Taken(lock) = attempt.unwrap().unwrap() {
                winners.push(lock);
            }
        }
        assert_eq!(winners.len(), 1);
        let first = winners.remove(0);

        // Others are refused; the same computer takes its own lock back.
        assert!(matches!(
            take(&store, &me("other"), timing).await.unwrap(),
            Take::Held { .. }
        ));
        let Take::Taken(again) = take(&store, &me(&first.info().machine), timing)
            .await
            .unwrap()
        else {
            panic!("a computer may take back its own lock");
        };
        assert_eq!(
            first.check().await.unwrap(),
            Beat::Lost(again.info().clone())
        );

        // Released: anyone may host.
        again.release().await.unwrap();
        assert!(matches!(
            holder(&store, timing).await.unwrap(),
            Holder::Nobody { .. }
        ));
        let Take::Taken(quiet) = take(&store, &me("quiet"), timing).await.unwrap() else {
            panic!("a released realm is free");
        };

        // While a lease lives, its heartbeat keeps the lock past
        // `stale_after`.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(matches!(
            take(&store, &me("eager"), timing).await.unwrap(),
            Take::Held { .. }
        ));

        // A host that goes quiet (its lease dropped, as after a crash)
        // loses the lock, and learns so when it looks again.
        let quiet_lock = quiet.shared();
        drop(quiet);
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let Take::Taken(eager) = take(&store, &me("eager"), timing).await.unwrap() else {
            panic!("a quiet host's lock is free to take");
        };
        assert_eq!(
            quiet_lock.check().await.unwrap(),
            Beat::Lost(eager.info().clone())
        );
    }

    #[tokio::test]
    async fn damaged_files_never_lock_a_realm_for_good() {
        let dir = tempfile::tempdir().unwrap();
        let store: SharedStore = Arc::new(crate::realm::store::LocalStore::new(dir.path()));
        let timing = Timing {
            beat_every: Duration::from_millis(100),
            stale_after: Duration::from_secs(1),
            max_delay: Duration::from_millis(200),
        };
        let Take::Taken(first) = take(&store, &me("first"), timing).await.unwrap() else {
            panic!("the realm was free");
        };
        let first_lock = first.shared();
        drop(first);

        // Its heartbeat and lock file are damaged: the realm is still
        // hosted until it goes stale, and free after.
        let generation = first_lock.generation();
        store
            .put(&lock_path(HEARTBEATS, generation), b"{not json".to_vec())
            .await
            .unwrap();
        std::fs::write(dir.path().join(lock_path(LOCKS, generation)), b"{not json").unwrap();
        assert!(matches!(
            holder(&store, timing).await.unwrap(),
            Holder::Host { .. }
        ));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let Take::Taken(second) = take(&store, &me("second"), timing).await.unwrap() else {
            panic!("a damaged, stale lock must not block the realm");
        };

        // A newer lock that cannot be read still means "you lost".
        std::fs::write(
            dir.path().join(lock_path(LOCKS, second.generation())),
            b"{not json",
        )
        .unwrap();
        assert!(matches!(first_lock.check().await.unwrap(), Beat::Lost(_)));
        assert_eq!(second.release().await.unwrap(), Released::Released);
    }

    #[tokio::test]
    async fn a_lease_that_lost_its_lock_releases_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store: SharedStore = Arc::new(crate::realm::store::LocalStore::new(dir.path()));
        let timing = Timing {
            beat_every: Duration::from_millis(100),
            stale_after: Duration::from_secs(1),
            max_delay: Duration::from_millis(200),
        };
        let Take::Taken(mut first) = take(&store, &me("m"), timing).await.unwrap() else {
            panic!("the realm was free");
        };
        // The same computer, restarted, takes its own lock back.
        let Take::Taken(second) = take(&store, &me("m"), timing).await.unwrap() else {
            panic!("a computer may take back its own lock");
        };
        assert_eq!(first.ended().await, Ended::Lost(second.info().clone()));
        assert_eq!(
            first.release().await.unwrap(),
            Released::Lost(second.info().clone())
        );
        assert!(matches!(
            holder(&store, timing).await.unwrap(),
            Holder::Host { .. }
        ));
        assert_eq!(second.release().await.unwrap(), Released::Released);
    }

    /// A store whose connection can be cut, like a laptop that loses its
    /// network. Others reach the same folder directly.
    struct Cuttable {
        inner: crate::realm::store::LocalStore,
        cut: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Cuttable {
        fn reach(&self) -> StoreResult<()> {
            if self.cut.load(std::sync::atomic::Ordering::Relaxed) {
                Err(RemoteError::Unreachable(anyhow::anyhow!("no network")))
            } else {
                Ok(())
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::realm::store::Store for Cuttable {
        fn now(&self) -> jiff::Timestamp {
            self.inner.now()
        }
        async fn list(&self, dir: &str) -> StoreResult<Vec<Entry>> {
            self.reach()?;
            self.inner.list(dir).await
        }
        async fn stat(&self, path: &str) -> StoreResult<Option<Entry>> {
            self.reach()?;
            self.inner.stat(path).await
        }
        async fn read(&self, path: &str) -> StoreResult<Option<Vec<u8>>> {
            self.reach()?;
            self.inner.read(path).await
        }
        async fn create_new(&self, path: &str, bytes: Vec<u8>) -> StoreResult<bool> {
            self.reach()?;
            self.inner.create_new(path, bytes).await
        }
        async fn put(&self, path: &str, bytes: Vec<u8>) -> StoreResult<()> {
            self.reach()?;
            self.inner.put(path, bytes).await
        }
        async fn upload_new(&self, path: &str, file: &std::path::Path) -> StoreResult<bool> {
            self.reach()?;
            self.inner.upload_new(path, file).await
        }
        async fn download(&self, path: &str, to: &std::path::Path) -> StoreResult<()> {
            self.reach()?;
            self.inner.download(path, to).await
        }
        async fn delete(&self, path: &str) -> StoreResult<()> {
            self.reach()?;
            self.inner.delete(path).await
        }
    }

    fn cuttable(dir: &std::path::Path) -> (SharedStore, Arc<std::sync::atomic::AtomicBool>) {
        let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let store = Cuttable {
            inner: crate::realm::store::LocalStore::new(dir),
            cut: cut.clone(),
        };
        (Arc::new(store), cut)
    }

    const SHORT: Timing = Timing {
        beat_every: Duration::from_millis(100),
        stale_after: Duration::from_secs(2),
        max_delay: Duration::from_millis(500),
    };

    /// The fix for "two hosts at once": a host out of touch stops before
    /// anyone else may take over, and then uploads only under a new lock.
    #[tokio::test]
    async fn a_host_out_of_touch_stops_before_anyone_may_take_over() {
        let dir = tempfile::tempdir().unwrap();
        let (a_store, cut) = cuttable(dir.path());
        let others: SharedStore = Arc::new(crate::realm::store::LocalStore::new(dir.path()));
        let Take::Taken(mut lease) = take(&a_store, &me("a"), SHORT).await.unwrap() else {
            panic!("the realm was free");
        };
        let expired_lock = lease.shared();

        cut.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(lease.ended().await, Ended::Expired);
        // It stopped while others still see it hosting: nobody could have
        // taken over yet.
        assert!(matches!(
            take(&others, &me("b"), SHORT).await.unwrap(),
            Take::Held { .. }
        ));
        // Nothing more goes out under the expired lock.
        assert_eq!(expired_lock.check().await.unwrap(), Beat::Expired);
        assert!(lease.release().await.is_err());

        // Back in touch, and nobody took over: it takes the next lock.
        cut.store(false, std::sync::atomic::Ordering::Relaxed);
        let Take::Taken(again) = retake(&a_store, &me("a"), SHORT, expired_lock.generation())
            .await
            .unwrap()
        else {
            panic!("nobody else took a lock");
        };
        assert_eq!(again.generation(), expired_lock.generation().next());
        assert_eq!(again.check().await.unwrap(), Beat::Held);
        assert_eq!(again.release().await.unwrap(), Released::Released);
    }

    #[tokio::test]
    async fn a_host_back_in_touch_after_a_takeover_keeps_out() {
        let dir = tempfile::tempdir().unwrap();
        let (a_store, cut) = cuttable(dir.path());
        let others: SharedStore = Arc::new(crate::realm::store::LocalStore::new(dir.path()));
        let Take::Taken(mut lease) = take(&a_store, &me("a"), SHORT).await.unwrap() else {
            panic!("the realm was free");
        };
        let expired = lease.generation();
        cut.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(lease.ended().await, Ended::Expired);
        tokio::time::sleep(SHORT.stale_after).await;
        let Take::Taken(b) = take(&others, &me("b"), SHORT).await.unwrap() else {
            panic!("a quiet host's lock is free to take");
        };

        cut.store(false, std::sync::atomic::Ordering::Relaxed);
        match retake(&a_store, &me("a"), SHORT, expired).await.unwrap() {
            Take::Held { lock, .. } => assert_eq!(lock, *b.info()),
            Take::Taken(_) => panic!("B's world must not be uploaded over"),
        }
    }

    /// Taking back its own live lock, after a crash, a computer waits until
    /// any upload it sent before the crash has landed.
    #[tokio::test]
    async fn taking_back_a_live_lock_waits_for_old_uploads() {
        let dir = tempfile::tempdir().unwrap();
        let store: SharedStore = Arc::new(crate::realm::store::LocalStore::new(dir.path()));
        let Take::Taken(first) = take(&store, &me("m"), SHORT).await.unwrap() else {
            panic!("the realm was free");
        };
        drop(first);
        let started = std::time::Instant::now();
        let Take::Taken(_again) = take(&store, &me("m"), SHORT).await.unwrap() else {
            panic!("a computer may take back its own lock");
        };
        assert!(started.elapsed() >= SHORT.settle());
    }
}
