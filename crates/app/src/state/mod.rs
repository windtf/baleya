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
use baleya_core::server::instance::{self, NewServer, ServerConfig};
use baleya_core::server::stats::{self, PlayerEvent};
use baleya_core::{Launcher, Progress, Reporter, Source, content::mods};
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
    /// Friends can join with this share code.
    Ready(SharedString),
    Failed(SharedString),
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
    /// The realm this computer hosts; its server and tunnel live inside.
    hosting: baleya_core::realm::host::Hosting,
    stage: RealmStage,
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
    fn start(&mut self, hosting: baleya_core::realm::host::Hosting, tunnel: TunnelState) {
        self.end(false);
        self.run = Run::Live(Box::new(Live {
            hosting,
            stage: RealmStage::Starting,
            since: Instant::now(),
            port: None,
            players: BTreeSet::new(),
            tunnel,
            progress: None,
        }));
    }

    /// Ends the run.
    fn end(&mut self, crashed: bool) {
        self.run = Run::Stopped { crashed };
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

    fn hosting(&self) -> Option<&baleya_core::realm::host::Hosting> {
        Some(&self.live()?.hosting)
    }

    /// The Java process, while it runs.
    pub fn pid(&self) -> Option<u32> {
        self.live()?.hosting.pid()
    }
}

impl Live {
    fn status(&self) -> RunStatus {
        match self.stage {
            RealmStage::Starting => RunStatus::Starting,
            RealmStage::Opening => RunStatus::Opening,
            RealmStage::Running => RunStatus::Running,
            RealmStage::Stopping => RunStatus::Stopping,
            RealmStage::Saving => RunStatus::Saving,
        }
    }

    pub fn realm_stage(&self) -> RealmStage {
        self.stage
    }

    pub fn set_realm_stage(&mut self, to: RealmStage) {
        self.stage = to;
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
        self.start_job_or(title, project, work, done, |_, _| {}, cx);
    }

    /// Like [`Self::start_job`], and `failed` runs if the work fails.
    fn start_job_or<T, W, F, D, E>(
        &mut self,
        title: String,
        project: Option<(Source, String)>,
        work: W,
        done: D,
        failed: E,
        cx: &mut Context<Self>,
    ) where
        T: Send + 'static,
        W: FnOnce(Reporter) -> F,
        F: std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
        D: FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        E: FnOnce(&mut Self, &mut Context<Self>) + 'static,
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
                        failed(this, cx);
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

    /// Hosts the realm whose server is `id`. A backup, whose realm is gone
    /// or not uploaded yet, cannot run: make it a realm first.
    pub fn start_server(&mut self, id: &ServerId, cx: &mut Context<Self>) {
        if self.status(id).is_live() {
            return;
        }
        if let Some(key) = self.realm_of_server(id).map(|r| r.realm.key.clone()) {
            self.host_realm(&key, cx);
            return;
        }
        if !self.realms_loaded {
            self.notify_error("Baleya is still loading your realms; try again in a moment");
        } else {
            self.notify_error("This is a backup. Make it a realm to play it again.");
        }
        cx.notify();
    }

    pub fn stop_server(&mut self, id: &ServerId, cx: &mut Context<Self>) {
        let Some(live) = self.sessions.get_mut(id).and_then(Session::live_mut) else {
            return;
        };
        if live.stage != RealmStage::Saving {
            live.stage = RealmStage::Stopping;
        }
        live.hosting.stop();
        cx.notify();
    }

    /// Ends the server now, without waiting for it to save. Only a person
    /// asks for this; Baleya itself never kills a server.
    pub fn force_stop_server(&mut self, id: &ServerId, cx: &mut Context<Self>) {
        let Some(live) = self.sessions.get_mut(id).and_then(Session::live_mut) else {
            return;
        };
        if live.stage != RealmStage::Saving {
            live.stage = RealmStage::Stopping;
        }
        live.hosting.force_stop();
        cx.notify();
    }

    pub fn send_command(&mut self, id: &ServerId, command: String, cx: &mut Context<Self>) {
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        let Some(hosting) = session.hosting().cloned() else {
            return;
        };
        let line = format!("> {command}");
        runtime::spawn(async move { hosting.send(&command).await });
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

    /// Ends every server now, without waiting for it to save; worlds already
    /// saved still go to OneDrive. Baleya quits once they have ended.
    pub fn force_stop_all(&mut self, cx: &mut Context<Self>) {
        for hosting in self.sessions.values().filter_map(Session::hosting) {
            hosting.force_stop();
        }
        cx.notify();
    }

    /// Stops every running server and waits for them to save and exit, so
    /// closing Baleya never leaves a server running in the background or loses
    /// world changes. Only for quitting that cannot wait, such as "Quit" from
    /// the macOS Dock; closing the window uses [`Self::begin_quit`] instead.
    /// It waits as long as saving takes: Baleya never kills a server on its
    /// own.
    pub fn stop_all_and_wait(&mut self) {
        let hostings: Vec<baleya_core::realm::host::Hosting> = self
            .sessions
            .values()
            .filter_map(Session::hosting)
            .cloned()
            .collect();
        if hostings.is_empty() {
            return;
        }
        runtime::block_on(async move {
            for hosting in &hostings {
                hosting.stop();
            }
            realms::wait_all(&hostings).await;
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
