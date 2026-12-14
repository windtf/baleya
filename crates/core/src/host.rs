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
use crate::hostlock::{self, Beat, HostLock, HostState, LockInfo, Me, Take, Timing};
use crate::progress::{Progress, Reporter};
use crate::realm::{self, Realm};
use crate::runner::{self, RunningServer, ServerEvent};
use crate::snapshot::{self, LocalState, Manifest};
use crate::{eula, instance, network, tunnel};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

/// How many times hosting tries to open the tunnel before it gives up. A
/// realm counts as hosted only once its tunnel is open: without one, friends
/// could see it hosted but never get in.
const TUNNEL_TRIES: u32 = 3;
/// The pause between tries.
const TUNNEL_RETRY: Duration = Duration::from_secs(10);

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
    Tunnel(String),
    /// A snapshot was uploaded; `bytes` were sent.
    Saved { files: usize, bytes: u64 },
    /// Saving failed; Baleya tries again later.
    SaveFailed(String),
    /// Someone took the lock over while this computer was asleep or
    /// offline. The server was stopped and nothing was uploaded.
    Lost(LockInfo),
    /// Hosting ended: the lock is released (or was lost).
    Ended(Result<(), String>),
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

    pub fn generation(&self) -> u64 {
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
    let lock = match hostlock::take(&realm.store, me, options.timing).await? {
        Take::Taken(lock) => lock,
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
            let _ = lock.release().await;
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
        lock: lock.clone(),
        dir: dir.clone(),
    };
    let session = Session {
        launcher: launcher.clone(),
        realm: realm.clone(),
        lock,
        dir,
        options,
        events: events.clone(),
        server: server_tx,
    };
    // Boxed as `Send` here, where the compiler can see it is.
    let run: std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> =
        Box::pin(session.run(stop_rx));
    tokio::spawn(async move {
        let ended = run.await;
        let _ = events.send(HostEvent::Ended(ended.map_err(|e| format!("{e:#}"))));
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
    server_id: &str,
    reporter: &Reporter,
) -> Result<Manifest> {
    let lock = match hostlock::take(&realm.store, me, Timing::default()).await? {
        Take::Taken(lock) => lock,
        Take::Held { lock, .. } => bail!("{} is hosting this realm", lock.name),
    };
    let result = async {
        if snapshot::latest(&realm.store).await?.is_some() {
            bail!("this realm already has a server");
        }
        let dir = realm::link(launcher, server_id, realm)?;
        lock.set_state(HostState::Saving).await?;
        let mut state = LocalState::load(&dir);
        state.remote = None;
        let staged = snapshot::stage(&dir, &mut state).await?;
        snapshot::upload(
            &realm.store,
            &lock,
            &dir,
            &mut state,
            staged,
            Some(launcher),
            reporter,
        )
        .await
        .map(|uploaded| uploaded.manifest)
    }
    .await;
    lock.release().await?;
    result
}

struct Session {
    launcher: Launcher,
    realm: Realm,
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
        let _ = self.events.send(event);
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

    async fn run(self, mut stop: watch::Receiver<bool>) -> Result<()> {
        let (beat_stop, beat_stopped) = watch::channel(false);
        let mut alive = tokio::spawn(self.lock.clone().keep_alive(beat_stopped));

        let prepared = tokio::select! {
            prepared = self.prepare() => prepared,
            lost = &mut alive => return self.lost(lost.unwrap_or(Beat::Held)),
        };
        let mut config = match prepared {
            Ok(config) => config,
            Err(error) => {
                let _ = beat_stop.send(true);
                let _ = self.lock.release().await;
                return Err(error);
            }
        };
        if *stop.borrow() {
            let _ = beat_stop.send(true);
            self.lock.release().await?;
            return Ok(());
        }

        self.status("Starting the server");
        let (server, mut console) = match runner::start(&self.launcher, &mut config).await {
            Ok(started) => started,
            Err(error) => {
                let _ = beat_stop.send(true);
                let _ = self.lock.release().await;
                return Err(error);
            }
        };
        let _ = self.server.send(Some(server.clone()));

        let mut tunnel: Option<tunnel::HostTunnel> = None;
        let mut tunnel_tries = 0u32;
        let mut tunnel_retry: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
        // Set when the tunnel cannot be opened: hosting then ends.
        let mut no_tunnel: Option<String> = None;
        let (tunnel_tx, mut tunnel_events) = mpsc::unbounded_channel::<tunnel::TunnelEvent>();
        let mut saves = 0u64;
        let (saved_tx, saved_rx) = watch::channel(0u64);
        let mut tick = tokio::time::interval(self.options.check_every);
        tick.tick().await;
        let mut last_push = Instant::now();
        let mut state = LocalState::load(&self.dir);
        let mut exited = false;
        // No saving while the server starts: it writes the new world then.
        let mut ready = false;

        let outcome: Result<Option<Beat>> = loop {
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
                        ready = true;
                        last_push = Instant::now();
                        let port = network::port(&self.dir);
                        self.say(HostEvent::Ready { port });
                        if self.options.tunnel {
                            // Running is published once the tunnel connects.
                            self.status("Opening the tunnel for friends");
                            tunnel_tries += 1;
                            let events = tunnel_tx.clone();
                            match tunnel::open(port, move |e| { let _ = events.send(e); }).await {
                                Ok(opened) => tunnel = Some(opened),
                                Err(error) => {
                                    if tunnel_tries >= TUNNEL_TRIES {
                                        no_tunnel = Some(format!("{error:#}"));
                                        break Ok(None);
                                    }
                                    self.status(retrying(&format!("{error:#}")));
                                    tunnel_retry = Some(Box::pin(tokio::time::sleep(TUNNEL_RETRY)));
                                }
                            }
                        } else {
                            let _ = self.lock.set_state(HostState::Running).await;
                        }
                    }
                    Some(ServerEvent::Exited(code)) => {
                        exited = true;
                        if code.is_some_and(|c| c != 0) {
                            self.status(format!("The server stopped (exit code {})", code.unwrap_or_default()));
                        }
                        break Ok(None);
                    }
                    None => { exited = true; break Ok(None); }
                },
                changed = stop.changed() => {
                    let stopping = changed.is_err() || *stop.borrow();
                    if stopping {
                        break Ok(None);
                    }
                }
                lost = &mut alive => break Ok(Some(lost.unwrap_or(Beat::Held))),
                Some(event) = tunnel_events.recv() => match event {
                    tunnel::TunnelEvent::Connected => {
                        if let Some(host) = tunnel.as_ref().map(|t| t.tunnel_host.clone()) {
                            tunnel_tries = 0;
                            let _ = self.lock.set_tunnel(Some(host.clone())).await;
                            let _ = self.lock.set_state(HostState::Running).await;
                            self.say(HostEvent::Tunnel(host));
                        }
                    }
                    tunnel::TunnelEvent::Failed(error) => {
                        // Nobody can join until it is back.
                        let _ = self.lock.set_tunnel(None).await;
                        let _ = self.lock.set_state(HostState::Starting).await;
                        if let Some(t) = tunnel.take() {
                            t.close().await;
                        }
                        if tunnel_tries >= TUNNEL_TRIES {
                            no_tunnel = Some(error);
                            break Ok(None);
                        }
                        self.status(retrying(&error));
                        tunnel_retry = Some(Box::pin(tokio::time::sleep(TUNNEL_RETRY)));
                    }
                },
                _ = async { tunnel_retry.as_mut().expect("checked").await }, if tunnel_retry.is_some() => {
                    tunnel_retry = None;
                    tunnel_tries += 1;
                    let port = network::port(&self.dir);
                    let events = tunnel_tx.clone();
                    match tunnel::open(port, move |e| { let _ = events.send(e); }).await {
                        Ok(opened) => tunnel = Some(opened),
                        Err(error) => {
                            if tunnel_tries >= TUNNEL_TRIES {
                                no_tunnel = Some(format!("{error:#}"));
                                break Ok(None);
                            }
                            self.status(retrying(&format!("{error:#}")));
                            tunnel_retry = Some(Box::pin(tokio::time::sleep(TUNNEL_RETRY)));
                        }
                    }
                }
                _ = tick.tick() => {
                    if ready
                        && last_push.elapsed() >= self.options.min_gap
                        && snapshot::changed_since(&self.dir, &state)
                    {
                        last_push = Instant::now();
                        match self.save_running(&server, &mut state, saved_rx.clone(), &mut console, &saved_tx, &mut saves).await {
                            Ok(Some(lost)) => break Ok(Some(lost)),
                            Ok(None) => {}
                            Err(error) => self.say(HostEvent::SaveFailed(format!("{error:#}"))),
                        }
                    }
                }
            }
        };

        if let Ok(Some(Beat::Lost(by))) = &outcome {
            server.kill();
            server.wait().await;
            if let Some(t) = tunnel.take() {
                t.close().await;
            }
            let _ = self.server.send(None);
            return self.lost(Beat::Lost(by.clone()));
        }

        // Stop the server, then upload with the lock held.
        if !exited {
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
        if let Some(t) = tunnel.take() {
            t.close().await;
        }
        let _ = self.lock.set_tunnel(None).await;
        let _ = self.lock.set_state(HostState::Saving).await;
        self.status("Saving the world");
        let saved = self.save_stopped(&mut state).await;
        let _ = beat_stop.send(true);
        if let Ok(Beat::Lost(by)) = alive.await {
            return self.lost(Beat::Lost(by));
        }
        if let Err(error) = &saved {
            // The newest world is only on this computer. Not releasing
            // keeps others out until the lock goes stale (two minutes),
            // and this computer can take it straight back to try again.
            self.say(HostEvent::SaveFailed(format!("{error:#}")));
            bail!(
                "the world could not be uploaded, so it is still only on this computer: {error:#}"
            );
        }
        let _ = snapshot::prune(&self.realm.store, 10).await;
        self.lock.release().await?;
        if let Some(why) = no_tunnel {
            bail!(
                "hosting stopped, because friends could not join: {}. \
                 Check your internet connection and try again.",
                why.trim_end_matches('.')
            );
        }
        self.status("Done");
        outcome.map(|_| ())
    }

    fn lost(&self, beat: Beat) -> Result<()> {
        if let Beat::Lost(by) = beat {
            self.say(HostEvent::Lost(by.clone()));
            bail!("{} took over hosting while this computer was away", by.name);
        }
        Ok(())
    }

    /// Brings the server folder up to date and readies the server.
    async fn prepare(&self) -> Result<instance::ServerConfig> {
        self.status("Downloading the realm");
        let pulled = snapshot::pull(
            &self.realm.store,
            &self.dir,
            Some(&self.launcher),
            &self.reporter(),
        )
        .await?;
        if pulled.is_none() && !self.dir.join(instance::CONFIG_FILE).is_file() {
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
        let config = instance::load(&self.launcher, &id)?;
        if !config.eula_accepted(&self.launcher) {
            bail!("accept the Minecraft EULA to host");
        }
        Ok(config)
    }

    /// Saves while the server runs: save-off, save-all flush, copy, save-on,
    /// upload. Returns the lost lock if someone took over.
    async fn save_running(
        &self,
        server: &RunningServer,
        state: &mut LocalState,
        mut saved: watch::Receiver<u64>,
        console: &mut mpsc::UnboundedReceiver<ServerEvent>,
        saved_tx: &watch::Sender<u64>,
        saves: &mut u64,
    ) -> Result<Option<Beat>> {
        let before = *saved.borrow_and_update();
        server.send("save-off").await?;
        server.send("save-all flush").await?;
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
        let staged = match waited {
            Ok(true) => snapshot::stage(&self.dir, state).await,
            Ok(false) => Err(anyhow::anyhow!("the server stopped while saving")),
            Err(_) => Err(anyhow::anyhow!(
                "the server did not finish saving within a minute"
            )),
        };
        let _ = server.send("save-on").await;
        let staged = staged?;
        if staged.unchanged_from(state.remote.as_ref()) {
            return Ok(None);
        }
        let files = staged.files.len();
        match snapshot::upload(
            &self.realm.store,
            &self.lock,
            &self.dir,
            state,
            staged,
            Some(&self.launcher),
            &self.reporter(),
        )
        .await
        {
            Ok(uploaded) => {
                self.say(HostEvent::Saved {
                    files,
                    bytes: uploaded.sent,
                });
                Ok(None)
            }
            Err(error) => {
                if let Ok(Beat::Lost(by)) = self.lock.check().await {
                    return Ok(Some(Beat::Lost(by)));
                }
                Err(error)
            }
        }
    }

    /// The last upload, after the server stopped. Retries for a while: this
    /// is the copy everyone gets next.
    async fn save_stopped(&self, state: &mut LocalState) -> Result<()> {
        let mut last_error = None;
        for attempt in 0..5 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(5 << attempt)).await;
                self.status(format!("Saving the world (try {})", attempt + 1));
            }
            let staged = snapshot::stage(&self.dir, state).await?;
            if staged.unchanged_from(state.remote.as_ref()) {
                return Ok(());
            }
            let files = staged.files.len();
            match snapshot::upload(
                &self.realm.store,
                &self.lock,
                &self.dir,
                state,
                staged,
                Some(&self.launcher),
                &self.reporter(),
            )
            .await
            {
                Ok(uploaded) => {
                    self.say(HostEvent::Saved {
                        files,
                        bytes: uploaded.sent,
                    });
                    return Ok(());
                }
                Err(error) => {
                    if let Ok(Beat::Lost(_)) = self.lock.check().await {
                        return Err(error);
                    }
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("could not save")))
    }
}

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
