//! The shell around the host lock machine. A loop waits for the next event
//! or the machine's next deadline, tells the machine, and runs each order it
//! gives. It holds no lease and makes no choice beyond routing: which task
//! runs an order, and which event its answer becomes. The work itself is in
//! `work.rs`; what the player reads is in `host.rs`.
//!
//! CI keeps this file honest (`scripts/check-shell.sh`): it reads no clock
//! but [`Clock::now`], and names no lease, lock number or staleness.

use super::clock::Clock;
use super::work::{self, Prepared, Process, ShellTunnel};
use super::{Ask, Ctx, HostEvent, HostOptions, Sharing};
use crate::Launcher;
use crate::net::tunnel::{ServerPort, TunnelEvent};
use crate::progress::Reporter;
use crate::realm::Realm;
use crate::realm::hostlock::Me;
use crate::realm::snap_id;
use crate::realm::snapshot::{LocalState, Manifest, Uploaded};
use crate::server::folder::Folder;
use crate::server::runner::{RunningServer, ServerEvent};
use crate::server::{instance, network};
use baleya_lock::{Event, LockMachine, Mode, Order, Settings, SnapId};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, mpsc, watch};

/// What an order's task brings back: an event for the machine, and maybe
/// something for the shell to hold.
pub(super) enum Answer {
    Event(Event),
    /// A step failed: the event, and why, for the player.
    Failed(Event, String),
    Pulled(Box<Prepared>),
    Server(RunningServer, mpsc::UnboundedReceiver<ServerEvent>),
    Tunnel(u64, Result<ShellTunnel, String>),
    TunnelNews(u64, TunnelEvent),
    Probed(u64, Result<(), String>),
    Staged(Uploaded),
    Published(SnapId, Manifest),
    SetAside(PathBuf),
    Nothing,
}

pub(super) struct Shell {
    pub(super) ctx: Arc<Ctx>,
    pub(super) machine: LockMachine,
    clock: Clock,
    answers: (
        mpsc::UnboundedSender<Answer>,
        mpsc::UnboundedReceiver<Answer>,
    ),
    pub(super) stop: Option<watch::Receiver<Option<Ask>>>,
    pub(super) adopt: Option<crate::ids::ServerId>,
    state: Arc<Mutex<LocalState>>,
    config: Option<instance::ServerConfig>,
    pub(super) server: Process,
    console: Option<mpsc::UnboundedReceiver<ServerEvent>>,
    pub(super) server_tx: watch::Sender<Option<RunningServer>>,
    pub(super) server_rx: watch::Receiver<Option<RunningServer>>,
    saves: watch::Sender<u64>,
    exit_code: Option<i32>,
    pub(super) tunnel: Option<ShellTunnel>,
    sharing: Sharing,
    /// Where the current tunnel leads: the tunnel opens before the server
    /// starts, and learns its port once it has.
    tunnel_port: ServerPort,
    /// Which tunnel answers are about; older ones are dropped.
    tunnel_tag: u64,
    uploaded: Option<Arc<Uploaded>>,
    pub(super) published: Option<Manifest>,
    /// Why the last failed step failed, for the player.
    pub(super) error: Option<String>,
    pub(super) set_aside: Option<PathBuf>,
}

impl Shell {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        launcher: &Launcher,
        realm: &Realm,
        me: &Me,
        options: HostOptions,
        mode: Mode,
        folder: Folder,
        events: mpsc::UnboundedSender<HostEvent>,
        reporter: Reporter,
    ) -> Self {
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let settings = Settings {
            timing: options.timing.machine(),
            tunnel: !matches!(options.tunnel, Sharing::Off),
            check_every: ms(options.check_every),
            min_gap: ms(options.min_gap),
        };
        let (server_tx, server_rx) = watch::channel(None);
        let state = LocalState::load(folder.dir());
        let mut shell = Self {
            ctx: Arc::new(Ctx {
                launcher: launcher.clone(),
                realm: realm.clone(),
                me: me.clone(),
                timing: options.timing,
                accept_eula: options.accept_eula,
                folder,
                events,
                reporter,
            }),
            machine: LockMachine::new(settings, mode, 0),
            clock: Clock::start(),
            answers: mpsc::unbounded_channel(),
            stop: None,
            adopt: None,
            state: Arc::new(Mutex::new(state)),
            config: None,
            server: Process::default(),
            console: None,
            server_tx,
            server_rx,
            saves: watch::channel(0).0,
            exit_code: None,
            tunnel: None,
            sharing: options.tunnel,
            tunnel_port: ServerPort::later(),
            tunnel_tag: 0,
            uploaded: None,
            published: None,
            error: None,
            set_aside: None,
        };
        shell.tell(Event::Start);
        shell
    }

    /// Runs until `done` holds for the machine.
    pub(super) async fn run_until(&mut self, done: impl Fn(&LockMachine) -> bool) {
        // Looked at often, so time that passed while the computer slept is
        // noticed within a second of waking.
        let watch = self.ctx.timing.watch_every();
        while !done(&self.machine) {
            let deadline = self.machine.next_deadline();
            let wait = Duration::from_millis(deadline.saturating_sub(self.clock.now())).min(watch);
            // What the person asked; nothing if the `Hosting` was dropped.
            let asked = async {
                match &mut self.stop {
                    Some(stop) => match stop.changed().await {
                        Ok(()) => *stop.borrow_and_update(),
                        Err(_) => None,
                    },
                    None => std::future::pending().await,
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
                asked = asked => match asked {
                    Some(Ask::Force) => self.tell(Event::ForceStop),
                    Some(Ask::Stop) => self.tell(Event::StopAsked),
                    None => {
                        self.stop = None;
                        self.tell(Event::StopAsked);
                    }
                },
                _ = tokio::time::sleep(wait) => self.tell(Event::Tick),
            }
        }
    }

    /// Tells the machine, logs its steps, and carries out its orders.
    fn tell(&mut self, event: Event) {
        let orders = self.machine.handle(self.clock.now(), event);
        for step in self.machine.take_log() {
            tracing::debug!(target: "baleya::hostlock", ?step, "lock step");
        }
        for order in orders {
            self.carry_out(order);
        }
    }

    fn on_console(&mut self, line: Option<ServerEvent>) {
        match line {
            Some(ServerEvent::Output(line)) => {
                if work::is_saved_line(&line) {
                    self.saves.send_modify(|n| *n += 1);
                }
                self.ctx.say(HostEvent::Console(line));
            }
            Some(ServerEvent::Ready) => {
                self.ctx.say(HostEvent::Ready {
                    port: network::port(self.ctx.folder.dir()),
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
        self.server.take();
        let _ = self.server_tx.send(None);
        if let Some(code) = self.exit_code.filter(|c| *c != 0) {
            self.ctx
                .status(format!("The server stopped (exit code {code})"));
        }
        self.tell(Event::ServerExited);
    }

    /// Holds what an answer brings, then tells the machine.
    fn take(&mut self, answer: Answer) {
        let current = |tag: u64| tag == self.tunnel_tag;
        let event = match answer {
            Answer::Event(event) => event,
            Answer::Failed(event, why) => {
                self.error = Some(why);
                event
            }
            Answer::Pulled(pulled) => {
                let Prepared {
                    base,
                    config,
                    aside,
                } = *pulled;
                if let Some(aside) = aside {
                    self.ctx.say(HostEvent::SetAside(aside));
                }
                self.config = Some(config);
                Event::Pulled {
                    base: base.map(snap_id),
                }
            }
            Answer::Server(server, console) => {
                let _ = self.server_tx.send(Some(server.clone()));
                self.server.started(server, &self.ctx);
                self.console = Some(console);
                // Starting fixed the server's port.
                self.tunnel_port.set(network::port(self.ctx.folder.dir()));
                Event::ServerStarted
            }
            Answer::Tunnel(tag, Ok(opened)) if current(tag) => {
                self.tunnel = Some(opened);
                Event::TunnelOpened
            }
            Answer::Tunnel(tag, Err(why)) if current(tag) => {
                self.error = Some(why);
                Event::TunnelOpenFailed
            }
            Answer::Tunnel(_, Ok(old)) => {
                tokio::spawn(old.close());
                return;
            }
            Answer::TunnelNews(tag, news) if current(tag) => match news {
                TunnelEvent::Connected => Event::TunnelConnected,
                TunnelEvent::Failed(why) => {
                    self.error = Some(why);
                    Event::TunnelFailed
                }
            },
            Answer::Probed(tag, result) if current(tag) => match result {
                Ok(()) => Event::ProbeOk,
                Err(why) => {
                    tracing::debug!("tunnel probe failed: {why}");
                    self.error = Some(why);
                    Event::ProbeFailed
                }
            },
            Answer::Tunnel(..) | Answer::TunnelNews(..) | Answer::Probed(..) => return,
            Answer::Staged(uploaded) => {
                self.uploaded = Some(Arc::new(uploaded));
                Event::Staged { changed: true }
            }
            Answer::Published(id, manifest) => {
                let bytes = self.uploaded.take().map(|u| u.sent).unwrap_or(0);
                let files = manifest.files.len();
                self.ctx.say(HostEvent::Saved { files, bytes });
                self.published = Some(manifest);
                Event::ManifestWritten { id }
            }
            Answer::SetAside(aside) => {
                self.ctx.say(HostEvent::SetAside(aside.clone()));
                self.set_aside = Some(aside);
                Event::SetAsideDone
            }
            Answer::Nothing => return,
        };
        self.tell(event);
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
        let state = self.state.clone();
        match order {
            Order::ListLocks { .. }
            | Order::CreateLock { .. }
            | Order::WriteBeat { .. }
            | Order::Release { .. }
            | Order::DeleteOlderLocks { .. } => {
                let said =
                    work::host_state(&order, self.tunnel.as_ref().map(ShellTunnel::tunnel_host));
                self.spawn(work::lock(ctx, order, said))
            }
            Order::Pull => self.spawn(work::pull(ctx, state)),
            Order::Adopt => self.spawn(work::adopt(ctx, self.adopt.clone(), state)),
            Order::StartServer => {
                let config = self.config.take();
                self.spawn(work::start_server(ctx, config))
            }
            Order::StopServer => self.server.stop(&self.ctx),
            Order::KillServer => self.server.kill(),
            Order::OpenTunnel => {
                self.tunnel_tag += 1;
                let tag = self.tunnel_tag;
                // A new tunnel leads to the server that runs now, if any.
                let (port, open) = work::share(&self.sharing, tag, self.answers.0.clone());
                self.tunnel_port = port;
                if self.server.get().is_some() {
                    self.tunnel_port.set(network::port(self.ctx.folder.dir()));
                }
                self.spawn(open)
            }
            Order::CloseTunnel => {
                self.tunnel_tag += 1;
                if let Some(tunnel) = self.tunnel.take() {
                    tokio::spawn(tunnel.close());
                }
            }
            Order::ProbeTunnel => {
                let host = self.tunnel.as_ref().map(|t| t.tunnel_host().clone());
                self.spawn(work::probe(self.tunnel_tag, host))
            }
            Order::CheckWorld => self.spawn(work::check_world(ctx, state)),
            Order::Stage { running, force } => {
                let server = self.server.get().cloned().filter(|_| running);
                let saves = self.saves.subscribe();
                self.spawn(work::stage(ctx, state, server, saves, force))
            }
            Order::Publish { id, parent } => {
                let uploaded = self.uploaded.clone();
                self.spawn(work::publish(ctx, state, uploaded, id, parent))
            }
            Order::Prune => self.spawn(work::prune(ctx)),
            Order::SetAside => self.spawn(work::set_aside(ctx)),
            Order::Tell { news } => self.news(news),
        }
    }
}
