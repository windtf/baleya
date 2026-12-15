//! Hosting a realm: take its lock, bring its server folder up to date, run
//! the server, share it, keep the world synced, and hand it back.
//!
//! While the server runs, Baleya checks the folder every few seconds. When
//! files changed (Minecraft saves the world every 5 minutes, configs change
//! when someone edits them), it sends `save-off` and `save-all flush`, waits
//! for the save to finish, copies what changed aside, sends `save-on`, and
//! uploads the copies in the background. The server pauses for well under a
//! second.
//!
//! On stop the server shuts down, the last changes are uploaded with the
//! lock still held (players see "saving"), and then the lock is released.

use crate::Launcher;
use crate::ids::{ManifestId, TunnelHost};
use crate::progress::{Progress, Reporter};
use crate::realm::hostlock::{
    self, Ended, Fresh, HostLock, HostState, Lease, LockInfo, Me, Released, Take, Timing,
};
use crate::realm::snapshot::{self, LocalState, Manifest, UploadError};
use crate::realm::trace::{self, About};
use crate::realm::{self, Realm};
use crate::remote::RemoteError;
use crate::server::runner::{self, RunningServer, ServerEvent};
use crate::util::Retry;
use crate::{net::tunnel, server::eula, server::instance, server::network};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

/// Tries at opening the tunnel before hosting gives up: three, ten seconds
/// apart. A realm counts as hosted only once its tunnel is open: without
/// one, friends could see it hosted but never get in.
const TUNNEL: Retry = Retry::steady(3, Duration::from_secs(10));
/// Probes of a newly registered tunnel that must pass in a row before the
/// realm says it is running, and the wait between them. Cloudflare's edges
/// learn a new tunnel's route unevenly, over seconds to a minute and a half.
const PROBES_NEEDED: u32 = 3;
const PROBE_EVERY: Duration = Duration::from_secs(5);
/// After this long without passing, the host is told friends cannot reach
/// the tunnel yet. Probing goes on.
const PROBE_LIMIT: Duration = Duration::from_secs(180);
/// Tries at the last upload, after the server stopped: five, 10, 20, 40 and
/// 80 seconds apart. That copy is the one everyone gets next.
const LAST_SAVE: Retry = Retry::doubling(5, Duration::from_secs(10));

/// What happens while hosting.
#[derive(Clone, Debug)]
pub enum HostEvent {
    /// A step, for a status line ("Downloading the realm").
    Status(String),
    /// Progress of a long step.
    Progress(Progress),
    /// A server console line.
    Console(String),
    /// The server accepts players on `port`; `tunnel` is set once friends
    /// can join too.
    Ready { port: u16 },
    /// Friends can join through this tunnel.
    Tunnel(TunnelHost),
    /// The tunnel is down, for this reason; Baleya tries again.
    TunnelDown(String),
    /// The server stopped; the world is uploading.
    Saving,
    /// A snapshot was uploaded; `bytes` were sent.
    Saved { files: usize, bytes: u64 },
    /// Saving failed; Baleya tries again later.
    SaveFailed(String),
    /// Someone took the lock over while this computer was asleep or
    /// offline. The server was stopped and nothing was uploaded.
    Lost(LockInfo),
    /// This computer lost touch with the realm's storage for too long, so
    /// others may soon take over. The server was stopped to keep the world
    /// in one piece; it is kept here, and is uploaded once back in touch.
    Expired,
    /// This computer had a newer world than the one someone else hosted
    /// meanwhile. It was copied to this folder, a server of its own, before
    /// the realm's newest world replaced it.
    SetAside(PathBuf),
    /// Hosting ended: the lock is released (or was lost).
    Ended(Result<(), String>),
}

/// Writes what hosting does to Baleya's log, so a failed session can be
/// pieced together afterwards. Console lines are not copied: the server
/// keeps its own log, in `logs/` in its folder.
fn log(realm: &str, event: &HostEvent) {
    match event {
        HostEvent::Status(text) => tracing::info!("{realm}: {text}"),
        HostEvent::Progress(_) | HostEvent::Console(_) => {}
        HostEvent::Ready { port } => tracing::info!("{realm}: the server is up on port {port}"),
        HostEvent::Tunnel(host) => tracing::info!("{realm}: friends can join through {host}"),
        HostEvent::TunnelDown(why) => tracing::warn!("{realm}: the tunnel is down: {why}"),
        HostEvent::Saving => tracing::info!("{realm}: the server stopped; saving the world"),
        HostEvent::Saved { files, bytes } => {
            tracing::info!("{realm}: saved {files} changed files, {bytes} bytes sent")
        }
        HostEvent::SaveFailed(why) => tracing::warn!("{realm}: saving failed: {why}"),
        HostEvent::Lost(by) => tracing::warn!(
            "{realm}: {} took over hosting (lock {}); stopped without uploading",
            by.name,
            by.generation
        ),
        HostEvent::Expired => tracing::warn!(
            "{realm}: lost touch with the realm too long; stopped the server, keeping the world"
        ),
        HostEvent::SetAside(dir) => tracing::warn!(
            "{realm}: this computer's newer world was copied to {}",
            dir.display()
        ),
        HostEvent::Ended(Ok(())) => tracing::info!("{realm}: hosting ended"),
        HostEvent::Ended(Err(why)) => tracing::error!("{realm}: hosting ended: {why}"),
    }
}

/// Settings for hosting.
#[derive(Clone, Debug)]
pub struct HostOptions {
    /// Share the server through a Cloudflare tunnel.
    pub tunnel: bool,
    /// The host agreed to the Minecraft EULA.
    pub accept_eula: bool,
    pub timing: Timing,
    /// How often to look for changed files.
    pub check_every: Duration,
    /// The least time between two uploads while running.
    pub min_gap: Duration,
}

impl Default for HostOptions {
    fn default() -> Self {
        Self {
            tunnel: true,
            accept_eula: false,
            timing: Timing::default(),
            check_every: Duration::from_secs(10),
            min_gap: Duration::from_secs(60),
        }
    }
}

/// A realm this computer is hosting.
#[derive(Clone)]
pub struct Hosting {
    stop: watch::Sender<bool>,
    server: watch::Receiver<Option<RunningServer>>,
    done: watch::Receiver<bool>,
    lock: Arc<HostLock>,
    dir: PathBuf,
}

impl Hosting {
    /// Stops the server, uploads, and releases the lock. Returns at once;
    /// [`HostEvent::Ended`] follows.
    pub fn stop(&self) {
        let _ = self.stop.send(true);
    }

    /// Waits until hosting has ended.
    pub async fn wait(&self) {
        let mut done = self.done.clone();
        let _ = done.wait_for(|d| *d).await;
    }

    /// Sends a console command to the server, once it runs.
    pub async fn send(&self, command: &str) -> Result<()> {
        let server = self.server.borrow().clone();
        server
            .context("the server is not running")?
            .send(command)
            .await
    }

    /// The server's process, while it runs.
    pub fn pid(&self) -> Option<u32> {
        self.server.borrow().as_ref().and_then(|s| s.pid())
    }

    pub fn generation(&self) -> crate::ids::Generation {
        self.lock.generation()
    }

    /// The realm's server folder on this computer.
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

/// The answer to "may I host?".
pub enum Start {
    Hosting(Hosting, mpsc::UnboundedReceiver<HostEvent>),
    /// Someone else is hosting.
    Held {
        lock: LockInfo,
        state: Option<HostState>,
    },
}

/// Starts hosting `realm`. Takes the lock first; everything else happens
/// in the background and is reported as [`HostEvent`]s.
pub async fn start(
    launcher: &Launcher,
    realm: &Realm,
    me: &Me,
    options: HostOptions,
) -> Result<Start> {
    let lease = match hostlock::take(&realm.store, me, options.timing).await? {
        Take::Taken(lease) => lease,
        Take::Held { lock, heartbeat } => {
            return Ok(Start::Held {
                lock,
                state: heartbeat.map(|h| h.state),
            });
        }
    };
    let dir = match realm::local_dir_or_new(launcher, realm) {
        Ok(dir) => dir,
        Err(error) => {
            let _ = lease.release().await;
            return Err(error);
        }
    };
    let (events, rx) = mpsc::unbounded_channel();
    let (stop, stop_rx) = watch::channel(false);
    let (server_tx, server) = watch::channel(None);
    let (done_tx, done) = watch::channel(false);
    let hosting = Hosting {
        stop,
        server,
        done,
        lock: lease.shared(),
        dir: dir.clone(),
    };
    let session = Session {
        launcher: launcher.clone(),
        realm: realm.clone(),
        me: me.clone(),
        lock: lease.shared(),
        dir,
        options,
        events: events.clone(),
        server: server_tx,
    };
    // Boxed as `Send` here, where the compiler can see it is.
    let run: std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> =
        Box::pin(session.run(lease, stop_rx));
    let name = realm.name.clone();
    tokio::spawn(async move {
        let ended = HostEvent::Ended(run.await.map_err(|e| format!("{e:#}")));
        log(&name, &ended);
        let _ = events.send(ended);
        let _ = done_tx.send(true);
    });
    Ok(Start::Hosting(hosting, rx))
}

/// Uploads a server folder as a realm's first snapshot (making a realm
/// from an existing server). Holds the lock while it does.
pub async fn publish(
    launcher: &Launcher,
    realm: &Realm,
    me: &Me,
    server_id: &crate::ids::ServerId,
    reporter: &Reporter,
) -> Result<Manifest> {
    let lease = match hostlock::take(&realm.store, me, Timing::default()).await? {
        Take::Taken(lease) => lease,
        Take::Held { lock, .. } => bail!("{} is hosting this realm", lock.name),
    };
    // In the model, publishing is hosting a server that is stopped at once.
    let about = About::lock(lease.generation());
    trace::step("Load", &me.machine, about);
    trace::step("Stop", &me.machine, about);
    let result = async {
        if snapshot::latest(&realm.store).await?.is_some() {
            bail!("this realm already has a server");
        }
        let dir = realm::link(launcher, server_id, realm)?;
        lease.set_state(HostState::Saving).await?;
        let mut state = LocalState::load(&dir);
        state.remote = None;
        let staged = snapshot::stage(&dir, &mut state).await?;
        snapshot::upload(
            &realm.store,
            &lease,
            &dir,
            &mut state,
            staged,
            Some(launcher),
            reporter,
        )
        .await
        .map(|uploaded| uploaded.manifest)
        .map_err(anyhow::Error::from)
    }
    .await;
    lease.release().await?;
    result
}

/// A realm downloaded and ready to start. Only [`Prepared::start`] starts
/// its server, and only with proof the lease is fresh, as the model in
/// specs/hostlock requires of its `Load` step.
struct Prepared {
    config: instance::ServerConfig,
    /// The snapshot it was downloaded from.
    snapshot: Option<ManifestId>,
}

impl Prepared {
    async fn start(
        mut self,
        fresh: Fresh<'_>,
        launcher: &Launcher,
    ) -> Result<(RunningServer, mpsc::UnboundedReceiver<ServerEvent>)> {
        let lock = fresh.lock();
        trace::step(
            "Load",
            &lock.info().machine,
            About {
                snapshot: self.snapshot,
                ..About::lock(lock.generation())
            },
        );
        runner::start(launcher, &mut self.config).await
    }
}

/// Runs `body` while the server's own saving is paused (`save-off`), after
/// it has saved everything (`save-all flush`). Saving is always turned back
/// on, however `body` ends, so a failed copy cannot leave the world
/// unsaved. The only way Baleya pauses saving.
async fn with_saves_paused<T>(
    server: &RunningServer,
    body: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    server.send("save-off").await?;
    let result = async {
        server.send("save-all flush").await?;
        body.await
    }
    .await;
    let _ = server.send("save-on").await;
    result
}

struct Session {
    launcher: Launcher,
    realm: Realm,
    me: Me,
    lock: Arc<HostLock>,
    dir: PathBuf,
    options: HostOptions,
    events: mpsc::UnboundedSender<HostEvent>,
    server: watch::Sender<Option<RunningServer>>,
}

/// Console lines that mean a save finished: 1.13 on, 1.7 to 1.12, and older.
fn is_saved_line(line: &str) -> bool {
    line.contains("Saved the game")
        || line.contains("Saved the world")
        || line.contains("Save complete")
}

impl Session {
    fn say(&self, event: HostEvent) {
        log(&self.realm.name, &event);
        let _ = self.events.send(event);
    }

    fn step(&self, action: &'static str) {
        trace::step(
            action,
            &self.me.machine,
            About::lock(self.lock.generation()),
        );
    }

    fn status(&self, text: impl Into<String>) {
        self.say(HostEvent::Status(text.into()));
    }

    fn reporter(&self) -> Reporter {
        let events = self.events.clone();
        Arc::new(move |p| {
            let _ = events.send(HostEvent::Progress(p));
        })
    }

    async fn run(self, mut lease: Lease, mut stop: watch::Receiver<bool>) -> Result<()> {
        let prepared = tokio::select! {
            prepared = self.prepare() => prepared,
            ended = lease.ended() => return self.ended(ended),
        };
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                let _ = lease.release().await;
                return Err(error);
            }
        };
        if *stop.borrow() {
            lease.release().await?;
            return Ok(());
        }

        // The server may start only while the lease is fresh: one that ran
        // out while the realm downloaded may already be someone else's.
        // Nothing was played, so there is nothing to keep.
        let Some(fresh) = self.lock.fresh() else {
            self.step("GaveUp");
            drop(lease);
            return self.ended(Ended::Expired);
        };
        self.status("Starting the server");
        let (server, mut console) = match prepared.start(fresh, &self.launcher).await {
            Ok(started) => started,
            Err(error) => {
                let _ = lease.release().await;
                return Err(error);
            }
        };
        let _ = self.server.send(Some(server.clone()));

        let (tunnel_tx, mut tunnel_events) = mpsc::unbounded_channel::<tunnel::TunnelEvent>();
        let (probe_tx, mut probes) = mpsc::unbounded_channel::<(TunnelHost, Result<(), String>)>();
        let mut saves = 0u64;
        let (saved_tx, saved_rx) = watch::channel(0u64);
        let mut tick = tokio::time::interval(self.options.check_every);
        tick.tick().await;
        let mut last_push = Instant::now();
        let mut state = LocalState::load(&self.dir);
        let mut phase = Phase::Starting;

        let ending = loop {
            tokio::select! {
                event = console.recv() => match event {
                    Some(ServerEvent::Output(line)) => {
                        if is_saved_line(&line) {
                            saves += 1;
                            let _ = saved_tx.send(saves);
                        }
                        self.say(HostEvent::Console(line));
                    }
                    Some(ServerEvent::Ready) => {
                        last_push = Instant::now();
                        self.say(HostEvent::Ready { port: network::port(&self.dir) });
                        // Without a tunnel the realm stays "starting" for
                        // others: nobody else could join it.
                        let tunnel = if self.options.tunnel {
                            self.status("Opening the tunnel for friends");
                            match self.open_tunnel(0, &tunnel_tx).await {
                                Ok(tunnel) => tunnel,
                                Err(why) => break Ending::NoTunnel(why),
                            }
                        } else {
                            Tunnel::Off
                        };
                        phase = Phase::Up(tunnel);
                    }
                    Some(ServerEvent::Exited(code)) => {
                        if let Some(code) = code.filter(|c| *c != 0) {
                            self.status(format!("The server stopped (exit code {code})"));
                        }
                        break Ending::Exited;
                    }
                    None => break Ending::Exited,
                },
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        break Ending::Stopped;
                    }
                }
                ended = lease.ended() => break match ended {
                    Ended::Lost(by) => Ending::Lost(by),
                    Ended::Expired => Ending::Expired,
                    Ended::Failed => Ending::HeartbeatEnded,
                },
                Some(event) = tunnel_events.recv() => {
                    let Phase::Up(tunnel) = &mut phase else { continue };
                    let current = std::mem::replace(tunnel, Tunnel::Off);
                    *tunnel = match (current, event) {
                        (Tunnel::Opening { tunnel: opened, tries }, tunnel::TunnelEvent::Connected) => {
                            // Registered, but friends may not reach it yet:
                            // stay "starting" until the probes pass.
                            self.status("Checking that friends can reach the tunnel");
                            let prober = start_probing(opened.tunnel_host.clone(), probe_tx.clone());
                            Tunnel::Probing { tunnel: opened, tries, prober, passed: 0, since: Instant::now(), warned: false }
                        }
                        (current, tunnel::TunnelEvent::Failed(error)) => {
                            // Nobody can join until it is back.
                            let _ = self.lock.set_state(HostState::Starting).await;
                            let tries = current.tries();
                            current.close().await;
                            match self.retry_tunnel(tries, error) {
                                Ok(waiting) => waiting,
                                Err(why) => break Ending::NoTunnel(why),
                            }
                        }
                        (current, tunnel::TunnelEvent::Connected) => current,
                    };
                }
                Some((host, result)) = probes.recv() => {
                    let Phase::Up(tunnel) = &mut phase else { continue };
                    let Tunnel::Probing { tunnel: opened, passed, since, warned, .. } = tunnel else { continue };
                    if opened.tunnel_host != host {
                        continue;
                    }
                    match result {
                        Ok(()) => *passed += 1,
                        Err(why) => {
                            tracing::debug!("tunnel probe failed: {why}");
                            *passed = 0;
                            if since.elapsed() >= PROBE_LIMIT && !*warned {
                                *warned = true;
                                self.say(HostEvent::TunnelDown(format!(
                                    "friends cannot reach the tunnel yet ({why})"
                                )));
                            }
                        }
                    }
                    if *passed >= PROBES_NEEDED {
                        let current = std::mem::replace(tunnel, Tunnel::Off);
                        let Tunnel::Probing { tunnel: opened, prober, .. } = current else { unreachable!() };
                        prober.abort();
                        let host = opened.tunnel_host.clone();
                        let _ = self.lock.set_state(HostState::Running { tunnel: host.clone() }).await;
                        self.say(HostEvent::Tunnel(host));
                        *tunnel = Tunnel::Connected(opened);
                    }
                }
                _ = phase.retry_due() => {
                    if let Phase::Up(tunnel) = &mut phase {
                        let tries = tunnel.tries();
                        *tunnel = match self.open_tunnel(tries, &tunnel_tx).await {
                            Ok(next) => next,
                            Err(why) => break Ending::NoTunnel(why),
                        };
                    }
                }
                _ = tick.tick() => {
                    // No saving while the server starts: it writes the new
                    // world then.
                    if matches!(phase, Phase::Up(_))
                        && last_push.elapsed() >= self.options.min_gap
                        && snapshot::changed_since(&self.dir, &state)
                    {
                        last_push = Instant::now();
                        match self.save_running(&server, &mut state, saved_rx.clone(), &mut console, &saved_tx, &mut saves).await {
                            Ok(Some(ending)) => break ending,
                            Ok(None) => {}
                            Err(error) => self.say(HostEvent::SaveFailed(format!("{error:#}"))),
                        }
                    }
                }
            }
        };
        if let Phase::Up(tunnel) = phase {
            tunnel.close().await;
        }

        if let Ending::Lost(by) = ending {
            server.kill();
            server.wait().await;
            let _ = self.server.send(None);
            return self.lost(by);
        }
        if let Ending::Expired = ending {
            drop(lease);
            return self
                .expired(&server, &mut console, &mut state, &mut stop)
                .await;
        }

        // Stop the server, then upload with the lock held.
        self.step("Stop");
        if !matches!(ending, Ending::Exited) {
            self.status("Stopping the server");
            let _ = server.stop().await;
            while let Some(event) = console.recv().await {
                match event {
                    ServerEvent::Output(line) => self.say(HostEvent::Console(line)),
                    ServerEvent::Exited(_) => break,
                    ServerEvent::Ready => {}
                }
            }
        }
        let _ = self.server.send(None);
        let _ = self.lock.set_state(HostState::Saving).await;
        self.say(HostEvent::Saving);
        self.status("Saving the world");
        let saved = self.save_stopped(&self.lock, &mut state).await;
        if let Err(error) = &saved {
            self.step("GaveUp");
            if let Some(by) = lease.abandon().await {
                return self.lost(by);
            }
            // The newest world is only on this computer. Not releasing
            // keeps others out until the lock goes stale (two minutes),
            // and this computer can take it straight back to try again.
            self.say(HostEvent::SaveFailed(format!("{error:#}")));
            bail!(
                "the world could not be uploaded, so it is still only on this computer: {error:#}"
            );
        }
        // Pruning is safe only while this computer holds the lock.
        let _ = snapshot::prune(&self.lock, 10).await;
        if let Released::Lost(by) = lease.release().await? {
            return self.lost(by);
        }
        if let Ending::NoTunnel(why) = ending {
            bail!(
                "hosting stopped, because friends could not join: {}. \
                 Check your internet connection and try again.",
                why.trim_end_matches('.')
            );
        }
        self.status("Done");
        Ok(())
    }

    /// Opens the tunnel, as try number `tries + 1` since it last worked.
    /// `Err` says why, once every try has failed.
    async fn open_tunnel(
        &self,
        tries: u32,
        events: &mpsc::UnboundedSender<tunnel::TunnelEvent>,
    ) -> Result<Tunnel, String> {
        let tries = tries + 1;
        let events = events.clone();
        let port = network::port(&self.dir);
        match tunnel::open(port, move |e| {
            let _ = events.send(e);
        })
        .await
        {
            Ok(tunnel) => Ok(Tunnel::Opening { tunnel, tries }),
            Err(error) => self.retry_tunnel(tries, format!("{error:#}")),
        }
    }

    /// After a failed try: wait and try again, or give up after the last.
    fn retry_tunnel(&self, tries: u32, error: String) -> Result<Tunnel, String> {
        let Some(wait) = TUNNEL.after(tries) else {
            return Err(error);
        };
        self.status(retrying(&error));
        self.say(HostEvent::TunnelDown(error));
        Ok(Tunnel::Waiting {
            tries,
            retry: Box::pin(tokio::time::sleep(wait)),
        })
    }

    fn lost(&self, by: LockInfo) -> Result<()> {
        self.say(HostEvent::Lost(by.clone()));
        bail!("{} took over hosting while this computer was away", by.name);
    }

    fn ended(&self, ended: Ended) -> Result<()> {
        match ended {
            Ended::Lost(by) => self.lost(by),
            Ended::Expired => bail!(
                "this computer lost touch with the realm before the server started; \
                 host again once back online"
            ),
            Ended::Failed => bail!("the host lock stopped refreshing; host again to carry on"),
        }
    }

    /// The lease expired: this computer could not reach the realm's storage
    /// for [`Timing::expires_after`], so others may take over soon. Stops
    /// the server at once, keeping the world here. Then, once back in touch,
    /// takes a new lock and uploads the world, if nobody else took a lock
    /// meanwhile; if someone did, their world wins, and this one is set
    /// aside. specs/hostlock checks that this keeps one server, and one
    /// line of worlds.
    async fn expired(
        &self,
        server: &RunningServer,
        console: &mut mpsc::UnboundedReceiver<ServerEvent>,
        state: &mut LocalState,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<()> {
        self.say(HostEvent::Expired);
        self.status(
            "Lost touch with the realm, so the server stopped to keep the world in one piece",
        );
        // Others may take over in `max_delay`: stop well before then. The
        // server saves as it stops; if it is slow, kill it.
        let stopped = tokio::time::timeout(self.options.timing.max_delay / 2, async {
            let _ = server.stop().await;
            while let Some(event) = console.recv().await {
                match event {
                    ServerEvent::Output(line) => self.say(HostEvent::Console(line)),
                    ServerEvent::Exited(_) => break,
                    ServerEvent::Ready => {}
                }
            }
        })
        .await;
        if stopped.is_err() {
            server.kill();
            server.wait().await;
        }
        let _ = self.server.send(None);

        self.status("Waiting to reach the realm again");
        let expired = self.lock.generation();
        let lease = loop {
            match hostlock::retake(&self.realm.store, &self.me, self.options.timing, expired).await
            {
                Ok(Take::Taken(lease)) => break lease,
                Ok(Take::Held { lock, .. }) => {
                    let aside = snapshot::set_aside(&self.dir)?;
                    self.say(HostEvent::SetAside(aside.clone()));
                    bail!(
                        "{} took over hosting while this computer was offline. This computer's \
                         world was copied to {}",
                        lock.name,
                        aside.display()
                    );
                }
                Err(error) if !RemoteError::is_worth_retrying(&error) => return Err(error),
                Err(error) => tracing::debug!("still out of touch: {error:#}"),
            }
            tokio::select! {
                _ = tokio::time::sleep(RECONNECT_EVERY) => {}
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        self.step("GaveUp");
                        bail!(
                            "the world is kept on this computer. Host again once back online, \
                             and it is uploaded then"
                        );
                    }
                }
            }
        };

        let _ = lease.set_state(HostState::Saving).await;
        self.say(HostEvent::Saving);
        self.status("Back in touch: saving the world");
        if let Err(error) = self.save_stopped(&lease, state).await {
            self.step("GaveUp");
            if let Some(by) = lease.abandon().await {
                return self.lost(by);
            }
            self.say(HostEvent::SaveFailed(format!("{error:#}")));
            bail!(
                "the world could not be uploaded, so it is still only on this computer: {error:#}"
            );
        }
        let _ = snapshot::prune(&lease, 10).await;
        if let Released::Lost(by) = lease.release().await? {
            return self.lost(by);
        }
        self.status("Done");
        Ok(())
    }

    /// Brings the server folder up to date and readies the server.
    async fn prepare(&self) -> Result<Prepared> {
        self.status("Downloading the realm");
        let pulled = snapshot::pull(
            &self.realm.store,
            &self.dir,
            Some(&self.launcher),
            &self.reporter(),
        )
        .await?;
        if let Some(aside) = pulled.set_aside {
            self.say(HostEvent::SetAside(aside));
        }
        if pulled.manifest.is_none() && !self.dir.join(instance::CONFIG_FILE).is_file() {
            bail!("this realm has no server yet");
        }
        if self.options.accept_eula {
            eula::accept(&self.dir)?;
        }
        let id = self
            .dir
            .file_name()
            .context("the server folder has no name")?
            .to_string_lossy()
            .to_string();
        let config = instance::load(&self.launcher, &crate::ids::ServerId::parse(&id)?)?;
        if !config.eula_accepted(&self.launcher) {
            bail!("accept the Minecraft EULA to host");
        }
        Ok(Prepared {
            config,
            snapshot: pulled.manifest.as_ref().map(Manifest::id),
        })
    }

    /// Saves while the server runs: pauses the server's own saving, has it
    /// save everything, copies what changed aside, and uploads it. Returns
    /// how hosting must end if the lock was lost or the lease expired.
    async fn save_running(
        &self,
        server: &RunningServer,
        state: &mut LocalState,
        mut saved: watch::Receiver<u64>,
        console: &mut mpsc::UnboundedReceiver<ServerEvent>,
        saved_tx: &watch::Sender<u64>,
        saves: &mut u64,
    ) -> Result<Option<Ending>> {
        let before = *saved.borrow_and_update();
        let staged = with_saves_paused(server, async {
            // Keep reading the console while waiting for the save.
            let waited = tokio::time::timeout(Duration::from_secs(60), async {
                loop {
                    match console.recv().await {
                        Some(ServerEvent::Output(line)) => {
                            if is_saved_line(&line) {
                                *saves += 1;
                                let _ = saved_tx.send(*saves);
                            }
                            self.say(HostEvent::Console(line));
                            if *saved.borrow() > before {
                                return true;
                            }
                        }
                        Some(ServerEvent::Ready) => {}
                        Some(ServerEvent::Exited(_)) | None => return false,
                    }
                }
            })
            .await;
            match waited {
                Ok(true) => snapshot::stage(&self.dir, state).await,
                Ok(false) => bail!("the server stopped while saving"),
                Err(_) => bail!("the server did not finish saving within a minute"),
            }
        })
        .await?;
        if staged.unchanged_from(state.remote.as_ref()) {
            return Ok(None);
        }
        let files = staged.files.len();
        match self.upload(&self.lock, state, staged).await {
            Ok(uploaded) => {
                self.say(HostEvent::Saved {
                    files,
                    bytes: uploaded.sent,
                });
                Ok(None)
            }
            Err(UploadError::LockLost(by)) => Ok(Some(Ending::Lost(by))),
            Err(UploadError::Expired) => Ok(Some(Ending::Expired)),
            Err(UploadError::Failed(error)) => Err(error),
        }
    }

    /// The last upload, after the server stopped. Retries for a while: this
    /// is the copy everyone gets next.
    async fn save_stopped(&self, lock: &HostLock, state: &mut LocalState) -> Result<()> {
        let mut failed = 0;
        loop {
            let staged = snapshot::stage(&self.dir, state).await?;
            if staged.unchanged_from(state.remote.as_ref()) {
                return Ok(());
            }
            let files = staged.files.len();
            let error = match self.upload(lock, state, staged).await {
                Ok(uploaded) => {
                    self.say(HostEvent::Saved {
                        files,
                        bytes: uploaded.sent,
                    });
                    return Ok(());
                }
                Err(error) => error,
            };
            // Only a store out of reach is worth waiting for. A lost lock, a
            // refusal or a full disk will not fix itself.
            failed += 1;
            let Some(wait) = LAST_SAVE.after(failed).filter(|_| error.worth_retrying()) else {
                return Err(error.into());
            };
            tracing::warn!("saving failed, trying again: {error:#}");
            tokio::time::sleep(wait).await;
            self.status(format!("Saving the world (try {})", failed + 1));
        }
    }

    /// Uploads a staged snapshot as the holder of `lock`.
    async fn upload(
        &self,
        lock: &HostLock,
        state: &mut LocalState,
        staged: snapshot::Staged,
    ) -> Result<snapshot::Uploaded, UploadError> {
        snapshot::upload(
            &self.realm.store,
            lock,
            &self.dir,
            state,
            staged,
            Some(&self.launcher),
            &self.reporter(),
        )
        .await
    }
}

/// Where hosting is, while the server runs.
enum Phase {
    /// The server is starting. Nothing is saved yet: it writes the new
    /// world now.
    Starting,
    /// The server accepts players; friends join through the tunnel.
    Up(Tunnel),
}

impl Phase {
    /// Finishes when a tunnel retry is due; never, if none is waiting.
    async fn retry_due(&mut self) {
        match self {
            Phase::Up(Tunnel::Waiting { retry, .. }) => retry.await,
            _ => std::future::pending().await,
        }
    }
}

/// The tunnel friends join through.
enum Tunnel {
    /// Hosting without a tunnel (tests and `--no-tunnel`).
    Off,
    /// Opened; Cloudflare has not confirmed it yet. `tries` counts the
    /// attempts since the tunnel last worked.
    Opening {
        tunnel: tunnel::HostTunnel,
        tries: u32,
    },
    /// Registered with Cloudflare; checking that friends can reach it.
    /// `passed` counts the probes passed in a row.
    Probing {
        tunnel: tunnel::HostTunnel,
        tries: u32,
        prober: tokio::task::JoinHandle<()>,
        passed: u32,
        since: Instant,
        warned: bool,
    },
    /// Friends can join.
    Connected(tunnel::HostTunnel),
    /// Down; the next try starts when `retry` finishes.
    Waiting {
        tries: u32,
        retry: std::pin::Pin<Box<tokio::time::Sleep>>,
    },
}

impl Tunnel {
    /// Failed attempts since the tunnel last worked.
    fn tries(&self) -> u32 {
        match self {
            Tunnel::Opening { tries, .. }
            | Tunnel::Probing { tries, .. }
            | Tunnel::Waiting { tries, .. } => *tries,
            Tunnel::Off | Tunnel::Connected(_) => 0,
        }
    }

    async fn close(self) {
        match self {
            Tunnel::Opening { tunnel, .. } | Tunnel::Connected(tunnel) => tunnel.close().await,
            Tunnel::Probing { tunnel, prober, .. } => {
                prober.abort();
                tunnel.close().await;
            }
            Tunnel::Off | Tunnel::Waiting { .. } => {}
        }
    }
}

/// Why hosting ended.
enum Ending {
    /// Asked to stop.
    Stopped,
    /// The server exited by itself.
    Exited,
    /// Someone took the lock over; nothing may be uploaded.
    Lost(LockInfo),
    /// The lease expired: stop serving, keep the world, upload it only
    /// under a new lock.
    Expired,
    /// The heartbeat task ended without losing the lock (it failed).
    HeartbeatEnded,
    /// Every try at the tunnel failed, for this reason.
    NoTunnel(String),
}

/// Probes `host` every [`PROBE_EVERY`] and reports each result, until
/// aborted. Runs apart from the host loop, so a slow probe never delays a
/// heartbeat or a self-fence.
fn start_probing(
    host: TunnelHost,
    results: mpsc::UnboundedSender<(TunnelHost, Result<(), String>)>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let result = crate::net::join::probe(&host).await;
            if results.send((host.clone(), result)).is_err() {
                return;
            }
            tokio::time::sleep(PROBE_EVERY).await;
        }
    })
}

/// How often a host whose lease expired tries to reach the realm again.
const RECONNECT_EVERY: Duration = Duration::from_secs(10);

/// The line shown while the tunnel is down and another try is coming.
fn retrying(error: &str) -> String {
    format!(
        "The tunnel for friends is down ({}); trying again",
        error.trim_end_matches('.')
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_lines_of_every_era() {
        assert!(is_saved_line(
            "[12:00:00] [Server thread/INFO]: Saved the game"
        ));
        assert!(is_saved_line("[12:00:00 INFO]: Saved the world"));
        assert!(is_saved_line("2013-01-01 12:00:00 [INFO] Save complete."));
        assert!(!is_saved_line(
            "[12:00:00] [Server thread/INFO]: Saving the game (this may take a moment!)"
        ));
    }
}
