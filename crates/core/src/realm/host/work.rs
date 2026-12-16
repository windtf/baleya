//! The work behind each order: OneDrive requests, the server process, the
//! tunnel, copying and uploading the world. Each function runs one order
//! and answers with what happened; none decides what to do next.

use super::shell::Answer;
use super::{Ask, Ctx, Sharing};
use crate::ids::ManifestId;
use crate::net::tunnel::{self, HostTunnel, Lent, ServerPort, Standing, TunnelEvent};
use crate::realm::hostlock::{self, HostState};
use crate::realm::manifest_id;
use crate::realm::snapshot::{self, LocalState, Manifest, Published, Uploaded};
use crate::realm::{self};
use crate::remote::RemoteError;
use crate::server::runner::{self, RunningServer};
use crate::{ids::TunnelHost, net::join, server::eula, server::instance};
use anyhow::{Context, Result, bail};
use baleya_lock::{Event, Order, Said, SnapId};
use futures_util::future::BoxFuture;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, mpsc, watch};

fn why(error: &anyhow::Error) -> String {
    format!("{error:#}")
}

/// What a heartbeat order says about this host.
pub(super) fn host_state(order: &Order, tunnel: Option<&TunnelHost>) -> HostState {
    match order {
        Order::WriteBeat {
            said: Said::Saving, ..
        } => HostState::Saving,
        Order::WriteBeat {
            said: Said::Running,
            ..
        } => match tunnel {
            Some(tunnel) => HostState::Running {
                tunnel: tunnel.clone(),
            },
            None => HostState::Starting,
        },
        _ => HostState::Starting,
    }
}

/// Lists, creates, refreshes or releases the realm's locks.
pub(super) async fn lock(ctx: Arc<Ctx>, order: Order, said: HostState) -> Answer {
    let store = &ctx.realm.store;
    match hostlock::carry_out(store, &ctx.me, ctx.timing, order, said).await {
        Some(event) => Answer::Event(event),
        None => Answer::Nothing,
    }
}

/// A server folder ready to start.
pub(super) struct Prepared {
    /// The snapshot it holds.
    pub(super) base: Option<ManifestId>,
    pub(super) config: instance::ServerConfig,
    /// Where an older copy of it was set aside, if it was.
    pub(super) aside: Option<PathBuf>,
}

/// Brings the server folder up to date and readies the server.
pub(super) async fn pull(ctx: Arc<Ctx>, state: Arc<Mutex<LocalState>>) -> Answer {
    match prepare(&ctx, &mut *state.lock().await).await {
        Ok(prepared) => Answer::Pulled(Box::new(prepared)),
        Err(error) => Answer::Failed(Event::PullFailed, why(&error)),
    }
}

async fn prepare(ctx: &Ctx, state: &mut LocalState) -> Result<Prepared> {
    let pulled = snapshot::pull(
        &ctx.realm.store,
        ctx.folder.dir(),
        state,
        Some(&ctx.launcher),
        &ctx.reporter,
    )
    .await?;
    if pulled.manifest.is_none() && !ctx.folder.dir().join(instance::CONFIG_FILE).is_file() {
        bail!("this realm has no server yet");
    }
    if ctx.accept_eula {
        eula::accept(ctx.folder.dir())?;
    }
    let id = ctx
        .folder
        .dir()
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
/// yet.
pub(super) async fn adopt(
    ctx: Arc<Ctx>,
    id: Option<crate::ids::ServerId>,
    state: Arc<Mutex<LocalState>>,
) -> Answer {
    let adopted = async {
        if snapshot::latest(&ctx.realm.store).await?.is_some() {
            return Ok(false);
        }
        let id = id.context("no server to upload")?;
        realm::link(&ctx.launcher, &id, &ctx.realm)?;
        let mut state = state.lock().await;
        *state = LocalState::load(ctx.folder.dir());
        state.remote = None;
        anyhow::Ok(true)
    };
    Answer::Event(match adopted.await {
        Ok(true) => Event::Adopted,
        Ok(false) => Event::AdoptRefused,
        Err(_) => Event::AdoptFailed,
    })
}

pub(super) async fn start_server(ctx: Arc<Ctx>, config: Option<instance::ServerConfig>) -> Answer {
    let Some(mut config) = config else {
        return Answer::Failed(Event::ServerStartFailed, "the server is not ready".into());
    };
    match runner::start(&ctx.launcher, &mut config, &ctx.folder).await {
        Ok((server, console)) => Answer::Server(server, console),
        Err(error) => Answer::Failed(Event::ServerStartFailed, why(&error)),
    }
}

/// The tunnel friends reach this host through.
pub(crate) enum ShellTunnel {
    /// Opened for this hosting.
    Own(HostTunnel),
    /// The launcher's, borrowed; dropping the loan hands it back.
    Lent(Lent),
}

impl ShellTunnel {
    pub(super) fn tunnel_host(&self) -> &TunnelHost {
        match self {
            ShellTunnel::Own(tunnel) => &tunnel.tunnel_host,
            ShellTunnel::Lent(lent) => lent.tunnel_host(),
        }
    }

    pub(super) async fn close(self) {
        match self {
            ShellTunnel::Own(tunnel) => tunnel.close().await,
            ShellTunnel::Lent(lent) => drop(lent),
        }
    }
}

/// Opens the tunnel for one hosting: the launcher's, if Cloudflare routes
/// it already, so friends can reach the server as soon as it is up; else a
/// new one. Returns the port the tunnel leads to, still unset, and the task
/// that opens it. Its answers carry `tag`.
pub(super) fn share(
    sharing: &Sharing,
    tag: u64,
    answers: mpsc::UnboundedSender<Answer>,
) -> (ServerPort, BoxFuture<'static, Answer>) {
    let lent = match sharing {
        Sharing::Launcher(launcher) => launcher.lend(),
        Sharing::Own | Sharing::Off => None,
    };
    match lent {
        Some(lent) => (lent.port(), Box::pin(keep_loan(lent, tag, answers))),
        None => {
            let news = move |news| {
                let _ = answers.send(Answer::TunnelNews(tag, news));
            };
            let port = ServerPort::later();
            let open = tunnel::open(port.clone(), news);
            let open = async move {
                let opened = open.await.map(ShellTunnel::Own);
                Answer::Tunnel(tag, opened.map_err(|e| why(&e)))
            };
            (port, Box::pin(open))
        }
    }
}

/// Hands over a borrowed tunnel, already registered, and then reports it
/// failed once the launcher's tunnel closes or changes its address, as an
/// own tunnel's news would.
async fn keep_loan(lent: Lent, tag: u64, answers: mpsc::UnboundedSender<Answer>) -> Answer {
    let host = lent.tunnel_host().clone();
    let mut standing = lent.standing();
    // In order, as an own tunnel's: opened, then registered.
    let _ = answers.send(Answer::Tunnel(tag, Ok(ShellTunnel::Lent(lent))));
    let _ = answers.send(Answer::TunnelNews(tag, TunnelEvent::Connected));
    loop {
        let gone = match &*standing.borrow_and_update() {
            Standing::Ready { host: now } | Standing::Checking { host: now } => *now != host,
            Standing::Opening | Standing::Down { .. } => true,
        };
        if gone || standing.changed().await.is_err() {
            let failed = TunnelEvent::Failed("the launcher's tunnel closed".into());
            return Answer::TunnelNews(tag, failed);
        }
    }
}

/// Joins our own server through the tunnel's public address.
pub(super) async fn probe(tag: u64, host: Option<TunnelHost>) -> Answer {
    let result = match host {
        Some(host) => join::probe(&host).await,
        None => Err("no tunnel".into()),
    };
    Answer::Probed(tag, result)
}

pub(super) async fn check_world(ctx: Arc<Ctx>, state: Arc<Mutex<LocalState>>) -> Answer {
    let state = state.lock().await;
    Answer::Event(Event::WorldChecked {
        changed: snapshot::changed_since(ctx.folder.dir(), &state),
    })
}

fn save_failed(event: Event, error: &anyhow::Error) -> Answer {
    tracing::warn!("saving failed: {error:#}");
    Answer::Failed(event, why(error))
}

/// Copies the world aside and uploads its new files. With a running
/// `server`, its own saving is paused while copying, after it has saved
/// everything (`save-all flush`); saving is always turned back on. Unless
/// `force`, nothing is uploaded if nothing differs from the snapshot the
/// world builds on.
pub(super) async fn stage(
    ctx: Arc<Ctx>,
    state: Arc<Mutex<LocalState>>,
    server: Option<RunningServer>,
    saves: watch::Receiver<u64>,
    force: bool,
) -> Answer {
    match staged(&ctx, &state, server, saves, force).await {
        Ok(Some(uploaded)) => Answer::Staged(uploaded),
        Ok(None) => Answer::Event(Event::Staged { changed: false }),
        Err(error) => {
            let retry = RemoteError::is_worth_retrying(&error);
            save_failed(Event::StageFailed { retry }, &error)
        }
    }
}

async fn staged(
    ctx: &Ctx,
    state: &Mutex<LocalState>,
    server: Option<RunningServer>,
    mut saves: watch::Receiver<u64>,
    force: bool,
) -> Result<Option<Uploaded>> {
    let mut state = state.lock().await;
    let staged = match &server {
        None => snapshot::stage(ctx.folder.dir(), &mut state).await?,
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
                    Ok(true) => snapshot::stage(ctx.folder.dir(), &mut state).await,
                    Ok(false) => bail!("the server stopped while saving"),
                    Err(_) => bail!("the server did not finish saving within a minute"),
                }
            }
            .await;
            let _ = server.send("save-on").await;
            staged?
        }
    };
    if !force && staged.unchanged_from(state.remote.as_ref()) {
        return Ok(None);
    }
    let uploaded = snapshot::upload_files(
        &ctx.realm.store,
        ctx.folder.dir(),
        &state,
        staged,
        Some(&ctx.launcher),
        &ctx.reporter,
    )
    .await?;
    Ok(Some(uploaded))
}

/// Writes the staged world's manifest as snapshot `id`, built on `parent`.
pub(super) async fn publish(
    ctx: Arc<Ctx>,
    state: Arc<Mutex<LocalState>>,
    uploaded: Option<Arc<Uploaded>>,
    id: SnapId,
    parent: Option<SnapId>,
) -> Answer {
    let Some(uploaded) = uploaded else {
        let event = Event::ManifestFailed { id, retry: false };
        return save_failed(event, &anyhow::anyhow!("nothing staged"));
    };
    let mut state = state.lock().await;
    let published = snapshot::publish(
        &ctx.realm.store,
        &uploaded,
        manifest_id(id),
        parent.map(manifest_id),
        &ctx.me.name,
        ctx.folder.dir(),
        &mut state,
    )
    .await;
    match published {
        Ok(Published::Written(manifest)) => Answer::Published(id, manifest),
        Ok(Published::Taken) => Answer::Event(Event::ManifestExists { id }),
        Err(error) => {
            let retry = RemoteError::is_worth_retrying(&error);
            save_failed(Event::ManifestFailed { id, retry }, &error)
        }
    }
}

/// Deletes old snapshots, keeping the newest ten.
pub(super) async fn prune(ctx: Arc<Ctx>) -> Answer {
    if let Err(error) = snapshot::prune(&ctx.realm.store, 10).await {
        tracing::warn!("could not prune old snapshots: {error:#}");
    }
    Answer::Event(Event::Pruned)
}

/// Copies the world here to a server of its own, unlinked from the realm.
pub(super) async fn set_aside(ctx: Arc<Ctx>) -> Answer {
    let dir = ctx.folder.dir().to_path_buf();
    let aside = tokio::task::spawn_blocking(move || snapshot::set_aside(&dir)).await;
    match aside.map_err(anyhow::Error::from).and_then(|r| r) {
        Ok(aside) => Answer::SetAside(aside),
        Err(error) => Answer::Failed(Event::SetAsideFailed, why(&error)),
    }
}

/// Console lines that mean a save finished: 1.13 on, 1.7 to 1.12, and older.
pub(super) fn is_saved_line(line: &str) -> bool {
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

/// The server's process once it runs, and what to do to it as soon as it
/// does: a stop or kill ordered while it was still starting would
/// otherwise reach nothing.
#[derive(Default)]
pub(super) struct Process {
    server: Option<RunningServer>,
    asked: Option<Ask>,
}

impl Process {
    pub(super) fn get(&self) -> Option<&RunningServer> {
        self.server.as_ref()
    }

    pub(super) fn take(&mut self) -> Option<RunningServer> {
        self.asked = None;
        self.server.take()
    }

    pub(super) fn started(&mut self, server: RunningServer, ctx: &Arc<Ctx>) {
        match self.asked {
            Some(Ask::Force) => server.kill(),
            Some(Ask::Stop) => ask_to_stop(&server, ctx),
            None => {}
        }
        self.server = Some(server);
    }

    pub(super) fn stop(&mut self, ctx: &Arc<Ctx>) {
        if self.asked.is_none() {
            self.asked = Some(Ask::Stop);
        }
        if let Some(server) = &self.server {
            ask_to_stop(server, ctx);
        }
    }

    pub(super) fn kill(&mut self) {
        self.asked = Some(Ask::Force);
        if let Some(server) = &self.server {
            server.kill();
        }
    }
}

/// Asks the server to stop. If the request cannot reach it, the person is
/// told, and only they can end it.
fn ask_to_stop(server: &RunningServer, ctx: &Arc<Ctx>) {
    let (server, ctx) = (server.clone(), ctx.clone());
    tokio::spawn(async move {
        if server.stop().await.is_err() {
            ctx.status(
                "The server isn't answering. Force stop it to end it now; \
                 play since the last save is lost.",
            );
        }
    });
}
