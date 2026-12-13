//! Baleya core: everything except the user interface.
//!
//! The crate knows how to download Minecraft server software, install mod
//! loaders and Java runtimes, install mods and modpacks from Modrinth, and run
//! the resulting server as a child process. The GUI and the CLI are thin layers
//! on top of [`Launcher`].

pub mod eula;
pub mod http;
pub mod icons;
pub mod instance;
pub mod java;
pub mod loader;
pub mod modpack;
pub mod modrinth;
pub mod mods;
pub mod mojang;
pub mod paths;
pub mod progress;
pub mod properties;
pub mod runner;
pub mod util;

use std::sync::Arc;

pub use instance::{NewServer, ServerConfig};
pub use loader::{LaunchTarget, Loader, LoaderVersion};
pub use progress::{Progress, Reporter};

/// Shared handles every operation needs. Cheap to clone.
#[derive(Clone)]
pub struct Launcher {
    inner: Arc<Inner>,
}

struct Inner {
    http: http::Http,
    dirs: paths::Dirs,
    modrinth: ferinth::Ferinth<()>,
}

impl Launcher {
    /// Uses the platform data directory, or `BALEYA_HOME` when it is set.
    pub fn new() -> anyhow::Result<Self> {
        Self::with_dirs(paths::Dirs::from_env()?)
    }

    pub fn with_dirs(dirs: paths::Dirs) -> anyhow::Result<Self> {
        dirs.create_all()?;
        Ok(Self {
            inner: Arc::new(Inner {
                http: http::Http::new()?,
                dirs,
                modrinth: ferinth::Ferinth::<()>::new(
                    http::APP_NAME,
                    Some(env!("CARGO_PKG_VERSION")),
                    Some(http::APP_CONTACT),
                ),
            }),
        })
    }

    pub fn http(&self) -> &http::Http {
        &self.inner.http
    }

    pub fn dirs(&self) -> &paths::Dirs {
        &self.inner.dirs
    }

    pub fn modrinth(&self) -> &ferinth::Ferinth<()> {
        &self.inner.modrinth
    }
}
