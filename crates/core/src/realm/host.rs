//! Hosting a realm: take its lock, bring its server folder up to date, run
//! the server, share it, keep the world synced, and hand it back.
//!
//! Every decision belongs to the host lock machine (`baleya_lock`): when to
//! take the lock, when the lease is fresh enough to start the server or
//! publish a snapshot, when to stop, set the world aside, or let go. Around
//! it sits a shell (`host/shell.rs`): a loop that waits for the next event
//! or deadline, tells the machine, and carries out its orders through the
//! work in `host/work.rs`: OneDrive requests, the server process, the
//! tunnel, copying and uploading the world. The shell holds no lease and
//! makes no choice beyond routing; the proofs in `baleya_lock` cover the
//! machine, and the shell is kept small enough to check by eye. This file
//! holds the public face: starting, stopping, and what the player is told.
//!
//! While the server runs, the machine asks every few seconds whether files
//! changed (Minecraft saves the world every 5 minutes, configs change when
//! someone edits them). If so, the shell sends `save-off` and
//! `save-all flush`, waits for the save to finish, copies what changed
//! aside, sends `save-on`, and uploads the copies. The server pauses for
//! well under a second. On stop the server shuts down, the last changes are
//! uploaded with the lock still held (players see "saving"), and then the
//! lock is released.

mod clock;
mod shell;
mod work;

use crate::Launcher;
use crate::ids::{Generation, TunnelHost};
use crate::progress::{Progress, Reporter};
use crate::realm::hostlock::{self, HostState, LockInfo, Me, Timing};
use crate::realm::snapshot::Manifest;
use crate::realm::{self, Realm};
use crate::server::folder::Folder;
use crate::server::runner::RunningServer;
use anyhow::{Context, Result, bail};
use baleya_lock::{Mode, News, Outcome, Step};
use shell::Shell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};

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

/// How hosting lets friends in from the internet.
#[derive(Clone, Debug, Default)]
pub enum Sharing {
    /// No tunnel: only this computer and its network can join.
    Off,
    /// A tunnel of its own, opened when hosting starts.
    #[default]
    Own,
    /// The launcher's tunnel when Cloudflare already routes it, so friends
    /// can join as soon as the server is up; else a tunnel of its own.
    Launcher(crate::net::tunnel::LauncherTunnel),
}

/// Settings for hosting.
#[derive(Clone, Debug)]
pub struct HostOptions {
    /// How friends get in.
    pub tunnel: Sharing,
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
            tunnel: Sharing::Own,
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
    stop: watch::Sender<Option<Ask>>,
    server: watch::Receiver<Option<RunningServer>>,
    done: watch::Receiver<bool>,
    generation: Generation,
    dir: PathBuf,
}

impl Hosting {
    /// Stops the server, uploads, and releases the lock. Returns at once;
    /// [`HostEvent::Ended`] follows.
    /// Asks hosting to stop: the server saves and stops, however long that
    /// takes, then the world is uploaded and the realm handed back.
    pub fn stop(&self) {
        self.stop.send_if_modified(|asked| {
            let first = asked.is_none();
            if first {
                *asked = Some(Ask::Stop);
            }
            first
        });
    }

    /// Ends the server now, without waiting for it to save: play since its
    /// last save is lost. Only a person asks for this. What is on disk is
    /// still uploaded, and the realm handed back.
    pub fn force_stop(&self) {
        let _ = self.stop.send(Some(Ask::Force));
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

    /// The lock this computer took to host.
    pub fn generation(&self) -> Generation {
        self.generation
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
    let dir = realm::local_dir_or_new(launcher, realm)?;
    // Before anything is downloaded into it.
    let folder = Folder::take(&dir, &format!("hosting {}", realm.name))?;
    let (events, rx) = mpsc::unbounded_channel();
    let reporter: Reporter = {
        let events = events.clone();
        Arc::new(move |p| {
            let _ = events.send(HostEvent::Progress(p));
        })
    };
    let mut shell = Shell::new(
        launcher,
        realm,
        me,
        options,
        Mode::Host,
        folder,
        events.clone(),
        reporter,
    );
    shell
        .run_until(|m| m.generation().is_some() || m.outcome().is_some())
        .await;
    match shell.machine.outcome() {
        Some(Outcome::Held) => {
            let holder = hostlock::holder(&realm.store, shell.ctx.timing).await?;
            return Ok(match holder {
                hostlock::Holder::Host { lock, heartbeat } => Start::Held {
                    lock,
                    state: heartbeat.map(|h| h.state),
                },
                // Let go of a moment ago: try again.
                hostlock::Holder::Nobody { last } => Start::Held {
                    lock: last.context("the realm's locks are gone")?,
                    state: Some(HostState::Released),
                },
            });
        }
        Some(_) => {
            shell.ended().await?;
            bail!("hosting ended before it began");
        }
        None => {}
    }
    let (stop, stop_rx) = watch::channel(None);
    let (done_tx, done) = watch::channel(false);
    let hosting = Hosting {
        stop,
        server: shell.server_rx.clone(),
        done,
        generation: Generation::from(shell.machine.generation().unwrap_or(0)),
        dir,
    };
    shell.stop = Some(stop_rx);
    let name = realm.name.clone();
    tokio::spawn(async move {
        shell.run_until(|m| m.outcome().is_some()).await;
        let ended = HostEvent::Ended(shell.ended().await.map_err(|e| format!("{e:#}")));
        // Lets go of the folder before saying so, so hosting again can
        // start at once.
        drop(shell);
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
    let dir = launcher.dirs().servers().join(server_id);
    // A copy of a world its server is changing would be damaged.
    let folder = Folder::take(&dir, &format!("uploading {server_id} as a realm"))?;
    let (events, _rx) = mpsc::unbounded_channel();
    let options = HostOptions {
        tunnel: Sharing::Off,
        ..HostOptions::default()
    };
    let mut shell = Shell::new(
        launcher,
        realm,
        me,
        options,
        Mode::Adopt,
        folder,
        events,
        reporter.clone(),
    );
    shell.adopt = Some(server_id.clone());
    shell.run_until(|m| m.outcome().is_some()).await;
    if shell.machine.outcome() == Some(Outcome::Held) {
        let by = hostlock::newest_info(&realm.store).await;
        bail!(
            "{} is hosting this realm",
            by.map(|b| b.name).unwrap_or_default()
        );
    }
    shell.ended().await?;
    shell.published.context("nothing was uploaded")
}

/// What the person asked of hosting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ask {
    Stop,
    /// End the server now, without waiting for it to save.
    Force,
}

/// What does not change while hosting.
struct Ctx {
    launcher: Launcher,
    realm: Realm,
    me: Me,
    timing: Timing,
    accept_eula: bool,
    /// Held while hosting, so no other Baleya works in it meanwhile.
    folder: Folder,
    events: mpsc::UnboundedSender<HostEvent>,
    reporter: Reporter,
}

impl Ctx {
    fn say(&self, event: HostEvent) {
        log(&self.realm.name, &event);
        let _ = self.events.send(event);
    }

    fn status(&self, text: impl Into<String>) {
        self.say(HostEvent::Status(text.into()));
    }
}

/// What the player is told.
impl Shell {
    /// Tells the player.
    pub(super) fn news(&mut self, news: News) {
        let ctx = &self.ctx;
        match news {
            News::Downloading => ctx.status("Downloading the realm"),
            News::StartingServer => ctx.status("Starting the server"),
            News::Ready => {}
            News::OpeningTunnel => ctx.status("Opening the tunnel for friends"),
            News::CheckingTunnel => ctx.status("Checking that friends can reach the tunnel"),
            News::TunnelUp => {
                if let Some(tunnel) = &self.tunnel {
                    ctx.say(HostEvent::Tunnel(tunnel.tunnel_host().clone()));
                }
            }
            News::TunnelDown => {
                let why = self.error.clone().unwrap_or_default();
                ctx.status(format!(
                    "The tunnel for friends is down ({}); trying again",
                    why.trim_end_matches('.')
                ));
                ctx.say(HostEvent::TunnelDown(why));
            }
            News::TunnelUnreachable => {
                let why = self.error.clone().unwrap_or_default();
                ctx.say(HostEvent::TunnelDown(format!(
                    "friends cannot reach the tunnel yet ({why})"
                )));
            }
            News::Stopping => ctx.status("Stopping the server"),
            News::Saving => {
                ctx.say(HostEvent::Saving);
                ctx.status("Saving the world");
            }
            News::Saved => {}
            News::SaveFailed => ctx.say(HostEvent::SaveFailed(
                self.error.clone().unwrap_or_default(),
            )),
            News::Expired => {
                ctx.say(HostEvent::Expired);
                ctx.status("Lost touch with the realm, so the server stopped to keep the world in one piece");
            }
            News::WaitingForRealm => ctx.status("Waiting to reach the realm again"),
            News::BackInTouch => ctx.status("Back in touch: saving the world"),
            News::Lost => {}
        }
    }

    /// How hosting ended, for the player.
    async fn ended(&mut self) -> Result<()> {
        if let Some(tunnel) = self.tunnel.take() {
            tunnel.close().await;
        }
        // The machine ends only once the server is gone; if it is not, ask
        // it to stop, and wait.
        if let Some(server) = self.server.take() {
            let _ = server.stop().await;
            server.wait().await;
            let _ = self.server_tx.send(None);
        }
        let error = self.error.clone().unwrap_or_else(|| "unknown error".into());
        let taker = || async {
            hostlock::newest_info(&self.ctx.realm.store)
                .await
                .unwrap_or(LockInfo {
                    generation: Generation::NONE,
                    account: crate::ids::AccountId::new("unknown"),
                    name: "Someone".into(),
                    machine: String::new(),
                })
        };
        let Some(outcome) = self.machine.outcome() else {
            bail!("hosting stopped before it ended");
        };
        match outcome {
            Outcome::Done => {
                self.ctx.status("Done");
                Ok(())
            }
            Outcome::Held => bail!("someone else is hosting this realm"),
            Outcome::Busy => bail!("others kept taking the lock at the same moment; try again"),
            Outcome::Lost => {
                let by = taker().await;
                self.ctx.say(HostEvent::Lost(by.clone()));
                bail!("{} took over hosting while this computer was away", by.name)
            }
            Outcome::ExpiredBeforeStart => bail!(
                "this computer lost touch with the realm before the server started; \
                 host again once back online"
            ),
            Outcome::SetAside => {
                let by = taker().await;
                let aside = self.set_aside.clone().unwrap_or_default();
                bail!(
                    "{} took over hosting while this computer was offline. This computer's \
                     world was copied to {}",
                    by.name,
                    aside.display()
                )
            }
            Outcome::KeptHere => bail!(
                "the world is kept on this computer. Host again once back online, \
                 and it is uploaded then"
            ),
            Outcome::NotSaved => bail!(
                "the world could not be uploaded, so it is still only on this computer: {error}"
            ),
            Outcome::NoTunnel => bail!(
                "hosting stopped, because friends could not join: {}. \
                 Check your internet connection and try again.",
                error.trim_end_matches('.')
            ),
            Outcome::HeartbeatRefused => {
                bail!("the host lock stopped refreshing; host again to carry on")
            }
            Outcome::Failed { step } => match step {
                Step::AlreadyHosted => bail!("this realm already has a server"),
                Step::Release => {
                    bail!("the lock could not be confirmed in time, so it was not let go")
                }
                _ => bail!("{error}"),
            },
        }
    }
}
