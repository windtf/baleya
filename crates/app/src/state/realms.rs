//! Signing in, realms, hosting and playing.

use super::*;
use baleya_core::ids::ServerId;
use baleya_core::microsoft::account::{Account, Profile};
use baleya_core::microsoft::onedrive::Drive;
use baleya_core::net::join::Destination;
use baleya_core::net::tunnel::LauncherTunnel;
use baleya_core::realm::host::{self, HostEvent, HostOptions, Hosting, Sharing, Start};
use baleya_core::realm::hostlock::{self, Holder, HostState, Me, Timing};
use baleya_core::realm::{self, Realm};
use std::time::Duration;

/// How often realm cards check who is hosting.
const REFRESH_EVERY: Duration = Duration::from_secs(20);

/// Where signing in stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Auth {
    SignedOut,
    /// Waiting for the browser, or for a code to be entered.
    Waiting {
        /// With the code flow: the code and where to enter it.
        code: Option<(SharedString, SharedString)>,
    },
    SignedIn(Profile),
}

/// A realm, with who is hosting it and its server folder here.
#[derive(Clone)]
pub struct RealmView {
    pub realm: Realm,
    /// `None` until checked.
    pub holder: Option<Holder>,
    /// The server folder on this computer, if it has one.
    pub local: Option<ServerId>,
}

impl RealmView {
    pub fn key(&self) -> &str {
        &self.realm.key
    }
}

/// What a realm card shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RealmStatus {
    Unknown,
    Nobody,
    You,
    /// You host it, but friends cannot join yet.
    YouStarting,
    Starting(Host),
    Hosted(Host),
    Saving(Host),
}

/// Who hosts a realm, when it is not this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Host {
    /// You, signed in on another computer.
    YourOtherComputer,
    /// Someone else, by their name as they gave it: never recased.
    Named(String),
}

impl Host {
    /// As the subject of a sentence.
    fn subject(&self) -> &str {
        match self {
            Host::YourOtherComputer => "Your other computer",
            Host::Named(name) => name,
        }
    }

    /// Anywhere else in a sentence.
    fn object(&self) -> &str {
        match self {
            Host::YourOtherComputer => "your other computer",
            Host::Named(name) => name,
        }
    }
}

impl RealmStatus {
    pub fn label(&self) -> String {
        match self {
            RealmStatus::Unknown => "Checking…".into(),
            RealmStatus::Nobody => "Nobody is hosting".into(),
            RealmStatus::You => "You're hosting".into(),
            RealmStatus::YouStarting => "You're starting it".into(),
            RealmStatus::Starting(host) => format!("{} is starting it", host.subject()),
            RealmStatus::Hosted(host) => format!("Hosted by {}", host.object()),
            RealmStatus::Saving(host) => format!("{} is saving the world…", host.subject()),
        }
    }
}

impl AppState {
    /// Loads the saved account, if any, and the realms.
    pub fn init_account(&mut self, cx: &mut Context<Self>) {
        match Account::load(self.launcher.dirs()) {
            Ok(Some(account)) => self.signed_in(account, cx),
            Ok(None) => self.auth = Auth::SignedOut,
            Err(error) => {
                self.auth = Auth::SignedOut;
                self.notify_error(format!("Could not read your sign-in: {error:#}"));
            }
        }
    }

    fn signed_in(&mut self, account: Account, cx: &mut Context<Self>) {
        self.auth = Auth::SignedIn(account.profile().clone());
        self.drive = Some(Drive::new(Arc::new(account)));
        self.refresh_realms(cx);
        self.start_launcher_tunnel(cx);
        // Check who hosts what, now and then.
        if !self.polling {
            self.polling = true;
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(REFRESH_EVERY).await;
                    let signed_in = this.update(cx, |this, cx| {
                        let on = this.drive.is_some();
                        if on && this.page == Page::Servers {
                            this.refresh_realms(cx);
                        }
                        on
                    });
                    if !matches!(signed_in, Ok(true)) {
                        let _ = this.update(cx, |this, _| this.polling = false);
                        break;
                    }
                }
            })
            .detach();
        }
        cx.notify();
    }

    /// Signs in with a Microsoft account: in the browser, or with a code.
    pub fn sign_in(&mut self, with_code: bool, cx: &mut Context<Self>) {
        if matches!(self.auth, Auth::Waiting { .. }) {
            return;
        }
        self.auth = Auth::Waiting { code: None };
        cx.notify();
        let dirs = self.launcher.dirs().clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, Option<String>)>();
        let signing_in = runtime::run(async move {
            if with_code {
                Account::sign_in_with_code(&dirs, move |code| {
                    let _ = tx.send((code.verification_uri.clone(), Some(code.user_code.clone())));
                })
                .await
            } else {
                Account::sign_in_with_browser(&dirs, move |url| {
                    let _ = tx.send((url.to_string(), None));
                })
                .await
            }
        });
        // Open the page, or show the code.
        cx.spawn(async move |this, cx| {
            if let Some((url, code)) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    match code {
                        Some(code) => {
                            this.auth = Auth::Waiting {
                                code: Some((code.into(), url.clone().into())),
                            };
                        }
                        None => cx.open_url(&url),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let result = signing_in.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(account) => {
                        this.notify_info(format!("Signed in as {}", account.profile().name));
                        this.signed_in(account, cx);
                    }
                    Err(error) => {
                        this.auth = Auth::SignedOut;
                        this.notify_error(format!("Sign-in did not finish: {error:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens the launcher's tunnel, and redraws as its standing changes.
    fn start_launcher_tunnel(&mut self, cx: &mut Context<Self>) {
        if self.launcher_tunnel.is_some() {
            return;
        }
        let tunnel = {
            let _core = runtime::enter();
            LauncherTunnel::start()
        };
        let mut standing = tunnel.standing();
        self.launcher_tunnel = Some(tunnel);
        cx.spawn(async move |this, cx| {
            while standing.changed().await.is_ok() {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    pub fn sign_out(&mut self, cx: &mut Context<Self>) {
        if self.sessions.values().any(|s| s.live().is_some()) {
            self.notify_error("Stop your servers before signing out");
            cx.notify();
            return;
        }
        if let Err(error) = Account::sign_out(self.launcher.dirs()) {
            self.notify_error(format!("Could not sign out: {error:#}"));
        }
        self.auth = Auth::SignedOut;
        self.drive = None;
        if let Some(tunnel) = self.launcher_tunnel.take() {
            tunnel.close();
        }
        self.realms.clear();
        self.playing = None;
        self.join_target.clear();
        cx.notify();
    }

    pub fn profile(&self) -> Option<&Profile> {
        match &self.auth {
            Auth::SignedIn(profile) => Some(profile),
            _ => None,
        }
    }

    fn me(&self) -> anyhow::Result<Me> {
        let profile = self.profile().context("sign in first")?;
        Ok(Me {
            account: profile.id.clone(),
            name: profile.name.clone(),
            machine: hostlock::machine_id(self.launcher.dirs())?,
        })
    }

    /// Reads the realm list and who hosts each.
    pub fn refresh_realms(&mut self, cx: &mut Context<Self>) {
        let Some(drive) = self.drive.clone() else {
            return;
        };
        if self.realms_loading {
            return;
        }
        self.realms_loading = true;
        let launcher = self.launcher.clone();
        let loaded = runtime::run(async move {
            let realms = realm::list(&drive).await?;
            let mut checks = tokio::task::JoinSet::new();
            for (i, r) in realms.iter().enumerate() {
                let store = r.store.clone();
                checks.spawn(async move { (i, hostlock::holder(&store, Timing::default()).await) });
            }
            let mut holders = vec![None; realms.len()];
            while let Some(done) = checks.join_next().await {
                if let Ok((i, Ok(holder))) = done {
                    holders[i] = Some(holder);
                }
            }
            Ok(realms
                .into_iter()
                .zip(holders)
                .map(|(realm, holder)| {
                    let local = realm::local_dir(&launcher, &realm).and_then(|d| {
                        d.file_name()
                            .and_then(|n| ServerId::new(&n.to_string_lossy()))
                    });
                    RealmView {
                        realm,
                        holder,
                        local,
                    }
                })
                .collect::<Vec<_>>())
        });
        cx.spawn(async move |this, cx| {
            let result = loaded.await;
            let _ = this.update(cx, |this, cx| {
                this.realms_loading = false;
                match result {
                    Ok(realms) => {
                        this.realms = realms;
                        this.realms_error = None;
                        this.realms_loaded = true;
                        this.migrate_servers(cx);
                    }
                    Err(error) => this.realms_error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn realm(&self, key: &str) -> Option<&RealmView> {
        self.realms.iter().find(|r| r.key() == key)
    }

    /// The realm a server folder belongs to.
    pub fn realm_of_server(&self, server_id: &ServerId) -> Option<&RealmView> {
        let dir = self.launcher.dirs().servers().join(server_id);
        let (key, _) = realm::linked_realm(&dir)?;
        self.realm(&key)
    }

    /// Whether a server folder belongs to a realm (known or not).
    pub fn is_realm_server(&self, server_id: &ServerId) -> bool {
        realm::linked_realm(&self.launcher.dirs().servers().join(server_id)).is_some()
    }

    /// Whether a server folder is a backup: its realm was deleted or left,
    /// or it was never uploaded. A backup does not run; it can be made a
    /// realm again, or deleted. Known only once the realms have loaded.
    pub fn is_backup(&self, server_id: &ServerId) -> bool {
        self.realms_loaded && self.realm_of_server(server_id).is_none()
    }

    /// Whether this computer hosts, or is getting ready to host, a realm
    /// other than the one whose server is `server_id`.
    pub fn hosting_other_than(&self, server_id: &ServerId) -> bool {
        self.hosting.as_deref().is_some_and(|key| {
            self.realm(key)
                .is_none_or(|view| view.local.as_ref() != Some(server_id))
        })
    }

    pub fn realm_status(&self, view: &RealmView) -> RealmStatus {
        if let Some(id) = &view.local
            && let Some(session) = self.sessions.get(id)
            && session.live().is_some()
        {
            return match session.status() {
                RunStatus::Starting | RunStatus::Opening => RealmStatus::YouStarting,
                _ => RealmStatus::You,
            };
        }
        match &view.holder {
            None => RealmStatus::Unknown,
            Some(Holder::Nobody { .. }) => RealmStatus::Nobody,
            Some(Holder::Host { lock, heartbeat }) => {
                let name = if self.profile().is_some_and(|me| me.id == lock.account) {
                    Host::YourOtherComputer
                } else {
                    Host::Named(lock.name.clone())
                };
                match heartbeat.as_ref().map(|h| &h.state) {
                    Some(HostState::Saving) => RealmStatus::Saving(name),
                    Some(HostState::Running { .. }) => RealmStatus::Hosted(name),
                    Some(HostState::Released) => RealmStatus::Nobody,
                    Some(HostState::Starting) | None => RealmStatus::Starting(name),
                }
            }
        }
    }

    /// Leads `localhost:35565` to this realm, whoever hosts it.
    pub fn play_realm(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(view) = self.realm(key).cloned() else {
            return;
        };
        let hosting_here = view
            .local
            .as_ref()
            .and_then(|id| self.sessions.get(id))
            .and_then(Session::port);
        match hosting_here {
            Some(port) => self.join_target.point(Destination::Local(port)),
            None => self.join_target.point(Destination::Realm {
                name: view.realm.name.clone(),
                store: view.realm.store.clone(),
            }),
        }
        self.playing = Some(key.to_string());
        cx.write_to_clipboard(ClipboardItem::new_string(format!(
            "localhost:{}",
            join::PROXY_PORT
        )));
        self.notify_info(format!(
            "Join localhost:{} in Minecraft to play {} (copied)",
            join::PROXY_PORT,
            view.realm.name
        ));
        cx.notify();
    }

    /// Hosts a realm on this computer.
    pub fn host_realm(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(view) = self.realm(key).cloned() else {
            return;
        };
        if let Some(id) = &view.local
            && self.status(id).is_live()
        {
            return;
        }
        if let Some(other) = &self.hosting {
            let name = self
                .realm(other)
                .map_or_else(|| "another realm".to_string(), |v| v.realm.name.to_string());
            self.notify_error(format!(
                "You're already hosting {name}. Stop it before hosting another realm."
            ));
            cx.notify();
            return;
        }
        if !self.prefs.eula_agreed {
            self.notify_error("Agree to the Minecraft EULA first (when creating a server, or in a server's settings)");
            cx.notify();
            return;
        }
        let me = match self.me() {
            Ok(me) => me,
            Err(error) => {
                self.notify_error(format!("{error:#}"));
                cx.notify();
                return;
            }
        };
        let launcher = self.launcher.clone();
        let realm = view.realm.clone();
        let options = HostOptions {
            accept_eula: true,
            tunnel: self
                .launcher_tunnel
                .clone()
                .map_or(Sharing::Own, Sharing::Launcher),
            ..HostOptions::default()
        };
        self.hosting = Some(key.to_string());
        self.notify_info(format!("Getting {} ready…", realm.name));
        cx.notify();
        let started =
            runtime::run(async move { host::start(&launcher, &realm, &me, options).await });
        let key = key.to_string();
        cx.spawn(async move |this, cx| {
            let started = started.await;
            let _ = this.update(cx, |this, cx| match started {
                Ok(Start::Hosting(hosting, events)) => {
                    this.follow_hosting(key, hosting, events, cx)
                }
                Ok(Start::Held { lock, .. }) => {
                    this.hosting = None;
                    this.notify_error(format!("{} is hosting it already", lock.name));
                    this.refresh_realms(cx);
                }
                Err(error) => {
                    this.hosting = None;
                    this.notify_error(format!("Could not host: {error:#}"));
                }
            });
        })
        .detach();
    }

    /// Shows a hosting session as a server session, and points the gateway
    /// at it once it runs.
    fn follow_hosting(
        &mut self,
        key: String,
        hosting: Hosting,
        mut events: tokio::sync::mpsc::UnboundedReceiver<HostEvent>,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = hosting
            .dir()
            .file_name()
            .and_then(|n| ServerId::new(&n.to_string_lossy()))
        else {
            // Cannot show it, so do not keep it: stop it and free the slot.
            hosting.stop();
            self.hosting = None;
            return;
        };
        if let Some(view) = self.realms.iter_mut().find(|r| r.realm.key == key) {
            view.local = Some(id.clone());
        }
        let session = self.sessions.entry(id.clone()).or_insert_with(Session::new);
        session.start(hosting, TunnelState::Opening);
        session.lines.push_back("Getting the realm ready…".into());
        self.reload_servers(cx);
        cx.notify();

        cx.spawn(async move |this, cx| {
            while let Some(event) = events.recv().await {
                let mut batch = vec![event];
                while let Ok(more) = events.try_recv() {
                    batch.push(more);
                }
                let alive = this.update(cx, |this, cx| {
                    for event in batch {
                        this.on_host_event(&id, &key, event, cx);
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

    fn on_host_event(
        &mut self,
        id: &ServerId,
        key: &str,
        event: HostEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        let line = |session: &mut Session, text: String| {
            session.lines.push_back(text.into());
            if session.lines.len() > CONSOLE_LIMIT {
                session.lines.pop_front();
            }
        };
        let Some(live) = session.live_mut() else {
            return;
        };
        match event {
            HostEvent::Console(text) => {
                match stats::player_event(&text) {
                    Some(PlayerEvent::Joined(name)) => {
                        live.players.insert(name);
                    }
                    Some(PlayerEvent::Left(name)) => {
                        live.players.remove(&name);
                    }
                    None => {}
                }
                line(session, text);
            }
            HostEvent::Status(text) => line(session, format!("» {text}")),
            HostEvent::Progress(progress) => {
                if let Some(fraction) = progress.fraction {
                    live.progress = Some((progress.message.into(), fraction));
                }
            }
            HostEvent::Ready { port } => {
                // Running only once friends can join too.
                live.set_realm_stage(RealmStage::Opening);
                live.port = Some(port);
                live.progress = None;
                // You play your own realm straight, without Cloudflare.
                self.join_target.point(Destination::Local(port));
                self.playing = Some(key.to_string());
                self.reload_servers(cx);
            }
            HostEvent::Tunnel(host) => {
                live.set_realm_stage(RealmStage::Running);
                live.tunnel = TunnelState::Ready(host.to_string().into());
            }
            HostEvent::TunnelDown(error) => {
                live.tunnel = TunnelState::Failed(error.into());
                if live.realm_stage() == RealmStage::Running {
                    live.set_realm_stage(RealmStage::Opening);
                }
            }
            HostEvent::Saving => {
                live.set_realm_stage(RealmStage::Saving);
                live.tunnel = TunnelState::Off;
                live.players.clear();
            }
            HostEvent::Saved { bytes, .. } => {
                live.progress = None;
                if bytes > 0 {
                    line(
                        session,
                        format!("» Saved to OneDrive ({})", crate::ui::format::bytes(bytes)),
                    );
                }
            }
            HostEvent::SaveFailed(error) => {
                live.progress = None;
                line(session, format!("» Could not save to OneDrive: {error}"));
            }
            HostEvent::Lost(by) => line(
                session,
                format!(
                    "» {} took over hosting while this computer was away",
                    by.name
                ),
            ),
            HostEvent::Expired => line(
                session,
                "» Lost touch with OneDrive, so the server stopped before anyone else could \
                 start it too. The world is kept here and is saved once back online."
                    .into(),
            ),
            HostEvent::SetAside(dir) => line(
                session,
                format!(
                    "» This computer's newer world was copied to the server \"{}\"",
                    dir.file_name().unwrap_or_default().to_string_lossy()
                ),
            ),
            HostEvent::Ended(result) => {
                let released = result.is_ok();
                // Hosting can end in an error (no tunnel, a failed upload)
                // while the server itself stopped cleanly: that is no crash.
                session.end(false);
                if self.hosting.as_deref() == Some(key) {
                    self.hosting = None;
                }
                match result {
                    Ok(()) => line(
                        session,
                        "» Saved and handed back: anyone in the realm can host it now".into(),
                    ),
                    Err(error) => {
                        let error = crate::ui::format::sentence(&error.to_string());
                        line(session, format!("» {error}"));
                        self.notify_error(error);
                    }
                }
                // Keep following the realm, now through whoever hosts next.
                if self.playing.as_deref() == Some(key)
                    && let Some(view) = self.realm(key)
                {
                    self.join_target.point(Destination::Realm {
                        name: view.realm.name.clone(),
                        store: view.realm.store.clone(),
                    });
                }
                // A clean end released the lock. Say so at once: until the
                // realm is read again, its card would show this computer's
                // own lock, saving, as if another computer held it.
                if released && let Some(view) = self.realms.iter_mut().find(|r| r.key() == key) {
                    let last = match view.holder.take() {
                        Some(Holder::Host { lock, .. }) => Some(lock),
                        Some(Holder::Nobody { last }) => last,
                        None => None,
                    };
                    view.holder = Some(Holder::Nobody { last });
                }
                self.refresh_realms(cx);
            }
        }
    }

    /// Makes a realm from a server on this computer and uploads it.
    pub fn upload_as_realm(&mut self, server_id: &ServerId, cx: &mut Context<Self>) {
        let (Some(drive), Some(config)) = (self.drive.clone(), self.server(server_id).cloned())
        else {
            return;
        };
        let me = match self.me() {
            Ok(me) => me,
            Err(error) => {
                self.notify_error(format!("{error:#}"));
                cx.notify();
                return;
            }
        };
        if self.uploading.contains(server_id) {
            return;
        }
        self.uploading.insert(server_id.clone());
        // A free name among your realms.
        let taken: Vec<String> = self
            .realms
            .iter()
            .filter(|r| r.realm.mine)
            .map(|r| r.realm.name.clone())
            .collect();
        let mut name = config.name.clone();
        let mut n = 2;
        while taken.iter().any(|t| t.eq_ignore_ascii_case(&name)) {
            name = format!("{} ({n})", config.name);
            n += 1;
        }
        let launcher = self.launcher.clone();
        let id = server_id.clone();
        let failed_id = server_id.clone();
        self.start_job_or(
            format!("Uploading {name}"),
            None,
            move |reporter| async move {
                let made = realm::create(&drive, &name).await?;
                if let Err(error) = host::publish(&launcher, &made, &me, &id, &reporter).await {
                    // Leave no empty realm behind.
                    let _ = realm::delete(&drive, &made).await;
                    return Err(error);
                }
                Ok((name, id))
            },
            |this, (name, id): (String, ServerId), cx| {
                this.uploading.remove(&id);
                if this.prefs.to_migrate.contains(&id) {
                    this.prefs.to_migrate.retain(|m| *m != id);
                    this.save_prefs();
                }
                this.notify_info(format!("{name} is a realm now"));
                this.refresh_realms(cx);
            },
            move |this, cx| {
                this.uploading.remove(&failed_id);
                cx.notify();
            },
            cx,
        );
    }

    /// Servers made before realms move into OneDrive, once, after signing in.
    /// Uploads the servers still waiting to move. Each leaves the list only
    /// once its upload worked, so a failed one is tried again at the next
    /// sign-in. Backups of realms deleted later never join the list.
    fn migrate_servers(&mut self, cx: &mut Context<Self>) {
        if self.drive.is_none() {
            return;
        }
        if !self.prefs.migrated {
            self.prefs.migrated = true;
            self.prefs.to_migrate = self
                .servers
                .iter()
                .filter(|s| !self.is_realm_server(&s.id))
                .map(|s| s.id.clone())
                .collect();
            self.save_prefs();
        }
        // Gone, or uploaded meanwhile (by hand, or by an older Baleya).
        let waiting: Vec<ServerId> = self
            .prefs
            .to_migrate
            .iter()
            .filter(|id| self.server(id).is_some() && !self.is_realm_server(id))
            .cloned()
            .collect();
        if waiting.len() != self.prefs.to_migrate.len() {
            self.prefs.to_migrate = waiting.clone();
            self.save_prefs();
        }
        for id in waiting {
            self.upload_as_realm(&id, cx);
        }
    }

    pub fn drive(&self) -> Option<&Drive> {
        self.drive.as_ref()
    }

    /// Adds a friend's realm from the code they sent. `done` hears the
    /// error, if any, to show in the dialog.
    pub fn join_realm(
        &mut self,
        code: realm::RealmCode,
        cx: &mut Context<Self>,
        done: impl FnOnce(Option<SharedString>, &mut App) + 'static,
    ) {
        let Some(drive) = self.drive.clone() else {
            return;
        };
        let joined = runtime::run(async move { realm::join(&drive, &code).await });
        cx.spawn(async move |this, cx| {
            let result = joined.await;
            let _ = this.update(cx, |this, cx| {
                let error = match result {
                    Ok(realm) => {
                        this.notify_info(format!("Joined {}", realm.name));
                        this.refresh_realms(cx);
                        None
                    }
                    Err(error) => Some(crate::ui::format::sentence(&format!("{error:#}")).into()),
                };
                done(error, cx);
            });
        })
        .detach();
    }

    /// Deletes one of your realms from OneDrive. Its server folder here stays,
    /// as a backup.
    pub fn delete_realm(&mut self, key: &str, cx: &mut Context<Self>) {
        let (Some(drive), Some(view)) = (self.drive.clone(), self.realm(key).cloned()) else {
            return;
        };
        let deleted = runtime::run(async move { realm::delete(&drive, &view.realm).await });
        cx.spawn(async move |this, cx| {
            let result = deleted.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.notify_info("Realm deleted"),
                    Err(error) => {
                        this.notify_error(format!("Could not delete the realm: {error:#}"))
                    }
                }
                this.refresh_realms(cx);
            });
        })
        .detach();
    }
}

/// Waits for hosting sessions to end, for quitting.
pub(super) async fn wait_all(hostings: &[Hosting]) {
    for hosting in hostings {
        hosting.wait().await;
    }
}

use anyhow::Context as _;
