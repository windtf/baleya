//! Servers on disk. Each server is one folder under `<root>/servers/` holding
//! the server files and a `baleya.json` describing it.

use crate::content::source::Source;
use crate::ids::ServerId;
use crate::progress::{self, Reporter};
use crate::server::loader::{self, InstallRequest, LaunchTarget, Loader};
use crate::util::{now_unix, slugify};
use crate::{Launcher, server::eula, server::java, server::mojang};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const CONFIG_FILE: &str = "baleya.json";
pub const DEFAULT_MEMORY_MB: u32 = 4096;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerConfig {
    /// The folder name. Stable; used to refer to the server.
    pub id: ServerId,
    pub name: String,
    pub game_version: String,
    pub loader: Loader,
    pub loader_version: Option<String>,
    pub java_major: u32,
    pub memory_mb: u32,
    /// Extra JVM arguments, placed before the launch arguments.
    #[serde(default)]
    pub jvm_args: Vec<String>,
    pub launch: LaunchTarget,
    #[serde(default)]
    pub modpack: Option<ModpackLink>,
    #[serde(default)]
    pub icon_url: Option<String>,
    /// What we know about files in `mods/`, keyed by file name (without the
    /// `.disabled` suffix). Files added by hand have no entry.
    #[serde(default)]
    pub mods: BTreeMap<String, ModMeta>,
    /// Modpack files whose authors forbid other apps from downloading them.
    /// The user downloads each from its page and drops it into the server.
    #[serde(default)]
    pub manual_downloads: Vec<ManualDownload>,
    pub created_at: u64,
    #[serde(default)]
    pub last_started_at: Option<u64>,
}

/// The modpack a server was created from.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModpackLink {
    /// Servers made before CurseForge and FTB support have no source and
    /// came from Modrinth.
    #[serde(default)]
    pub source: Source,
    pub project_id: Option<String>,
    pub version_id: Option<String>,
    pub title: String,
    pub version_number: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModMeta {
    #[serde(default)]
    pub source: Source,
    pub project_id: Option<String>,
    pub version_id: Option<String>,
    pub title: String,
    pub version_number: Option<String>,
    pub icon_url: Option<String>,
    #[serde(default)]
    pub from_modpack: bool,
}

/// A file the user has to download by hand.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManualDownload {
    pub title: String,
    pub file_name: String,
    /// Where to download it.
    pub page_url: String,
    /// Where it goes in the server folder (`mods/x.jar`).
    pub path: crate::util::RelPath,
    /// Used to find the same file elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha1: Option<crate::ids::Digest>,
}

impl ManualDownload {
    /// True once the file is in place (enabled or disabled).
    pub fn is_done(&self, server_dir: &std::path::Path) -> bool {
        let path = self.path.under(server_dir);
        let mut disabled = path.clone().into_os_string();
        disabled.push(".disabled");
        path.exists() || std::path::Path::new(&disabled).exists()
    }
}

impl ServerConfig {
    pub fn dir(&self, launcher: &Launcher) -> PathBuf {
        launcher.dirs().servers().join(self.id.as_str())
    }

    pub fn mods_dir(&self, launcher: &Launcher) -> PathBuf {
        self.dir(launcher).join("mods")
    }

    pub fn save(&self, launcher: &Launcher) -> Result<()> {
        let dir = self.dir(launcher);
        let tmp = dir.join(format!("{CONFIG_FILE}.tmp"));
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, dir.join(CONFIG_FILE))?;
        Ok(())
    }

    pub fn eula_accepted(&self, launcher: &Launcher) -> bool {
        eula::accepted(&self.dir(launcher))
    }
}

/// What the user asks for when creating a server.
#[derive(Clone, Debug)]
pub struct NewServer {
    pub name: String,
    pub game_version: String,
    pub loader: Loader,
    /// `None` picks the loader's recommended or newest stable version.
    pub loader_version: Option<String>,
    pub memory_mb: u32,
    /// Writes `eula=true`. Only set this when the user agreed to the EULA.
    pub accept_eula: bool,
}

/// All servers, sorted by name so the list does not jump around as they run.
pub fn list(launcher: &Launcher) -> Result<Vec<ServerConfig>> {
    let mut servers = Vec::new();
    for entry in std::fs::read_dir(launcher.dirs().servers())?.flatten() {
        let path = entry.path().join(CONFIG_FILE);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        match serde_json::from_slice::<ServerConfig>(&bytes) {
            Ok(mut config) => {
                // The folder name wins if the two disagree (folder renamed by hand).
                let Some(id) = ServerId::new(&entry.file_name().to_string_lossy()) else {
                    continue;
                };
                config.id = id;
                servers.push(config);
            }
            Err(error) => tracing::warn!("skipping {}: {error}", path.display()),
        }
    }
    servers.sort_by_key(|s| s.name.to_lowercase());
    Ok(servers)
}

pub fn load(launcher: &Launcher, id: &ServerId) -> Result<ServerConfig> {
    let path = launcher
        .dirs()
        .servers()
        .join(id.as_str())
        .join(CONFIG_FILE);
    let bytes = std::fs::read(&path).with_context(|| format!("no server named {id}"))?;
    let mut config: ServerConfig = serde_json::from_slice(&bytes)?;
    config.id = id.clone();
    Ok(config)
}

/// Deletes a server folder and everything in it, worlds included.
pub fn delete(launcher: &Launcher, id: &ServerId) -> Result<()> {
    let dir = launcher.dirs().servers().join(id.as_str());
    if !dir.join(CONFIG_FILE).is_file() {
        bail!("{} is not a Baleya server folder", dir.display());
    }
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

/// Picks a free folder name based on `name` and creates the folder.
pub(crate) fn allocate(launcher: &Launcher, name: &str) -> Result<(ServerId, PathBuf)> {
    let base = slugify(name);
    for n in 1.. {
        let id = if n == 1 {
            base.clone()
        } else {
            format!("{base}-{n}")
        };
        let id = ServerId::parse(&id)?;
        let dir = launcher.dirs().servers().join(id.as_str());
        if !dir.exists() {
            std::fs::create_dir_all(&dir)?;
            return Ok((id, dir));
        }
    }
    unreachable!()
}

/// Creates a new server: picks Java, installs the loader, writes the config.
/// On failure the half-made folder is removed.
pub async fn create(
    launcher: &Launcher,
    new: NewServer,
    reporter: &Reporter,
) -> Result<ServerConfig> {
    let (id, dir) = allocate(launcher, &new.name)?;
    match install_base(launcher, &id, &new, None, reporter).await {
        Ok(config) => {
            config.save(launcher)?;
            progress::step(reporter, "Done");
            Ok(config)
        }
        Err(error) => {
            let _ = std::fs::remove_dir_all(&dir);
            Err(error)
        }
    }
}

/// Installs Java and the server software into an allocated folder and returns
/// the (unsaved) config. Shared by plain servers and modpacks.
///
/// `bundled` is for a modpack that brings its own server jar: the loader is
/// then not installed, and the server starts that way.
pub(crate) async fn install_base(
    launcher: &Launcher,
    id: &ServerId,
    new: &NewServer,
    bundled: Option<LaunchTarget>,
    reporter: &Reporter,
) -> Result<ServerConfig> {
    let dir = launcher.dirs().servers().join(id.as_str());
    progress::step(
        reporter,
        format!("Looking up Minecraft {}", new.game_version),
    );
    let detail = mojang::version_detail(launcher, &new.game_version).await?;
    let java_major = detail.java_major();

    let loader_version = match (&new.loader_version, new.loader) {
        (_, Loader::Vanilla) => None,
        (version, _) if bundled.is_some() => version.clone(),
        (Some(v), _) => Some(v.clone()),
        (None, loader) => {
            progress::step(reporter, format!("Finding a {loader} version"));
            let versions = loader::versions(launcher, loader, &new.game_version).await?;
            let chosen = loader::default_version(&versions).with_context(|| {
                format!("{loader} does not support Minecraft {}", new.game_version)
            })?;
            Some(chosen.id.clone())
        }
    };

    let java = java::ensure(launcher, java_major, reporter).await?;
    let launch = match bundled {
        Some(launch) => launch,
        None => {
            loader::install(
                launcher,
                InstallRequest {
                    loader: new.loader,
                    game_version: &new.game_version,
                    loader_version: loader_version.as_deref(),
                    java: &java,
                    server_dir: &dir,
                },
                reporter,
            )
            .await?
        }
    };

    if new.accept_eula {
        eula::accept(&dir)?;
    }
    if new.loader.supports_mods() {
        std::fs::create_dir_all(dir.join("mods"))?;
    }

    Ok(ServerConfig {
        id: id.clone(),
        name: new.name.clone(),
        game_version: new.game_version.clone(),
        loader: new.loader,
        loader_version,
        java_major,
        memory_mb: new.memory_mb,
        jvm_args: Vec::new(),
        launch,
        modpack: None,
        icon_url: None,
        mods: BTreeMap::new(),
        manual_downloads: Vec::new(),
        created_at: now_unix(),
        last_started_at: None,
    })
}
