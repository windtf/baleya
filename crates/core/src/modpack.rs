//! Installing modpacks in Modrinth's `.mrpack` format as servers.
//!
//! An `.mrpack` is a zip holding `modrinth.index.json` (the Minecraft and
//! loader versions, plus a list of files to download with their hashes) and
//! override folders copied into the server as-is. Each file says whether the
//! client and the server need it. A server install skips files marked
//! `"server": "unsupported"`, copies `overrides/`, then `server-overrides/`
//! on top, and ignores `client-overrides/`.
//!
//! Format reference: <https://support.modrinth.com/en/articles/8802351-modrinth-modpack-format-mrpack>

use crate::http::Hash;
use crate::instance::{self, ModpackLink, NewServer, ServerConfig};
use crate::loader::Loader;
use crate::progress::{self, Reporter};
use crate::util::safe_join;
use crate::{Launcher, mods};
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde::Deserialize;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const INDEX_FILE: &str = "modrinth.index.json";
const DOWNLOAD_CONCURRENCY: usize = 6;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackIndex {
    pub format_version: u32,
    pub game: String,
    pub version_id: String,
    pub name: String,
    #[serde(default)]
    pub summary: Option<String>,
    pub files: Vec<PackFile>,
    pub dependencies: HashMap<String, String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackFile {
    pub path: String,
    pub hashes: HashMap<String, String>,
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    pub downloads: Vec<String>,
    #[serde(default)]
    pub file_size: u64,
}

impl PackFile {
    /// Files without an `env` are needed on both sides.
    pub fn needed_on_server(&self) -> bool {
        self.env
            .as_ref()
            .and_then(|env| env.get("server"))
            .is_none_or(|side| side != "unsupported")
    }

    /// True when the pack does not say whether the server needs this file.
    fn server_support_unclear(&self) -> bool {
        self.env
            .as_ref()
            .and_then(|env| env.get("server"))
            .is_none_or(|side| side == "unknown")
    }

    fn hash(&self) -> Option<Hash> {
        self.hashes
            .get("sha512")
            .map(|h| Hash::Sha512(h.clone()))
            .or_else(|| self.hashes.get("sha1").map(|h| Hash::Sha1(h.clone())))
    }
}

impl PackIndex {
    /// The Minecraft version, loader and loader version the pack needs.
    pub fn target(&self) -> Result<(String, Loader, Option<String>)> {
        let game = self
            .dependencies
            .get("minecraft")
            .context("the modpack does not say which Minecraft version it needs")?
            .clone();
        for (key, loader) in [
            ("neoforge", Loader::NeoForge),
            ("neo-forge", Loader::NeoForge),
            ("forge", Loader::Forge),
            ("quilt-loader", Loader::Quilt),
            ("fabric-loader", Loader::Fabric),
        ] {
            if let Some(version) = self.dependencies.get(key) {
                return Ok((game, loader, Some(version.clone())));
            }
        }
        Ok((game, Loader::Vanilla, None))
    }
}

/// Where a modpack comes from.
#[derive(Clone, Debug)]
pub enum ModpackSource {
    /// An `.mrpack` file on disk.
    File(PathBuf),
    /// A modpack version on Modrinth.
    Modrinth {
        project_id: String,
        version_id: String,
    },
}

pub struct ModpackInstall {
    pub source: ModpackSource,
    /// Defaults to the modpack's name.
    pub name: Option<String>,
    pub memory_mb: u32,
    pub accept_eula: bool,
}

pub fn read_index(mrpack: &Path) -> Result<PackIndex> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(mrpack)?)
        .context("the modpack is not a valid zip file")?;
    let mut text = String::new();
    zip.by_name(INDEX_FILE)
        .context("the modpack has no modrinth.index.json")?
        .read_to_string(&mut text)?;
    let index: PackIndex =
        serde_json::from_str(&text).context("modrinth.index.json is not valid")?;
    if index.game != "minecraft" {
        bail!("the modpack is for {}, not Minecraft", index.game);
    }
    Ok(index)
}

/// Creates a new server from a modpack.
pub async fn install(
    launcher: &Launcher,
    request: ModpackInstall,
    reporter: &Reporter,
) -> Result<ServerConfig> {
    let (mrpack, link, icon_url) = fetch(launcher, &request.source, reporter).await?;
    let index = {
        let mrpack = mrpack.clone();
        tokio::task::spawn_blocking(move || read_index(&mrpack)).await??
    };
    let (game_version, loader, loader_version) = index.target()?;
    let link = link.unwrap_or_else(|| ModpackLink {
        project_id: None,
        version_id: None,
        title: index.name.clone(),
        version_number: index.version_id.clone(),
    });

    let name = request.name.clone().unwrap_or_else(|| index.name.clone());
    let new = NewServer {
        name,
        game_version,
        loader,
        loader_version,
        memory_mb: request.memory_mb,
        accept_eula: request.accept_eula,
    };
    let (id, dir) = instance::allocate(launcher, &new.name)?;
    let result = async {
        let mut config = instance::install_base(launcher, &id, &new, reporter).await?;
        download_files(launcher, &index, &dir, reporter).await?;
        progress::step(reporter, "Copying modpack files");
        let (mrpack, dir2) = (mrpack.clone(), dir.clone());
        tokio::task::spawn_blocking(move || extract_overrides(&mrpack, &dir2)).await??;
        config.modpack = Some(link);
        config.icon_url = icon_url;
        config.save(launcher)?;
        progress::step(reporter, "Identifying mods");
        if let Err(error) = mods::identify_unknown(launcher, &mut config, true).await {
            tracing::warn!("could not identify modpack mods: {error:#}");
        }
        progress::step(reporter, "Done");
        Ok::<_, anyhow::Error>(config)
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    result
}

async fn fetch(
    launcher: &Launcher,
    source: &ModpackSource,
    reporter: &Reporter,
) -> Result<(PathBuf, Option<ModpackLink>, Option<String>)> {
    match source {
        ModpackSource::File(path) => Ok((path.clone(), None, None)),
        ModpackSource::Modrinth {
            project_id,
            version_id,
        } => {
            progress::step(reporter, "Looking up the modpack");
            let project = launcher.modrinth().project_get(project_id).await?;
            let version = launcher.modrinth().version_get(version_id).await?;
            let file = version
                .files
                .iter()
                .find(|f| f.primary)
                .or(version.files.first())
                .context("this modpack version has no files")?;
            if !file.filename.ends_with(".mrpack") {
                bail!("this modpack version is not in Modrinth's .mrpack format");
            }
            let dest = launcher
                .dirs()
                .cache()
                .join(format!("{}.mrpack", version.id));
            let message = format!("Downloading {}", project.title);
            launcher
                .http()
                .download(
                    file.url.as_str(),
                    &dest,
                    Some(&Hash::Sha1(file.hashes.sha1.clone())),
                    &|d, t| {
                        progress::fraction(reporter, &message, d, t.unwrap_or(file.size as u64))
                    },
                )
                .await?;
            let link = ModpackLink {
                project_id: Some(project.id.clone()),
                version_id: Some(version.id.clone()),
                title: project.title.clone(),
                version_number: version.version_number.clone(),
            };
            Ok((dest, Some(link), project.icon_url.map(|u| u.to_string())))
        }
    }
}

async fn download_files(
    launcher: &Launcher,
    index: &PackIndex,
    dir: &Path,
    reporter: &Reporter,
) -> Result<()> {
    // Each download future owns its data, so the stream of futures is Send.
    let files: Vec<PackFile> = index
        .files
        .iter()
        .filter(|f| f.needed_on_server())
        .cloned()
        .collect();
    let files = drop_client_only(launcher, files).await;
    let total = files.len() as u64;
    let done = Arc::new(AtomicU64::new(0));
    let message = format!("Downloading {total} mods and files");
    progress::fraction(reporter, &message, 0, total);

    let results: Vec<Result<()>> = futures_util::stream::iter(files)
        .map(|file| {
            let (launcher, dir, reporter) = (launcher.clone(), dir.to_path_buf(), reporter.clone());
            let (done, message) = (done.clone(), message.clone());
            async move {
                download_one(&launcher, &file, &dir).await?;
                let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                progress::fraction(&reporter, &message, n, total);
                Ok(())
            }
        })
        .buffer_unordered(DOWNLOAD_CONCURRENCY)
        .collect()
        .await;
    results.into_iter().collect()
}

/// Pack authors often leave a file's server support blank or "unknown". For
/// those files, asks Modrinth, which records whether each project runs on a
/// server, and drops the ones it marks unsupported. A client-only mod would
/// otherwise crash the server at start. If Modrinth cannot be reached, keeps
/// every file.
async fn drop_client_only(launcher: &Launcher, files: Vec<PackFile>) -> Vec<PackFile> {
    let hashes: Vec<String> = files
        .iter()
        .filter(|f| f.server_support_unclear())
        .filter_map(|f| f.hashes.get("sha1").cloned())
        .collect();
    if hashes.is_empty() {
        return files;
    }
    let client_only = match client_only_hashes(launcher, hashes).await {
        Ok(set) => set,
        Err(error) => {
            tracing::warn!("could not check which modpack files are client-only: {error:#}");
            return files;
        }
    };
    files
        .into_iter()
        .filter(|f| {
            let skip = f
                .hashes
                .get("sha1")
                .is_some_and(|h| client_only.contains(h));
            if skip {
                tracing::info!("skipping client-only {}", f.path);
            }
            !skip
        })
        .collect()
}

/// Returns the sha1 hashes, out of `hashes`, of files whose Modrinth project
/// does not run on a server.
async fn client_only_hashes(
    launcher: &Launcher,
    hashes: Vec<String>,
) -> Result<std::collections::HashSet<String>> {
    let versions = launcher
        .modrinth()
        .version_get_from_multiple_hashes(hashes)
        .await?;
    let mut ids: Vec<&str> = versions.values().map(|v| v.project_id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(Default::default());
    }
    let projects = launcher.modrinth().project_get_multiple(&ids).await?;
    let unsupported: std::collections::HashSet<&str> = projects
        .iter()
        .filter(|p| p.server_side == ferinth::structures::project::SideType::Unsupported)
        .map(|p| p.id.as_str())
        .collect();
    Ok(versions
        .into_iter()
        .filter(|(_, v)| unsupported.contains(v.project_id.as_str()))
        .map(|(hash, _)| hash)
        .collect())
}

/// Downloads one modpack file, trying each of its mirrors in turn.
async fn download_one(launcher: &Launcher, file: &PackFile, dir: &Path) -> Result<()> {
    let dest = safe_join(dir, &file.path)
        .with_context(|| format!("the modpack has an unsafe path: {}", file.path))?;
    if file.downloads.is_empty() {
        bail!("{} has no download links", file.path);
    }
    let hash = file.hash();
    let mut last_error = None;
    for url in &file.downloads {
        match launcher
            .http()
            .download(url, &dest, hash.as_ref(), &|_, _| {})
            .await
        {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error
        .unwrap()
        .context(format!("could not download {}", file.path)))
}

/// Copies `overrides/` and then `server-overrides/` from the pack into `dir`.
fn extract_overrides(mrpack: &Path, dir: &Path) -> Result<()> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(mrpack)?)?;
    for prefix in ["overrides/", "server-overrides/"] {
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i)?;
            let name = entry.name().replace('\\', "/");
            let Some(relative) = name.strip_prefix(prefix) else {
                continue;
            };
            if relative.is_empty() {
                continue;
            }
            let dest = safe_join(dir, relative)
                .with_context(|| format!("the modpack has an unsafe path: {name}"))?;
            if entry.is_dir() {
                std::fs::create_dir_all(&dest)?;
                continue;
            }
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut out = std::fs::File::create(&dest)?;
            std::io::copy(&mut entry, &mut out)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(env: Option<(&str, &str)>) -> PackFile {
        PackFile {
            path: "mods/a.jar".into(),
            hashes: HashMap::new(),
            env: env.map(|(c, s)| {
                HashMap::from([("client".into(), c.into()), ("server".into(), s.into())])
            }),
            downloads: vec![],
            file_size: 0,
        }
    }

    #[test]
    fn server_side_filter() {
        assert!(file(None).needed_on_server());
        assert!(file(Some(("required", "required"))).needed_on_server());
        assert!(file(Some(("required", "optional"))).needed_on_server());
        assert!(!file(Some(("required", "unsupported"))).needed_on_server());
    }

    #[test]
    fn target_from_dependencies() {
        let index = PackIndex {
            format_version: 1,
            game: "minecraft".into(),
            version_id: "1".into(),
            name: "Pack".into(),
            summary: None,
            files: vec![],
            dependencies: HashMap::from([
                ("minecraft".into(), "1.21.1".into()),
                ("fabric-loader".into(), "0.16.5".into()),
            ]),
        };
        let (game, loader, version) = index.target().unwrap();
        assert_eq!(
            (game.as_str(), loader, version.as_deref()),
            ("1.21.1", Loader::Fabric, Some("0.16.5"))
        );
    }
}
