//! Application state shared by every view.
//!
//! Views hold an `Entity<AppState>` and observe it. All long operations (creating
//! servers, installing mods, running servers) are started here, so their
//! progress survives navigating between pages.

use crate::state::prefs::Prefs;
use crate::system::runtime;
use baleya_core::content::modpack::{self, ModpackInstall};
use baleya_core::ids::ServerId;
use baleya_core::net::join::{self, JoinTarget};
use baleya_core::net::tunnel::{self, HostTunnel, TunnelEvent};
use baleya_core::server::folder::Folder;
use baleya_core::server::instance::{self, NewServer, ServerConfig};
use baleya_core::server::runner::{self, RunningServer, ServerEvent};
use baleya_core::server::stats::{self, PlayerEvent};
use baleya_core::{
    Launcher, Progress, Reporter, Source, content::mods, server::eula, server::network,
};
use gpui_kit::*;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

pub mod prefs;
mod realms;
mod update;

pub use realms::{Auth, RealmStatus, RealmView};
pub use update::UpdateState;

/// Console lines kept per server. Older lines are dropped; the full log is in
/// the server's `logs/` folder.
const CONSOLE_LIMIT: usize = 5_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Page {
    Servers,
    Server(ServerId),
    /// Browse modpacks to create a server from.
    DiscoverModpacks,
    /// Browse mods to add to this server.
    DiscoverMods(ServerId),
    /// How to use Baleya.
    Guide,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunStatus {
    Starting,
    /// A realm's server is up, but friends cannot join until the tunnel
    /// connects.
    Opening,
    Running,
    Stopping,
    /// A realm's server stopped; its world is uploading.
    Saving,
    Stopped,
    Crashed,
}

impl RunStatus {
    pub fn label(self) -> &'static str {
        match self {
            RunStatus::Starting => "Starting",
            RunStatus::Opening => "Opening tunnel",
            RunStatus::Running => "Running",
            RunStatus::Stopping => "Stopping",
            RunStatus::Saving => "Saving",
            RunStatus::Stopped => "Stopped",
            RunStatus::Crashed => "Crashed",
        }
    }

    pub fn is_live(self) -> bool {
        matches!(
            self,
            RunStatus::Starting
                | RunStatus::Opening
                | RunStatus::Running
                | RunStatus::Stopping
                | RunStatus::Saving
        )
    }
}

/// Sharing a running server over the internet (see `baleya_core::net::tunnel`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TunnelState {
    Off,
    /// Asking Cloudflare for a tunnel.
    Opening,
    /// Has a share code; registering with Cloudflare.
    Registering(SharedString),
    /// Friends can join with this share code.
    Ready(SharedString),
    Failed(SharedString),
}

/// What runs a live server. A server runs either on its own or as a hosted
/// realm, never both.
enum Runner {
    /// Starting on its own; the process is not up yet.
    Launching,
    /// A server on this computer only, maybe shared through a tunnel.
    Local {
        server: RunningServer,
        tunnel: Option<HostTunnel>,
        stage: LocalStage,
    },
    /// A realm this computer hosts; its server and tunnel live inside.
    Realm {
        hosting: baleya_core::realm::host::Hosting,
        stage: RealmStage,
    },
}

/// How far a local server is. It has no tunnel stage and nothing to save
/// to OneDrive, so it cannot be "opening" or "saving".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalStage {
    Starting,
    Running,
    Stopping,
}

/// How far a hosted realm is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RealmStage {
    Starting,
    /// The server is up, but friends cannot join until the tunnel connects.
    Opening,
    Running,
    Stopping,
    /// The server stopped; its world is uploading.
    Saving,
}

/// A server while it runs. Players, the tunnel and the start time exist
/// only here, so a stopped server cannot have any.
pub struct Live {
    runner: Runner,
    /// When it started.
    pub since: Instant,
    /// The port it listens on, once known.
    pub port: Option<u16>,
    /// Players online now, read from the console.
    pub players: BTreeSet<String>,
    pub tunnel: TunnelState,
    /// Uploading or downloading the realm: what and how far.
    pub progress: Option<(SharedString, f32)>,
}

/// Whether a server runs.
pub enum Run {
    /// Not running. `crashed` when it last exited with an error.
    Stopped {
        crashed: bool,
    },
    Live(Box<Live>),
}

/// A server that is running, or ran since Baleya started.
pub struct Session {
    /// The console, kept across runs.
    pub lines: VecDeque<SharedString>,
    pub run: Run,
}

impl Session {
    fn new() -> Self {
        Self {
            lines: VecDeque::new(),
            run: Run::Stopped { crashed: false },
        }
    }

    /// Starts a run.
    fn start(&mut self, runner: Runner, tunnel: TunnelState) {
        self.end(false);
        self.run = Run::Live(Box::new(Live {
            runner,
            since: Instant::now(),
            port: None,
            players: BTreeSet::new(),
            tunnel,
            progress: None,
        }));
    }

    /// Ends the run: a local server's tunnel closes.
    fn end(&mut self, crashed: bool) {
        let ended = std::mem::replace(&mut self.run, Run::Stopped { crashed });
        if let Run::Live(live) = ended
            && let Runner::Local {
                tunnel: Some(tunnel),
                ..
            } = live.runner
        {
            runtime::spawn(async move {
                tunnel.close().await;
                Ok(())
            });
        }
    }

    pub fn live(&self) -> Option<&Live> {
        match &self.run {
            Run::Live(live) => Some(live),
            Run::Stopped { .. } => None,
        }
    }

    pub fn live_mut(&mut self) -> Option<&mut Live> {
        match &mut self.run {
            Run::Live(live) => Some(live),
            Run::Stopped { .. } => None,
        }
    }

    pub fn status(&self) -> RunStatus {
        match &self.run {
            Run::Stopped { crashed: false } => RunStatus::Stopped,
            Run::Stopped { crashed: true } => RunStatus::Crashed,
            Run::Live(live) => live.status(),
        }
    }

    /// The port the server listens on, once started.
    pub fn port(&self) -> Option<u16> {
        self.live()?.port
    }

    fn runner(&self) -> Option<&Runner> {
        Some(&self.live()?.runner)
    }

    /// The Java process, while it runs.
    pub fn pid(&self) -> Option<u32> {
        match &self.live()?.runner {
            Runner::Launching => None,
            Runner::Local { server, .. } => server.pid(),
            Runner::Realm { hosting, .. } => hosting.pid(),
        }
    }
}

impl Live {
    fn status(&self) -> RunStatus {
        match &self.runner {
            Runner::Launching => RunStatus::Starting,
            Runner::Local { stage, .. } => match stage {
                LocalStage::Starting => RunStatus::Starting,
                LocalStage::Running => RunStatus::Running,
                LocalStage::Stopping => RunStatus::Stopping,
            },
            Runner::Realm { stage, .. } => match stage {
                RealmStage::Starting => RunStatus::Starting,
                RealmStage::Opening => RunStatus::Opening,
                RealmStage::Running => RunStatus::Running,
                RealmStage::Stopping => RunStatus::Stopping,
                RealmStage::Saving => RunStatus::Saving,
            },
        }
    }

    /// A hosted realm's stage; `None` for a local server.
    pub fn realm_stage(&self) -> Option<RealmStage> {
        match &self.runner {
            Runner::Realm { stage, .. } => Some(*stage),
            _ => None,
        }
    }

    /// Moves a hosted realm on; does nothing to a local server.
    pub fn set_realm_stage(&mut self, to: RealmStage) {
        if let Runner::Realm { stage, .. } = &mut self.runner {
            *stage = to;
        }
    }
}

/// An install or other long operation, shown in the sidebar.
#[derive(Clone)]
pub struct Job {
    pub id: u64,
    pub title: SharedString,
    /// The project being installed, if any. Titles are not unique,
    /// so the Discover page matches jobs by this instead.
    pub project: Option<(Source, String)>,
    pub state: JobState,
}

/// A job runs until it succeeds (and leaves the list) or fails (and stays,
/// with the reason, until dismissed).
#[derive(Clone)]
pub enum JobState {
    Running(Progress),
    Failed(SharedString),
}

pub struct AppState {
    launcher: Launcher,
    pub page: Page,
    pub servers: Vec<ServerConfig>,
    pub sessions: HashMap<ServerId, Session>,
    pub jobs: Vec<Job>,
    next_job: u64,
    /// The last error a user action produced, shown as a notification.
    pub notice: Option<(SharedString, bool)>,
    pub prefs: Prefs,
    /// A server page to open on its Mods tab: set after creating a modded
    /// server, which starts with no mods.
    pub open_mods_for: Option<ServerId>,
    /// The user asked to quit while servers ran. Baleya stops them and quits
    /// once all have exited.
    pub quitting: bool,
    /// Where the join proxy on `localhost:35565` leads: the realm picked
    /// last, or the one this computer hosts.
    pub join_target: JoinTarget,
    /// Why the join proxy is not running, if it is not.
    pub proxy_error: Option<SharedString>,
    pub auth: Auth,
    drive: Option<baleya_core::microsoft::onedrive::Drive>,
    pub realms: Vec<RealmView>,
    pub realms_loaded: bool,
    realms_loading: bool,
    pub realms_error: Option<SharedString>,
    polling: bool,
    /// The realm `localhost:35565` leads to.
    pub playing: Option<String>,
    /// The one realm this computer hosts, from the click on Host until
    /// hosting ends. A computer hosts one realm at a time.
    pub hosting: Option<String>,
    /// The tunnel kept open while signed in, so hosting need not wait for
    /// Cloudflare to route a new one. Its standing says whether friends can
    /// reach this computer.
    pub launcher_tunnel: Option<baleya_core::net::tunnel::LauncherTunnel>,
    /// Servers being uploaded as realms.
    pub uploading: std::collections::HashSet<ServerId>,
    /// A newer Baleya, if one was found.
    pub update: UpdateState,
}

async fn futures_wait(handles: &[RunningServer]) {
    for handle in handles {
        handle.wait().await;
    }
}

impl AppState {
    pub fn new(launcher: Launcher) -> Self {
        let servers = instance::list(&launcher).unwrap_or_default();
        let prefs = Prefs::load(launcher.dirs().root());
        // Said once, on the launch after a crash.
        let crashed = baleya_core::logs::take_crash(launcher.dirs(), "baleya").map(|what| {
            SharedString::from(format!(
                "Baleya closed after an error last time: {what}. The details are in \
                 the log; the Guide page has a button that opens it."
            ))
        });
        Self {
            launcher,
            page: Page::Servers,
            servers,
            sessions: HashMap::new(),
            jobs: Vec::new(),
            next_job: 0,
            notice: crashed.map(|message| (message, true)),
            prefs,
            open_mods_for: None,
            quitting: false,
            join_target: JoinTarget::default(),
            proxy_error: None,
            auth: Auth::SignedOut,
            drive: None,
            realms: Vec::new(),
            realms_loaded: false,
            realms_loading: false,
            realms_error: None,
            polling: false,
            playing: None,
            hosting: None,
            launcher_tunnel: None,
            uploading: Default::default(),
            update: UpdateState::None,
        }
    }

    /// Starts the join proxy on `localhost:35565`. It runs while Baleya does.
    pub fn start_join_proxy(&mut self, cx: &mut Context<Self>) {
        let target = self.join_target.clone();
        let serving = runtime::run(async move {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", join::PROXY_PORT))
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Port {} is in use ({e}), so friends' servers cannot be joined. \
                         Is another copy of Baleya open?",
                        join::PROXY_PORT
                    )
                })?;
            join::serve(listener, target).await
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = serving.await {
                let _ = this.update(cx, |this, cx| {
                    this.proxy_error = Some(format!("{error:#}").into());
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Opens a tunnel to the running server `id`, on `port`.
    pub fn open_tunnel(&mut self, id: &ServerId, cx: &mut Context<Self>) {
        let Some(live) = self.sessions.get_mut(id).and_then(Session::live_mut) else {
            return;
        };
        let Some(port) = live.port else {
            return;
        };
        if !matches!(live.runner, Runner::Local { tunnel: None, .. }) {
            return;
        }
        live.tunnel = TunnelState::Opening;
        cx.notify();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<TunnelEvent>();
        let opened = runtime::run(async move {
            tunnel::open(port, move |event| {
                let _ = tx.send(event);
            })
            .await
        });
        let id = id.clone();
        cx.spawn(async move |this, cx| {
            let result = opened.await;
            let keep = this.update(cx, |this, cx| {
                let live = this.sessions.get_mut(&id).and_then(Session::live_mut);
                match (result, live) {
                    (
                        Ok(handle),
                        Some(Live {
                            runner: Runner::Local { tunnel, .. },
                            tunnel: state,
                            ..
                        }),
                    ) => {
                        *state = TunnelState::Registering(handle.share_code.clone().into());
                        *tunnel = Some(handle);
                        cx.notify();
                        true
                    }
                    (Ok(handle), _) => {
                        // The server stopped meanwhile.
                        runtime::spawn(async move {
                            handle.close().await;
                            Ok(())
                        });
                        false
                    }
                    (Err(error), live) => {
                        if let Some(live) = live {
                            live.tunnel = TunnelState::Failed(format!("{error:#}").into());
                        }
                        cx.notify();
                        false
                    }
                }
            });
            if !matches!(keep, Ok(true)) {
                return;
            }
            while let Some(event) = rx.recv().await {
                let alive = this.update(cx, |this, cx| {
                    let Some(live) = this.sessions.get_mut(&id).and_then(Session::live_mut) else {
                        return;
                    };
                    let code = match &live.tunnel {
                        TunnelState::Registering(code) | TunnelState::Ready(code) => code.clone(),
                        _ => return,
                    };
                    live.tunnel = match event {
                        TunnelEvent::Connected => TunnelState::Ready(code),
                        TunnelEvent::Failed(error) => {
                            if let Runner::Local { tunnel, .. } = &mut live.runner {
                                *tunnel = None;
                            }
                            TunnelState::Failed(error.into())
                        }
                    };
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    pub fn save_prefs(&self) {
        self.prefs.save(self.launcher.dirs().root());
    }

    /// Remembers that the user agreed to the Minecraft EULA. Called when they
    /// tick the box, so they are asked once, not for every server.
    pub fn agree_to_eula(&mut self) {
        if !self.prefs.eula_agreed {
            self.prefs.eula_agreed = true;
            self.save_prefs();
        }
    }

    pub fn launcher(&self) -> &Launcher {
        &self.launcher
    }

    pub fn server(&self, id: &ServerId) -> Option<&ServerConfig> {
        self.servers.iter().find(|s| s.id == *id)
    }

    pub fn status(&self, id: &ServerId) -> RunStatus {
        self.sessions
            .get(id)
            .map_or(RunStatus::Stopped, Session::status)
    }

    pub fn navigate(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.page != page {
            self.page = page;
            cx.notify();
        }
    }

    pub fn reload_servers(&mut self, cx: &mut Context<Self>) {
        match instance::list(&self.launcher) {
            Ok(servers) => self.servers = servers,
            Err(error) => self.notify_error(format!("Could not read servers: {error:#}")),
        }
        cx.notify();
    }

    /// Replaces one server's config after it was edited and saved.
    pub fn update_server(&mut self, config: ServerConfig, cx: &mut Context<Self>) {
        if let Some(slot) = self.servers.iter_mut().find(|s| s.id == config.id) {
            *slot = config;
        }
        cx.notify();
    }

    /// Shows an error to the user, and writes it to the log.
    pub fn notify_error(&mut self, message: impl Into<SharedString>) {
        let message = message.into();
        tracing::warn!("shown to the user: {message}");
        self.notice = Some((message, true));
    }

    pub fn notify_info(&mut self, message: impl Into<SharedString>) {
        self.notice = Some((message.into(), false));
    }

    pub fn take_notice(&mut self) -> Option<(SharedString, bool)> {
        self.notice.take()
    }

    // -----------------------------------------------------------------------
    // Jobs
    // -----------------------------------------------------------------------

    /// Starts a background job. `work` gets a progress reporter; its result is
    /// handed to `done` on the main thread.
    fn start_job<T, W, F, D>(
        &mut self,
        title: String,
        project: Option<(Source, String)>,
        work: W,
        done: D,
        cx: &mut Context<Self>,
    ) where
        T: Send + 'static,
        W: FnOnce(Reporter) -> F,
        F: std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
        D: FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    {
        let id = self.next_job;
        self.next_job += 1;
        self.jobs.push(Job {
            id,
            title: title.clone().into(),
            project,
            state: JobState::Running(Progress {
                message: "Starting".into(),
                fraction: None,
            }),
        });
        cx.notify();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Progress>();
        let reporter: Reporter = Arc::new(move |p| {
            let _ = tx.send(p);
        });
        let result = runtime::run(work(reporter));

        // Forward progress to the job while it runs.
        cx.spawn(async move |this, cx| {
            while let Some(mut progress) = rx.recv().await {
                // Skip ahead to the newest update so a fast download does not
                // queue up thousands of redraws.
                while let Ok(newer) = rx.try_recv() {
                    progress = newer;
                }
                let alive = this.update(cx, |this, cx| {
                    // A failed job keeps its reason, whatever arrives late.
                    if let Some(job) = this.jobs.iter_mut().find(|j| j.id == id)
                        && let JobState::Running(shown) = &mut job.state
                    {
                        *shown = progress;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |this, cx| {
            let result = result.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(value) => {
                        this.jobs.retain(|j| j.id != id);
                        done(this, value, cx);
                    }
                    Err(error) => {
                        if let Some(job) = this.jobs.iter_mut().find(|j| j.id == id) {
                            job.state = JobState::Failed(format!("{error:#}").into());
                        }
                        this.notify_error(format!("{title} failed: {error:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn dismiss_job(&mut self, id: u64, cx: &mut Context<Self>) {
        self.jobs.retain(|j| j.id != id);
        cx.notify();
    }

    pub fn create_server(&mut self, new: NewServer, cx: &mut Context<Self>) {
        let launcher = self.launcher.clone();
        let title = format!("Creating {}", new.name);
        let modded = new.loader.supports_mods();
        self.start_job(
            title,
            None,
            move |reporter| async move { instance::create(&launcher, new, &reporter).await },
            move |this, config: ServerConfig, cx| {
                let id = config.id.clone();
                this.notify_info(format!("{} is ready", config.name));
                this.reload_servers(cx);
                if this.drive.is_some() {
                    this.upload_as_realm(&id, cx);
                }
                if modded {
                    this.open_mods_for = Some(id.clone());
                }
                this.navigate(Page::Server(id), cx);
            },
            cx,
        );
    }

    pub fn install_modpack(
        &mut self,
        request: ModpackInstall,
        title: String,
        cx: &mut Context<Self>,
    ) {
        let launcher = self.launcher.clone();
        let project = request
            .source
            .project()
            .map(|(source, id)| (source, id.to_string()));
        self.start_job(
            format!("Installing {title}"),
            project,
            move |reporter| async move { modpack::install(&launcher, request, &reporter).await },
            |this, config: ServerConfig, cx| {
                let id = config.id.clone();
                this.notify_info(format!("{} is ready", config.name));
                this.reload_servers(cx);
                if this.drive.is_some() {
                    this.upload_as_realm(&id, cx);
                }
                this.navigate(Page::Server(id), cx);
            },
            cx,
        );
    }

    pub fn install_mod(
        &mut self,
        server_id: &ServerId,
        source: Source,
        project_id: String,
        title: String,
        cx: &mut Context<Self>,
    ) {
        let Some(mut config) = self.server(server_id).cloned() else {
            return;
        };
        let launcher = self.launcher.clone();
        self.start_job(
            format!("Installing {title}"),
            Some((source, project_id.clone())),
            move |reporter| async move {
                let installed =
                    mods::install(&launcher, &mut config, source, &project_id, &reporter).await?;
                Ok((config, installed))
            },
            |this, (config, installed): (ServerConfig, Vec<String>), cx| {
                this.notify_info(format!("Installed {}", installed.join(", ")));
                this.update_server(config, cx);
            },
            cx,
        );
    }

    pub fn is_installing(&self, source: Source, project_id: &str) -> bool {
        self.jobs.iter().any(|j| {
            matches!(j.state, JobState::Running(_))
                && j.project
                    .as_ref()
                    .is_some_and(|(s, id)| *s == source && id == project_id)
        })
    }

    // -----------------------------------------------------------------------
    // Running servers
    // -----------------------------------------------------------------------

    pub fn start_server(&mut self, id: &ServerId, cx: &mut Context<Self>) {
        if self.status(id).is_live() {
            return;
        }
        // A realm's server: host the realm.
        if let Some(key) = self.realm_of_server(id).map(|r| r.realm.key.clone()) {
            self.host_realm(&key, cx);
            return;
        }
        if self.is_realm_server(id) && self.drive.is_some() && !self.realms_loaded {
            self.notify_error("Baleya is still loading your realms; try again in a moment");
            cx.notify();
            return;
        }
        let Some(mut config) = self.server(id).cloned() else {
            return;
        };
        let launcher = self.launcher.clone();
        // Agreed once in Baleya: servers made before that, or imported, get
        // their eula.txt now.
        if self.prefs.eula_agreed
            && !config.eula_accepted(&launcher)
            && let Err(error) = eula::accept(&config.dir(&launcher))
        {
            self.notify_error(format!("Could not save eula.txt: {error}"));
        }
        let id = id.clone();
        let session = self.sessions.entry(id.clone()).or_insert_with(Session::new);
        session.start(Runner::Launching, TunnelState::Off);
        session
            .lines
            .push_back(format!("Starting {}…", config.name).into());
        cx.notify();

        let started = runtime::run(async move {
            let doing = format!("running {}", config.name);
            let folder = Folder::take(&config.dir(&launcher), &doing)?;
            let (handle, events) = runner::start(&launcher, &mut config, &folder).await?;
            Ok((config, handle, events))
        });
        cx.spawn(async move |this, cx| {
            let (config, handle, mut events) = match started.await {
                Ok(started) => started,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(session) = this.sessions.get_mut(&id) {
                            session.end(true);
                            session
                                .lines
                                .push_back(format!("Could not start: {error:#}").into());
                        }
                        this.notify_error(format!("Could not start the server: {error:#}"));
                        cx.notify();
                    });
                    return;
                }
            };
            let _ = this.update(cx, |this, cx| {
                let port = network::port(&config.dir(this.launcher()));
                this.update_server(config, cx);
                if let Some(live) = this.sessions.get_mut(&id).and_then(Session::live_mut) {
                    live.runner = Runner::Local {
                        server: handle,
                        tunnel: None,
                        stage: LocalStage::Starting,
                    };
                    live.port = Some(port);
                }
                // Share it over the internet right away, so the code is
                // ready by the time the server is.
                this.open_tunnel(&id, cx);
            });

            while let Some(event) = events.recv().await {
                let mut batch = vec![event];
                while let Ok(more) = events.try_recv() {
                    batch.push(more);
                }
                let alive = this.update(cx, |this, cx| {
                    let Some(session) = this.sessions.get_mut(&id) else {
                        return;
                    };
                    for event in batch {
                        match event {
                            ServerEvent::Output(line) => {
                                if let Some(live) = session.live_mut() {
                                    match stats::player_event(&line) {
                                        Some(PlayerEvent::Joined(name)) => {
                                            live.players.insert(name);
                                        }
                                        Some(PlayerEvent::Left(name)) => {
                                            live.players.remove(&name);
                                        }
                                        None => {}
                                    }
                                }
                                session.lines.push_back(line.into());
                                if session.lines.len() > CONSOLE_LIMIT {
                                    session.lines.pop_front();
                                }
                            }
                            ServerEvent::Ready => {
                                if let Some(Live {
                                    runner: Runner::Local { stage, .. },
                                    ..
                                }) = session.live_mut()
                                {
                                    *stage = LocalStage::Running;
                                }
                            }
                            ServerEvent::Exited(code) => {
                                let stopping = session.live().is_some_and(|live| {
                                    matches!(
                                        &live.runner,
                                        Runner::Local { server, .. } if server.is_stopping()
                                    )
                                });
                                session.end(code != Some(0) && !stopping);
                                let code = code.map_or("none".to_string(), |c| c.to_string());
                                session
                                    .lines
                                    .push_back(format!("Server stopped (exit code {code})").into());
                            }
                        }
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    pub fn stop_server(&mut self, id: &ServerId, cx: &mut Context<Self>) {
        let Some(live) = self.sessions.get_mut(id).and_then(Session::live_mut) else {
            return;
        };
        match &mut live.runner {
            // Not up yet; nothing to stop.
            Runner::Launching => {}
            Runner::Realm { hosting, stage } => {
                if *stage != RealmStage::Saving {
                    *stage = RealmStage::Stopping;
                }
                hosting.stop();
            }
            Runner::Local { server, stage, .. } => {
                let server = server.clone();
                *stage = LocalStage::Stopping;
                runtime::spawn(async move { server.stop().await });
            }
        }
        cx.notify();
    }

    pub fn kill_server(&mut self, id: &ServerId, cx: &mut Context<Self>) {
        match self.sessions.get(id).and_then(Session::runner) {
            Some(Runner::Realm { hosting, .. }) => hosting.stop(),
            Some(Runner::Local { server, .. }) => server.kill(),
            Some(Runner::Launching) | None => {}
        }
        cx.notify();
    }

    pub fn send_command(&mut self, id: &ServerId, command: String, cx: &mut Context<Self>) {
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        let line = format!("> {command}");
        match session.runner() {
            Some(Runner::Launching) | None => return,
            Some(Runner::Realm { hosting, .. }) => {
                let hosting = hosting.clone();
                runtime::spawn(async move { hosting.send(&command).await });
            }
            Some(Runner::Local { server, .. }) => {
                let server = server.clone();
                runtime::spawn(async move { server.send(&command).await });
            }
        }
        session.lines.push_back(line.into());
        cx.notify();
    }

    /// Names of servers whose process is running (starting, running or
    /// stopping).
    pub fn live_servers(&self) -> Vec<(String, RunStatus)> {
        self.servers
            .iter()
            .filter_map(|c| {
                let status = self.status(&c.id);
                status.is_live().then(|| (c.name.clone(), status))
            })
            .collect()
    }

    /// Starts quitting: stops every running server. Returns true when none
    /// runs, so Baleya can quit now; otherwise it quits once they have exited.
    pub fn begin_quit(&mut self, cx: &mut Context<Self>) -> bool {
        let live: Vec<ServerId> = self
            .sessions
            .iter()
            .filter(|(_, s)| s.live().is_some())
            .map(|(id, _)| id.clone())
            .collect();
        if live.is_empty() {
            return true;
        }
        self.quitting = true;
        for id in live {
            self.stop_server(&id, cx);
        }
        cx.notify();
        false
    }

    /// Gives up on quitting. Servers already told to stop keep stopping.
    pub fn cancel_quit(&mut self, cx: &mut Context<Self>) {
        self.quitting = false;
        // Not now: the update waits for the next click.
        if let UpdateState::Ready(verified) = &self.update {
            self.update = UpdateState::Available(verified.release().clone());
        }
        cx.notify();
    }

    /// Ends every server now, without saving. Baleya quits once they exited.
    pub fn kill_all(&mut self, cx: &mut Context<Self>) {
        for session in self.sessions.values() {
            match session.runner() {
                // A realm still saves: its newest world is only here.
                Some(Runner::Realm { hosting, .. }) => hosting.stop(),
                Some(Runner::Local { server, .. }) => server.kill(),
                Some(Runner::Launching) | None => {}
            }
        }
        cx.notify();
    }

    /// Stops every running server and waits for them to save and exit, so
    /// closing Baleya never leaves a server running in the background or loses
    /// world changes. Only for quitting that cannot wait, such as "Quit" from
    /// the macOS Dock; closing the window uses [`Self::begin_quit`] instead.
    /// Servers still running after the stop timeout are killed.
    pub fn stop_all_and_wait(&mut self) {
        let hostings: Vec<baleya_core::realm::host::Hosting> = self
            .sessions
            .values()
            .filter_map(|s| match s.runner()? {
                Runner::Realm { hosting, .. } => Some(hosting.clone()),
                _ => None,
            })
            .collect();
        if !hostings.is_empty() {
            runtime::block_on(async move {
                for hosting in &hostings {
                    hosting.stop();
                }
                // Long enough to stop and upload a world, not forever.
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(300),
                    realms::wait_all(&hostings),
                )
                .await;
            });
        }
        let handles: Vec<RunningServer> = self
            .sessions
            .values()
            .filter_map(|s| match s.runner()? {
                Runner::Local { server, .. } => Some(server.clone()),
                _ => None,
            })
            .collect();
        if handles.is_empty() {
            return;
        }
        runtime::block_on(async move {
            for handle in &handles {
                let _ = handle.stop().await;
            }
            let all = futures_wait(&handles);
            if tokio::time::timeout(runner::STOP_TIMEOUT, all)
                .await
                .is_err()
            {
                for handle in &handles {
                    handle.kill();
                }
                futures_wait(&handles).await;
            }
        });
    }

    pub fn delete_server(&mut self, id: &ServerId, cx: &mut Context<Self>) {
        if self.status(id).is_live() {
            self.notify_error("Stop the server before deleting it");
            cx.notify();
            return;
        }
        match instance::delete(&self.launcher, id) {
            Ok(()) => {
                self.sessions.remove(id);
                self.navigate(Page::Servers, cx);
                self.reload_servers(cx);
            }
            Err(error) => {
                self.notify_error(format!("Could not delete the server: {error:#}"));
                cx.notify();
            }
        }
    }
}
