use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Where Baleya keeps its files.
///
/// ```text
/// <root>/servers/<id>/      one folder per server; the server runs here
/// <root>/java/<major>/      managed Java runtimes
/// <root>/cache/             downloaded installers and modpacks
/// <root>/logs/              Baleya's own log, one file a day
/// ```
#[derive(Clone, Debug)]
pub struct Dirs {
    root: PathBuf,
}

impl Dirs {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `BALEYA_HOME` if set, otherwise the platform data directory:
    /// `~/Library/Application Support/Baleya` on macOS,
    /// `%APPDATA%\Baleya` on Windows, `~/.local/share/baleya` on Linux.
    pub fn from_env() -> Result<Self> {
        if let Some(home) = std::env::var_os("BALEYA_HOME") {
            return Ok(Self::new(home));
        }
        let dirs = directories::ProjectDirs::from("", "", "Baleya")
            .context("could not find a home directory")?;
        Ok(Self::new(dirs.data_dir()))
    }

    pub fn create_all(&self) -> Result<()> {
        for dir in [self.servers(), self.java(), self.cache(), self.logs()] {
            std::fs::create_dir_all(&dir)
                .with_context(|| format!("could not create {}", dir.display()))?;
        }
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn servers(&self) -> PathBuf {
        self.root.join("servers")
    }

    pub fn java(&self) -> PathBuf {
        self.root.join("java")
    }

    pub fn cache(&self) -> PathBuf {
        self.root.join("cache")
    }

    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }
}
