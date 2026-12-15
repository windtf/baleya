//! Finding, downloading and installing a newer Baleya.

use super::AppState;
use crate::{system::runtime, system::update};
use cargo_packager_updater::Update;
use gpui_kit::*;
use std::sync::Arc;

/// Where an update stands.
#[derive(Clone, Default)]
pub enum UpdateState {
    /// None found, or not checked yet.
    #[default]
    None,
    /// A newer version exists.
    Available(Arc<Update>),
    /// Downloading it; the share done, when known.
    Downloading(Arc<Update>, Option<f32>),
    /// Downloaded and checked. It installs once every server has stopped.
    Ready(Arc<Update>, Arc<Vec<u8>>),
    /// Something went wrong; the user can try again.
    Failed(Arc<Update>, SharedString),
}

impl UpdateState {
    /// The version on offer.
    pub fn version(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Available(u)
            | Self::Downloading(u, _)
            | Self::Ready(u, _)
            | Self::Failed(u, _) => Some(&u.version),
        }
    }
}

/// Runs blocking work on a background thread.
fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> impl std::future::Future<Output = anyhow::Result<T>> {
    runtime::run(async move { tokio::task::spawn_blocking(work).await? })
}

impl AppState {
    /// Asks, in the background, whether a newer Baleya exists.
    pub fn check_for_update(&mut self, cx: &mut Context<Self>) {
        let found = blocking(update::check);
        cx.spawn(async move |this, cx| match found.await {
            Ok(Some(found)) => {
                let _ = this.update(cx, |this, cx| {
                    this.update = UpdateState::Available(Arc::new(found));
                    cx.notify();
                });
            }
            Ok(None) => {}
            // Offline, or GitHub is down: say nothing, and check next launch.
            Err(error) => tracing::warn!("{error:#}"),
        })
        .detach();
    }

    /// Downloads the update, then stops the servers. Baleya installs the
    /// update and restarts once they have exited (see [`Self::finish_quit`]).
    pub fn install_update(&mut self, cx: &mut Context<Self>) {
        let found = match &self.update {
            UpdateState::Available(u) | UpdateState::Failed(u, _) => u.clone(),
            _ => return,
        };
        self.update = UpdateState::Downloading(found.clone(), None);
        cx.notify();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<f32>();
        let downloading = {
            let found = found.clone();
            blocking(move || {
                update::download(&found, |done| {
                    let _ = tx.send(done);
                })
            })
        };
        cx.spawn(async move |this, cx| {
            while let Some(done) = rx.recv().await {
                let stop = this
                    .update(cx, |this, cx| match &mut this.update {
                        UpdateState::Downloading(_, share) => {
                            *share = Some(done);
                            cx.notify();
                            false
                        }
                        _ => true,
                    })
                    .unwrap_or(true);
                if stop {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let downloaded = downloading.await;
            let _ = this.update(cx, |this, cx| {
                match downloaded {
                    Ok(bytes) => {
                        this.update = UpdateState::Ready(found, Arc::new(bytes));
                        if this.begin_quit(cx) {
                            this.finish_quit(cx);
                        }
                    }
                    Err(error) => {
                        this.update = UpdateState::Failed(found, format!("{error:#}").into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Every server has stopped and Baleya is about to close. With an update
    /// ready, installs it and starts the new version. Returns false when the
    /// install failed, and Baleya should stay open to say so.
    pub fn finish_quit(&mut self, cx: &mut Context<Self>) -> bool {
        let UpdateState::Ready(found, bytes) = &self.update else {
            return true;
        };
        let (found, bytes) = (found.clone(), bytes.to_vec());
        match update::install_and_relaunch(&found, bytes) {
            Ok(()) => {
                cx.quit();
                true
            }
            Err(error) => {
                self.quitting = false;
                self.update = UpdateState::Failed(found, format!("{error:#}").into());
                cx.notify();
                false
            }
        }
    }
}
