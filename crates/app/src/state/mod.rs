//! Application state shared by every view.
//!
//! Views hold an `Entity<AppState>` and observe it. All long operations (creating
//! servers, installing mods, running servers) are started here, so their
//! progress survives navigating between pages.

use crate::prefs::Prefs;
use crate::runtime;
use baleya_core::ids::ServerId;
use baleya_core::instance::{self, NewServer, ServerConfig};
use baleya_core::join::{self, JoinTarget};
use baleya_core::modpack::{self, ModpackInstall};
use baleya_core::runner::{self, RunningServer, ServerEvent};
use baleya_core::stats::{self, PlayerEvent};
use baleya_core::tunnel::{self, HostTunnel, TunnelEvent};
use baleya_core::{Launcher, Progress, Reporter, Source, eula, mods, network};
use gpui_kit::*;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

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

/// Sharing a running server over the internet (see `baleya_core::tunnel`).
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

/// A server that is running, or ran since Baleya started.
pub struct Session {
    pub status: RunStatus,
    pub lines: VecDeque<SharedString>,
    /// Players online now, read from the console.
    pub players: BTreeSet<String>,
    /// When the server process started; `None` once it exited.
    pub started_at: Option<Instant>,
    pub tunnel: TunnelState,
    handle: Option<RunningServer>,
    tunnel_handle: Option<HostTunnel>,
    /// The server's port, for reopening the tunnel.
    port: Option<u16>,
    /// Set while this computer hosts the server's realm.
    hosting: Option<baleya_core::host::Hosting>,
    /// The realm's key, for a realm's server.
    pub realm: Option<String>,
    /// Uploading or downloading the realm: what and how far.
    pub progress: Option<(SharedString, f32)>,
}

impl Session {
    fn new() -> Self {
        Self {
            status: RunStatus::Starting,
            lines: VecDeque::new(),
            players: BTreeSet::new(),
            started_at: None,
            tunnel: TunnelState::Off,
            handle: None,
            tunnel_handle: None,
            port: None,
            hosting: None,
            realm: None,
            progress: None,
        }
    }

    /// The port the server listens on, once started.
    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// The Java process, while it runs.
    pub fn pid(&self) -> Option<u32> {
        self.handle
            .as_ref()
            .and_then(|h| h.pid())
            .or_else(|| self.hosting.as_ref().and_then(|h| h.pid()))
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
    pub progress: Progress,
    pub error: Option<SharedString>,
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
    drive: Option<baleya_core::onedrive::Drive>,
    pub realms: Vec<RealmView>,
    pub realms_loaded: bool,
    realms_loading: bool,
    pub realms_error: Option<SharedString>,
    polling: bool,
    /// The realm `localhost:35565` leads to.
    pub playing: Option<String>,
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
        Self {
            launcher,
            page: Page::Servers,
            servers,
            sessions: HashMap::new(),
            jobs: Vec::new(),
            next_job: 0,
            notice: None,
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
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        let Some(port) = session.port else {
            return;
        };
        if !session.status.is_live() || session.tunnel_handle.is_some() {
            return;
        }
        session.tunnel = TunnelState::Opening;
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
                let Some(session) = this.sessions.get_mut(&id) else {
                    return false;
                };
                match result {
                    Ok(handle) if session.status.is_live() => {
                        session.tunnel = TunnelState::Registering(handle.share_code.clone().into());
                        session.tunnel_handle = Some(handle);
                        cx.notify();
                        true
                    }
                    Ok(handle) => {
                        // The server stopped meanwhile.
                        runtime::spawn(async move {
                            handle.close().await;
                            Ok(())
                        });
                        false
                    }
                    Err(error) => {
                        session.tunnel = TunnelState::Failed(format!("{error:#}").into());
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
                    let Some(session) = this.sessions.get_mut(&id) else {
                        return;
                    };
                    let code = match &session.tunnel {
                        TunnelState::Registering(code) | TunnelState::Ready(code) => code.clone(),
                        _ => return,
                    };
                    session.tunnel = match event {
                        TunnelEvent::Connected => TunnelState::Ready(code),
                        TunnelEvent::Failed(error) => {
                            session.tunnel_handle = None;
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
            .map_or(RunStatus::Stopped, |s| s.status)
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

    pub fn notify_error(&mut self, message: impl Into<SharedString>) {
        self.notice = Some((message.into(), true));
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
            progress: Progress {
                message: "Starting".into(),
                fraction: None,
            },
            error: None,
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
                    if let Some(job) = this.jobs.iter_mut().find(|j| j.id == id) {
                        job.progress = progress;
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
                            job.error = Some(format!("{error:#}").into());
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
            j.error.is_none()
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
        session.status = RunStatus::Starting;
        session.players.clear();
        session.started_at = Some(Instant::now());
        session
            .lines
            .push_back(format!("Starting {}…", config.name).into());
        cx.notify();

        let started = runtime::run(async move {
            let (handle, events) = runner::start(&launcher, &mut config).await?;
            Ok((config, handle, events))
        });
        cx.spawn(async move |this, cx| {
            let (config, handle, mut events) = match started.await {
                Ok(started) => started,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(session) = this.sessions.get_mut(&id) {
                            session.status = RunStatus::Crashed;
                            session.started_at = None;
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
                if let Some(session) = this.sessions.get_mut(&id) {
                    session.handle = Some(handle);
                    session.port = Some(port);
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
                                match stats::player_event(&line) {
                                    Some(PlayerEvent::Joined(name)) => {
                                        session.players.insert(name);
                                    }
                                    Some(PlayerEvent::Left(name)) => {
                                        session.players.remove(&name);
                                    }
                                    None => {}
                                }
                                session.lines.push_back(line.into());
                                if session.lines.len() > CONSOLE_LIMIT {
                                    session.lines.pop_front();
                                }
                            }
                            ServerEvent::Ready => session.status = RunStatus::Running,
                            ServerEvent::Exited(code) => {
                                let stopping =
                                    session.handle.as_ref().is_some_and(|h| h.is_stopping());
                                session.status = if code == Some(0) || stopping {
                                    RunStatus::Stopped
                                } else {
                                    RunStatus::Crashed
                                };
                                let code = code.map_or("none".to_string(), |c| c.to_string());
                                session
                                    .lines
                                    .push_back(format!("Server stopped (exit code {code})").into());
                                session.handle = None;
                                session.players.clear();
                                session.started_at = None;
                                session.tunnel = TunnelState::Off;
                                if let Some(tunnel) = session.tunnel_handle.take() {
                                    runtime::spawn(async move {
                                        tunnel.close().await;
                                        Ok(())
                                    });
                                }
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
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        if let Some(hosting) = &session.hosting {
            if session.status != RunStatus::Saving {
                session.status = RunStatus::Stopping;
            }
            hosting.stop();
            cx.notify();
            return;
        }
        let Some(handle) = session.handle.clone() else {
            return;
        };
        session.status = RunStatus::Stopping;
        cx.notify();
        runtime::spawn(async move { handle.stop().await });
    }

    pub fn kill_server(&mut self, id: &ServerId, cx: &mut Context<Self>) {
        if let Some(hosting) = self.sessions.get(id).and_then(|s| s.hosting.clone()) {
            hosting.stop();
        }
        if let Some(handle) = self.sessions.get(id).and_then(|s| s.handle.clone()) {
            handle.kill();
        }
        cx.notify();
    }

    pub fn send_command(&mut self, id: &ServerId, command: String, cx: &mut Context<Self>) {
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        if let Some(hosting) = session.hosting.clone() {
            session.lines.push_back(format!("> {command}").into());
            cx.notify();
            runtime::spawn(async move { hosting.send(&command).await });
            return;
        }
        let Some(handle) = session.handle.clone() else {
            return;
        };
        session.lines.push_back(format!("> {command}").into());
        cx.notify();
        runtime::spawn(async move { handle.send(&command).await });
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
            .filter(|(_, s)| s.status.is_live())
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
        if let UpdateState::Ready(found, _) = &self.update {
            self.update = UpdateState::Available(found.clone());
        }
        cx.notify();
    }

    /// Ends every server now, without saving. Baleya quits once they exited.
    pub fn kill_all(&mut self, cx: &mut Context<Self>) {
        for session in self.sessions.values() {
            // A realm still saves: its newest world is only here.
            if let Some(hosting) = &session.hosting {
                hosting.stop();
            }
            if let Some(handle) = &session.handle {
                handle.kill();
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
        let hostings: Vec<baleya_core::host::Hosting> = self
            .sessions
            .values()
            .filter_map(|s| s.hosting.clone())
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
            .filter_map(|s| s.handle.clone())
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
