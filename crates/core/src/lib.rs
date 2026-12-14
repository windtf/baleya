//! Baleya core: everything except the user interface.
//!
//! The crate knows how to download Minecraft server software, install mod
//! loaders and Java runtimes, install mods and modpacks from Modrinth,
//! CurseForge and FTB, and run
//! the resulting server as a child process. The GUI and the CLI are thin layers
//! on top of [`Launcher`].

pub mod account;
pub mod atlauncher;
pub mod curseforge;
pub mod eula;
pub mod ftb;
pub mod guard;
pub mod handoff;
pub mod handshake;
pub mod host;
pub mod hostlock;
pub mod http;
pub mod icons;
pub mod ids;
pub mod instance;
pub mod java;
pub mod join;
pub mod loader;
pub mod modpack;
pub mod modrinth;
pub mod mods;
pub mod mojang;
pub mod network;
pub mod onedrive;
pub mod paths;
pub mod progress;
pub mod properties;
pub mod realm;
pub mod region;
pub mod runner;
pub mod snapshot;
pub mod source;
pub mod stats;
pub mod store;
pub mod technic;
pub mod tunnel;
pub mod util;

use std::sync::Arc;

pub use instance::{NewServer, ServerConfig};
pub use loader::{LaunchTarget, Loader, LoaderVersion};
pub use progress::{Progress, Reporter};
pub use source::Source;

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

    /// The CurseForge API key, built into release builds: set
    /// `BALEYA_CURSEFORGE_KEY` when compiling. Setting the same variable at
    /// run time overrides it, for development.
    pub fn curseforge_key(&self) -> Option<String> {
        let non_empty = |k: &str| (!k.trim().is_empty()).then(|| k.trim().to_string());
        std::env::var("BALEYA_CURSEFORGE_KEY")
            .ok()
            .and_then(|k| non_empty(&k))
            .or_else(|| option_env!("BALEYA_CURSEFORGE_KEY").and_then(non_empty))
    }
}
