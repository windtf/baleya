//! Hosting a realm: take its lock, bring its server folder up to date, run
//! the server, share it, keep the world synced, and hand it back.
//!
//! Every decision belongs to the host lock machine (`baleya_lock`): when to
//! take the lock, when the lease is fresh enough to start the server or
//! publish a snapshot, when to stop, set the world aside, or let go. This
//! file is its shell. A loop waits for the next event or deadline, tells the
//! machine, and carries out its orders: OneDrive requests, the server
//! process, the tunnel, copying and uploading the world. It holds no lease
//! and makes no choice beyond routing; the proofs in `baleya_lock` cover the
//! machine, and this file is kept small enough to check by eye.
//!
//! While the server runs, the machine asks every few seconds whether files
//! changed (Minecraft saves the world every 5 minutes, configs change when
//! someone edits them). If so, the shell sends `save-off` and
//! `save-all flush`, waits for the save to finish, copies what changed
//! aside, sends `save-on`, and uploads the copies. The server pauses for
//! well under a second. On stop the server shuts down, the last changes are
//! uploaded with the lock still held (players see "saving"), and then the
//! lock is released.

use crate::Launcher;
use crate::ids::{Generation, ManifestId, TunnelHost};
use crate::progress::{Progress, Reporter};
use crate::realm::hostlock::{self, HostState, LockInfo, Me, Timing};
use crate::realm::snapshot::{self, LocalState, Manifest, Published, Uploaded};
use crate::realm::trace::{self, manifest_id, snap_id};
use crate::realm::{self, Realm};
use crate::remote::RemoteError;
use crate::server::runner::{self, RunningServer, ServerEvent};
use crate::{net::join, net::tunnel, server::eula, server::instance, server::network};
use anyhow::{Context, Result, bail};
use baleya_lock::{Event, LockMachine, Mode, News, Order, Outcome, Said, Settings, SnapId, Step};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{Mutex, mpsc, watch};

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
    generation: Generation,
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
    let (events, rx) = mpsc::unbounded_channel();
    let reporter: Reporter = {
        let events = events.clone();
        Arc::new(move |p| {
            let _ = events.send(HostEvent::Progress(p));
        })
    };
    let mut shell = Shell::new(launcher, realm, me, options, Mode::Host, dir.clone(), events.clone(), reporter);
    shell.run_until(|m| m.generation().is_some() || m.outcome().is_some()).await;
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
    let (stop, stop_rx) = watch::channel(false);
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
    let (events, _rx) = mpsc::unbounded_channel();
    let options = HostOptions {
        tunnel: false,
        ..HostOptions::default()
    };
    let mut shell = Shell::new(launcher, realm, me, options, Mode::Adopt, dir, events, reporter.clone());
    shell.adopt = Some(server_id.clone());
    shell.run_until(|m| m.outcome().is_some()).await;
    if shell.machine.outcome() == Some(Outcome::Held) {
        let by = hostlock::newest_info(&realm.store).await;
        bail!("{} is hosting this realm", by.map(|b| b.name).unwrap_or_default());
    }
    shell.ended().await?;
    shell.published.context("nothing was uploaded")
}

/// What does not change while hosting.
struct Ctx {
    launcher: Launcher,
    realm: Realm,
    me: Me,
    timing: Timing,
    accept_eula: bool,
    dir: PathBuf,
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

/// What an order's task brings back: an event for the machine, and maybe
/// something for the shell to hold.
enum Answer {
    Event(Event),
    Pulled(Result<Box<Prepared>>),
    Server(Result<(RunningServer, mpsc::UnboundedReceiver<ServerEvent>)>),
    Tunnel(u64, Result<tunnel::HostTunnel>),
    TunnelNews(u64, tunnel::TunnelEvent),
    Probed(u64, Result<(), String>),
    Staged(Result<Option<Uploaded>>),
    Published(SnapId, Result<Published>),
    SetAside(Result<PathBuf>),
}

/// The shell: see the module documentation.
struct Shell {
    ctx: Arc<Ctx>,
    machine: LockMachine,
    /// The machine's clock starts here, on both clocks.
    origin: (Instant, SystemTime),
    answers: (mpsc::UnboundedSender<Answer>, mpsc::UnboundedReceiver<Answer>),
    stop: Option<watch::Receiver<bool>>,
    adopt: Option<crate::ids::ServerId>,
    state: Arc<Mutex<LocalState>>,
    config: Option<instance::ServerConfig>,
    server: Option<RunningServer>,
    console: Option<mpsc::UnboundedReceiver<ServerEvent>>,
    server_tx: watch::Sender<Option<RunningServer>>,
    server_rx: watch::Receiver<Option<RunningServer>>,
    saves: watch::Sender<u64>,
    exit_code: Option<i32>,
    tunnel: Option<tunnel::HostTunnel>,
    /// Which tunnel answers are about; older ones are dropped.
    tunnel_tag: u64,
    uploaded: Option<Arc<Uploaded>>,
    published: Option<Manifest>,
    /// Why the last failed step failed, for the player.
    error: Option<String>,
    set_aside: Option<PathBuf>,
}

impl Shell {
    #[allow(clippy::too_many_arguments)]
    fn new(
        launcher: &Launcher,
        realm: &Realm,
        me: &Me,
        options: HostOptions,
        mode: Mode,
        dir: PathBuf,
        events: mpsc::UnboundedSender<HostEvent>,
        reporter: Reporter,
    ) -> Self {
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let settings = Settings {
            timing: options.timing.machine(),
            tunnel: options.tunnel,
            check_every: ms(options.check_every),
            min_gap: ms(options.min_gap),
        };
        let (server_tx, server_rx) = watch::channel(None);
        let state = LocalState::load(&dir);
        let mut shell = Self {
            ctx: Arc::new(Ctx {
                launcher: launcher.clone(),
                realm: realm.clone(),
                me: me.clone(),
                timing: options.timing,
                accept_eula: options.accept_eula,
                dir,
                events,
                reporter,
            }),
            machine: LockMachine::new(settings, mode, 0),
            origin: (Instant::now(), SystemTime::now()),
            answers: mpsc::unbounded_channel(),
            stop: None,
            adopt: None,
            state: Arc::new(Mutex::new(state)),
            config: None,
            server: None,
            console: None,
            server_tx,
            server_rx,
            saves: watch::channel(0).0,
            exit_code: None,
            tunnel: None,
            tunnel_tag: 0,
            uploaded: None,
            published: None,
            error: None,
            set_aside: None,
        };
        shell.tell(Event::Start);
        shell
    }

    /// Now, on the machine's clock: the larger of the steady and the wall
    /// clock since the origin, so time asleep counts even where the steady
    /// clock stops.
    fn now(&self) -> u64 {
        let steady = self.origin.0.elapsed();
        let wall = SystemTime::now()
            .duration_since(self.origin.1)
            .unwrap_or_default();
        u64::try_from(steady.max(wall).as_millis()).unwrap_or(u64::MAX)
    }

    /// Runs until `done` holds for the machine.
    async fn run_until(&mut self, done: impl Fn(&LockMachine) -> bool) {
        // Looked at often, so a lease that ran out while the computer slept
        // is noticed within a second of waking.
        let watch = self.ctx.timing.watch_every();
        while !done(&self.machine) {
            let deadline = self.machine.next_deadline();
            let wait = Duration::from_millis(deadline.saturating_sub(self.now())).min(watch);
            let stopped = async {
                match &mut self.stop {
                    Some(stop) if !*stop.borrow() => stop.changed().await.is_err() || *stop.borrow(),
                    _ => std::future::pending().await,
                }
            };
            let console = async {
                match &mut self.console {
                    Some(console) => console.recv().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                Some(answer) = self.answers.1.recv() => self.take(answer),
                line = console => self.on_console(line),
                true = stopped => self.tell(Event::StopAsked),
                _ = tokio::time::sleep(wait) => self.tell(Event::Tick),
            }
        }
    }

    /// Tells the machine, records its steps, and carries out its orders.
    fn tell(&mut self, event: Event) {
        let orders = self.machine.handle(self.now(), event);
        let origin = self.origin.0;
        trace::machine_steps(self.machine.take_log(), &self.ctx.me.machine, |at| {
            origin + Duration::from_millis(at)
        });
        for order in orders {
            self.carry_out(order);
        }
    }

    fn on_console(&mut self, line: Option<ServerEvent>) {
        match line {
            Some(ServerEvent::Output(line)) => {
                if is_saved_line(&line) {
                    self.saves.send_modify(|n| *n += 1);
                }
                self.ctx.say(HostEvent::Console(line));
            }
            Some(ServerEvent::Ready) => {
                self.ctx.say(HostEvent::Ready {
                    port: network::port(&self.ctx.dir),
                });
                self.tell(Event::ServerReady);
            }
            Some(ServerEvent::Exited(code)) => {
                self.exit_code = code;
                self.server_gone();
            }
            None => self.server_gone(),
        }
    }

    fn server_gone(&mut self) {
        self.console = None;
        self.server = None;
        let _ = self.server_tx.send(None);
        if let Some(code) = self.exit_code.filter(|c| *c != 0) {
            self.ctx.status(format!("The server stopped (exit code {code})"));
        }
        self.tell(Event::ServerExited);
    }

    /// Holds what an answer brings, then tells the machine.
    fn take(&mut self, answer: Answer) {
        let event = match answer {
            Answer::Event(event) => event,
            Answer::Pulled(Ok(pulled)) => {
                let Prepared { base, config, aside } = *pulled;
                if let Some(aside) = aside {
                    self.ctx.say(HostEvent::SetAside(aside));
                }
                self.config = Some(config);
                Event::Pulled { base: base.map(snap_id) }
            }
            Answer::Pulled(Err(error)) => {
                self.error = Some(format!("{error:#}"));
                Event::PullFailed
            }
            Answer::Server(Ok((server, console))) => {
                let _ = self.server_tx.send(Some(server.clone()));
                self.server = Some(server);
                self.console = Some(console);
                Event::ServerStarted
            }
            Answer::Server(Err(error)) => {
                self.error = Some(format!("{error:#}"));
                Event::ServerStartFailed
            }
            Answer::Tunnel(tag, Ok(opened)) if tag == self.tunnel_tag => {
                self.tunnel = Some(opened);
                Event::TunnelOpened
            }
            Answer::Tunnel(tag, Err(error)) if tag == self.tunnel_tag => {
                self.tunnel_down(format!("{error:#}"));
                Event::TunnelOpenFailed
            }
            Answer::Tunnel(_, Ok(stale)) => {
                tokio::spawn(stale.close());
                return;
            }
            Answer::TunnelNews(tag, news) if tag == self.tunnel_tag => match news {
                tunnel::TunnelEvent::Connected => Event::TunnelConnected,
                tunnel::TunnelEvent::Failed(why) => {
                    self.tunnel_down(why);
                    Event::TunnelFailed
                }
            },
            Answer::Probed(tag, result) if tag == self.tunnel_tag => match result {
                Ok(()) => Event::ProbeOk,
                Err(why) => {
                    tracing::debug!("tunnel probe failed: {why}");
                    self.error = Some(why);
                    Event::ProbeFailed
                }
            },
            Answer::Tunnel(..) | Answer::TunnelNews(..) | Answer::Probed(..) => return,
            Answer::Staged(Ok(None)) => Event::Staged { changed: false },
            Answer::Staged(Ok(Some(uploaded))) => {
                self.uploaded = Some(Arc::new(uploaded));
                Event::Staged { changed: true }
            }
            Answer::Staged(Err(error)) => {
                let retry = RemoteError::is_worth_retrying(&error);
                self.save_failed(&error);
                Event::StageFailed { retry }
            }
            Answer::Published(id, Ok(Published::Written(manifest))) => {
                let bytes = self.uploaded.take().map(|u| u.sent).unwrap_or(0);
                self.ctx.say(HostEvent::Saved {
                    files: manifest.files.len(),
                    bytes,
                });
                self.published = Some(manifest);
                Event::ManifestWritten { id }
            }
            Answer::Published(id, Ok(Published::Taken)) => Event::ManifestExists { id },
            Answer::Published(id, Err(error)) => {
                let retry = RemoteError::is_worth_retrying(&error);
                self.save_failed(&error);
                Event::ManifestFailed { id, retry }
            }
            Answer::SetAside(Ok(aside)) => {
                self.ctx.say(HostEvent::SetAside(aside.clone()));
                self.set_aside = Some(aside);
                Event::SetAsideDone
            }
            Answer::SetAside(Err(error)) => {
                self.error = Some(format!("{error:#}"));
                Event::SetAsideFailed
            }
        };
        self.tell(event);
    }

    fn save_failed(&mut self, error: &anyhow::Error) {
        tracing::warn!("saving failed: {error:#}");
        self.error = Some(format!("{error:#}"));
    }

    fn tunnel_down(&mut self, why: String) {
        self.error = Some(why);
    }

    /// Runs `task` in the background; its answer comes back to the loop.
    fn spawn(&self, task: impl std::future::Future<Output = Answer> + Send + 'static) {
        let answers = self.answers.0.clone();
        tokio::spawn(async move {
            let _ = answers.send(task.await);
        });
    }

    /// Carries out one order. Nothing here decides anything.
    fn carry_out(&mut self, order: Order) {
        let ctx = self.ctx.clone();
        let store = ctx.realm.store.clone();
        match order {
            Order::ListLocks { .. }
            | Order::CreateLock { .. }
            | Order::WriteBeat { .. }
            | Order::Release { .. }
            | Order::DeleteOlderLocks { .. } => {
                let state = match order {
                    Order::WriteBeat { said: Said::Saving, .. } => HostState::Saving,
                    Order::WriteBeat { said: Said::Running, .. } => match &self.tunnel {
                        Some(tunnel) => HostState::Running {
                            tunnel: tunnel.tunnel_host.clone(),
                        },
                        None => HostState::Starting,
                    },
                    _ => HostState::Starting,
                };
                let answers = self.answers.0.clone();
                tokio::spawn(async move {
                    if let Some(event) = hostlock::carry_out(&store, &ctx.me, ctx.timing, order, state).await {
                        let _ = answers.send(Answer::Event(event));
                    }
                });
            }
            Order::Pull => self.spawn(async move { Answer::Pulled(prepare(&ctx).await.map(Box::new)) }),
            Order::Adopt => {
                let id = self.adopt.clone();
                let state = self.state.clone();
                self.spawn(async move {
                    Answer::Event(match adopt(&ctx, id, &state).await {
                        Ok(true) => Event::Adopted,
                        Ok(false) => Event::AdoptRefused,
                        Err(_) => Event::AdoptFailed,
                    })
                })
            }
            Order::StartServer => {
                let Some(mut config) = self.config.take() else {
                    self.error = Some("the server is not ready".into());
                    let _ = self.answers.0.send(Answer::Event(Event::ServerStartFailed));
                    return;
                };
                self.spawn(async move { Answer::Server(runner::start(&ctx.launcher, &mut config).await) })
            }
            Order::StopServer => {
                if let Some(server) = self.server.clone() {
                    tokio::spawn(async move { server.stop().await });
                }
            }
            Order::KillServer => {
                if let Some(server) = &self.server {
                    server.kill();
                }
            }
            Order::OpenTunnel => {
                self.tunnel_tag += 1;
                let tag = self.tunnel_tag;
                let port = network::port(&ctx.dir);
                let answers = self.answers.0.clone();
                self.spawn(async move {
                    let opened = tunnel::open(port, move |news| {
                        let _ = answers.send(Answer::TunnelNews(tag, news));
                    })
                    .await;
                    Answer::Tunnel(tag, opened)
                })
            }
            Order::CloseTunnel => {
                self.tunnel_tag += 1;
                if let Some(tunnel) = self.tunnel.take() {
                    tokio::spawn(tunnel.close());
                }
            }
            Order::ProbeTunnel => {
                let tag = self.tunnel_tag;
                let host = self.tunnel.as_ref().map(|t| t.tunnel_host.clone());
                self.spawn(async move {
                    let result = match host {
                        Some(host) => join::probe(&host).await,
                        None => Err("no tunnel".into()),
                    };
                    Answer::Probed(tag, result)
                })
            }
            Order::CheckWorld => {
                let state = self.state.clone();
                self.spawn(async move {
                    let state = state.lock().await;
                    Answer::Event(Event::WorldChecked {
                        changed: snapshot::changed_since(&ctx.dir, &state),
                    })
                })
            }
            Order::Stage { running } => {
                let state = self.state.clone();
                let server = self.server.clone().filter(|_| running);
                let saves = self.saves.subscribe();
                self.spawn(async move { Answer::Staged(stage(&ctx, &state, server, saves).await) })
            }
            Order::Publish { id, parent } => {
                let Some(uploaded) = self.uploaded.clone() else {
                    let _ = self.answers.0.send(Answer::Published(id, Err(anyhow::anyhow!("nothing staged"))));
                    return;
                };
                let state = self.state.clone();
                self.spawn(async move {
                    let mut state = state.lock().await;
                    let by = &ctx.me.name;
                    let published = snapshot::publish(
                        &store,
                        &uploaded,
                        manifest_id(id),
                        parent.map(manifest_id),
                        by,
                        &ctx.dir,
                        &mut state,
                    )
                    .await;
                    Answer::Published(id, published)
                })
            }
            Order::Prune => self.spawn(async move {
                if let Err(error) = snapshot::prune(&store, 10).await {
                    tracing::warn!("could not prune old snapshots: {error:#}");
                }
                Answer::Event(Event::Pruned)
            }),
            Order::SetAside => self.spawn(async move {
                let dir = ctx.dir.clone();
                let aside = tokio::task::spawn_blocking(move || snapshot::set_aside(&dir)).await;
                Answer::SetAside(aside.map_err(anyhow::Error::from).and_then(|r| r))
            }),
            Order::Tell { news } => self.news(news),
        }
    }

    /// Tells the player.
    fn news(&mut self, news: News) {
        let ctx = &self.ctx;
        match news {
            News::Downloading => ctx.status("Downloading the realm"),
            News::StartingServer => ctx.status("Starting the server"),
            News::Ready => {}
            News::OpeningTunnel => ctx.status("Opening the tunnel for friends"),
            News::CheckingTunnel => ctx.status("Checking that friends can reach the tunnel"),
            News::TunnelUp => {
                if let Some(tunnel) = &self.tunnel {
                    ctx.say(HostEvent::Tunnel(tunnel.tunnel_host.clone()));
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
            News::SaveFailed => ctx.say(HostEvent::SaveFailed(self.error.clone().unwrap_or_default())),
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
        if let Some(server) = self.server.take() {
            server.kill();
            server.wait().await;
            let _ = self.server_tx.send(None);
        }
        let error = self.error.clone().unwrap_or_else(|| "unknown error".into());
        let taker = || async {
            hostlock::newest_info(&self.ctx.realm.store).await.unwrap_or(LockInfo {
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

/// Brings the server folder up to date and readies the server.
/// A server folder ready to start.
struct Prepared {
    /// The snapshot it holds.
    base: Option<ManifestId>,
    config: instance::ServerConfig,
    /// Where an older copy of it was set aside, if it was.
    aside: Option<PathBuf>,
}

async fn prepare(ctx: &Ctx) -> Result<Prepared> {
    let pulled = snapshot::pull(&ctx.realm.store, &ctx.dir, Some(&ctx.launcher), &ctx.reporter).await?;
    if pulled.manifest.is_none() && !ctx.dir.join(instance::CONFIG_FILE).is_file() {
        bail!("this realm has no server yet");
    }
    if ctx.accept_eula {
        eula::accept(&ctx.dir)?;
    }
    let id = ctx
        .dir
        .file_name()
        .context("the server folder has no name")?
        .to_string_lossy()
        .to_string();
    let config = instance::load(&ctx.launcher, &crate::ids::ServerId::parse(&id)?)?;
    if !config.eula_accepted(&ctx.launcher) {
        bail!("accept the Minecraft EULA to host");
    }
    Ok(Prepared {
        base: pulled.manifest.as_ref().map(Manifest::id),
        config,
        aside: pulled.set_aside,
    })
}

/// Links this computer's server to the realm, if the realm has no snapshot
/// yet. `false` if it has one.
async fn adopt(ctx: &Ctx, id: Option<crate::ids::ServerId>, state: &Mutex<LocalState>) -> Result<bool> {
    if snapshot::latest(&ctx.realm.store).await?.is_some() {
        return Ok(false);
    }
    let id = id.context("no server to upload")?;
    realm::link(&ctx.launcher, &id, &ctx.realm)?;
    let mut state = state.lock().await;
    *state = LocalState::load(&ctx.dir);
    state.remote = None;
    Ok(true)
}

/// Copies the world aside and uploads its new files. With a running
/// `server`, its own saving is paused while copying, after it has saved
/// everything (`save-all flush`); saving is always turned back on. `None`
/// if nothing differs from the snapshot the world builds on.
async fn stage(
    ctx: &Ctx,
    state: &Mutex<LocalState>,
    server: Option<RunningServer>,
    mut saves: watch::Receiver<u64>,
) -> Result<Option<Uploaded>> {
    let mut state = state.lock().await;
    let staged = match &server {
        None => snapshot::stage(&ctx.dir, &mut state).await?,
        Some(server) => {
            let before = *saves.borrow_and_update();
            server.send("save-off").await?;
            let staged = async {
                server.send("save-all flush").await?;
                let saved = tokio::time::timeout(Duration::from_secs(60), async {
                    saves.wait_for(|n| *n > before).await.is_ok()
                })
                .await;
                match saved {
                    Ok(true) => snapshot::stage(&ctx.dir, &mut state).await,
                    Ok(false) => bail!("the server stopped while saving"),
                    Err(_) => bail!("the server did not finish saving within a minute"),
                }
            }
            .await;
            let _ = server.send("save-on").await;
            staged?
        }
    };
    if staged.unchanged_from(state.remote.as_ref()) {
        return Ok(None);
    }
    let uploaded = snapshot::upload_files(
        &ctx.realm.store,
        &ctx.dir,
        &state,
        staged,
        Some(&ctx.launcher),
        &ctx.reporter,
    )
    .await?;
    Ok(Some(uploaded))
}

/// Console lines that mean a save finished: 1.13 on, 1.7 to 1.12, and older.
fn is_saved_line(line: &str) -> bool {
    line.contains("Saved the game")
        || line.contains("Saved the world")
        || line.contains("Save complete")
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
