//! Installing modpacks as servers, from any source.
//!
//! Each source describes its packs differently: Modrinth's `.mrpack`,
//! CurseForge's zip with `manifest.json`, FTB's file list. Each source module
//! turns its format into a [`PackPlan`] (what Minecraft and loader to install,
//! which files to download, which folders to copy). [`install`] then builds
//! the server from the plan the same way for every source.
//!
//! Servers only need some of a pack's files. Packs label client-only mods,
//! but often leave the label blank. For unlabeled files, we ask Modrinth,
//! which knows whether most mods run on a server, and skip the ones it says
//! do not. A client-only mod would otherwise crash the server at start.

use crate::content::source::Source;
use crate::http::Hash;
use crate::ids::Digest;
use crate::progress::{self, Reporter};
use crate::server::instance::{
    self, ManualDownload, ModMeta, ModpackLink, NewServer, ServerConfig,
};
use crate::server::loader::{self, LaunchTarget, Loader};
use crate::util::RelPath;
use crate::{
    Launcher, content::atlauncher, content::curseforge, content::ftb, content::modrinth,
    content::mods, content::technic, server::mojang,
};
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const DOWNLOAD_CONCURRENCY: usize = 6;

// ---------------------------------------------------------------------------
// The plan every source produces
// ---------------------------------------------------------------------------

/// Whether a server needs a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerSide {
    Needed,
    Unsupported,
    /// The pack does not say. Modrinth is asked; the file is kept unless it
    /// says the project does not run on servers.
    Unknown,
}

#[derive(Clone, Debug)]
pub struct PlanFile {
    /// Where it goes in the server folder.
    pub path: RelPath,
    /// Mirrors, tried in order.
    pub urls: Vec<String>,
    pub hash: Option<Hash>,
    /// Used to look the file up on Modrinth.
    pub sha1: Option<Digest>,
    pub server: ServerSide,
    /// What the source told us about the mod, if anything.
    pub meta: Option<ModMeta>,
}

/// Folders inside an archive to copy into the server, in order.
#[derive(Clone, Debug)]
pub struct Overrides {
    pub archive: PathBuf,
    /// Each is empty (the whole archive) or ends with `/`.
    pub folders: Vec<String>,
    /// Where in the server to copy them: empty for the server folder itself,
    /// or a folder ending with `/`, like `mods/`.
    pub target: String,
    /// Set for a ready-made server pack. Skips the files that start a server
    /// (jars and scripts at the top, and `libraries/`): Baleya installs and
    /// starts the server itself.
    pub skip_launch_files: bool,
}

impl Overrides {
    /// Copies the given folders to the server folder.
    pub fn new(archive: impl Into<PathBuf>, folders: Vec<String>) -> Self {
        Overrides {
            archive: archive.into(),
            folders,
            target: String::new(),
            skip_launch_files: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PackPlan {
    pub name: String,
    pub game_version: String,
    pub loader: Loader,
    pub loader_version: Option<String>,
    pub files: Vec<PlanFile>,
    pub overrides: Vec<Overrides>,
    pub manual: Vec<ManualDownload>,
    pub link: ModpackLink,
    pub icon_url: Option<String>,
    /// For a pack that brings its own server jar (old Technic packs): the
    /// jar to start, relative to the server folder. The loader is then not
    /// installed.
    pub bundled_jar: Option<String>,
    /// For packs older than Forge's installer: files to lay over the vanilla
    /// server jar, in order (Forge first, usually). Each is also in `files`,
    /// so it is downloaded with them. Paths are relative to the server.
    pub jar_mods: Vec<RelPath>,
}

/// The server jar Baleya builds from the vanilla jar and a pack's jar mods.
const MERGED_JAR: &str = "minecraft_server_modded.jar";

/// Where a modpack comes from.
#[derive(Clone, Debug)]
pub enum ModpackSource {
    /// A `.mrpack` or CurseForge `.zip` on disk.
    File(PathBuf),
    /// A modpack version on Modrinth, CurseForge or FTB.
    Remote {
        source: Source,
        project_id: String,
        version_id: String,
    },
}

impl ModpackSource {
    /// The project being installed, for matching install jobs to search hits.
    pub fn project(&self) -> Option<(Source, &str)> {
        match self {
            ModpackSource::File(_) => None,
            ModpackSource::Remote {
                source, project_id, ..
            } => Some((*source, project_id)),
        }
    }
}

pub struct ModpackInstall {
    pub source: ModpackSource,
    /// Defaults to the modpack's name.
    pub name: Option<String>,
    pub memory_mb: u32,
    pub accept_eula: bool,
}

// ---------------------------------------------------------------------------
// Installing a plan
// ---------------------------------------------------------------------------

/// Creates a new server from a modpack.
pub async fn install(
    launcher: &Launcher,
    request: ModpackInstall,
    reporter: &Reporter,
) -> Result<ServerConfig> {
    progress::step(reporter, "Looking up the modpack");
    let mut plan = plan(launcher, &request.source, reporter).await?;
    fetch_manual_from_modrinth(launcher, &mut plan).await;
    if !plan.jar_mods.is_empty() {
        plan.bundled_jar = Some(MERGED_JAR.into());
    }
    let new = NewServer {
        name: request.name.clone().unwrap_or_else(|| plan.name.clone()),
        game_version: plan.game_version.clone(),
        loader: plan.loader,
        loader_version: plan.loader_version.clone(),
        memory_mb: request.memory_mb,
        accept_eula: request.accept_eula,
    };
    let (id, dir) = instance::allocate(launcher, &new.name)?;
    let result = async {
        let bundled = plan.bundled_jar.as_deref().map(LaunchTarget::jar);
        let mut config = instance::install_base(launcher, &id, &new, bundled, reporter).await?;
        let kept = download_files(launcher, &plan.files, &dir, reporter).await?;
        progress::step(reporter, "Copying modpack files");
        for overrides in &plan.overrides {
            let (overrides, dir) = (overrides.clone(), dir.clone());
            tokio::task::spawn_blocking(move || extract(&overrides, &dir)).await??;
        }
        if !plan.jar_mods.is_empty() {
            progress::step(reporter, "Adding Forge to the Minecraft server");
            let detail = mojang::version_detail(launcher, &plan.game_version).await?;
            let vanilla = dir.join(format!("minecraft_server.{}.jar", plan.game_version));
            mojang::download_server_jar(launcher, &detail, &vanilla, reporter).await?;
            let mods: Vec<PathBuf> = plan.jar_mods.iter().map(|p| p.under(&dir)).collect();
            let out = dir.join(MERGED_JAR);
            tokio::task::spawn_blocking(move || loader::merge_jar_mods(&vanilla, &mods, &out))
                .await??;
        }
        if let Some(jar) = &plan.bundled_jar {
            if !dir.join(jar).is_file() {
                bail!("the modpack has no {jar} to start the server with");
            }
            loader::fetch_legacy_fml_libs(launcher, &dir, &dir.join(jar), &plan.game_version)
                .await?;
        }
        for file in kept {
            if let (Some(name), Some(mut meta)) =
                (file.path.as_str().strip_prefix("mods/"), file.meta)
            {
                meta.from_modpack = true;
                config.mods.insert(name.to_string(), meta);
            }
        }
        config.modpack = Some(plan.link.clone());
        config.icon_url = plan.icon_url.clone();
        config.manual_downloads = plan.manual.clone();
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

async fn plan(
    launcher: &Launcher,
    source: &ModpackSource,
    reporter: &Reporter,
) -> Result<PackPlan> {
    match source {
        ModpackSource::File(path) => {
            let path = path.clone();
            let kind = {
                let path = path.clone();
                tokio::task::spawn_blocking(move || ArchiveKind::detect(&path)).await??
            };
            match kind {
                ArchiveKind::Mrpack => mrpack_plan(&path, None, None),
                ArchiveKind::CurseForge => {
                    curseforge::plan_from_zip(launcher, &path, None, None, reporter).await
                }
            }
        }
        ModpackSource::Remote {
            source,
            project_id,
            version_id,
        } => match source {
            Source::Modrinth => modrinth_plan(launcher, project_id, version_id, reporter).await,
            Source::CurseForge => {
                curseforge::plan(launcher, project_id, version_id, reporter).await
            }
            Source::Ftb => ftb::plan(launcher, project_id, version_id, reporter).await,
            Source::AtLauncher => {
                atlauncher::plan(launcher, project_id, version_id, reporter).await
            }
            Source::Technic => technic::plan(launcher, project_id, version_id, reporter).await,
        },
    }
}

/// Some authors do not let other apps download their files from CurseForge,
/// so the user has to fetch those by hand. Many of the same files are on
/// Modrinth, which does allow it: a file with the same sha1 is the same file.
/// Moves every such file from the hand-download list to the download list.
async fn fetch_manual_from_modrinth(launcher: &Launcher, plan: &mut PackPlan) {
    let hashes: Vec<Digest> = plan.manual.iter().filter_map(|m| m.sha1.clone()).collect();
    if hashes.is_empty() {
        return;
    }
    let found = match modrinth::files_by_sha1(launcher, &hashes).await {
        Ok(found) => found,
        Err(error) => {
            tracing::warn!("could not look for hand downloads on Modrinth: {error:#}");
            return;
        }
    };
    plan.manual.retain(|m| {
        let Some(file) = m.sha1.as_ref().and_then(|h| found.get(h)) else {
            return true;
        };
        tracing::info!("downloading {} from Modrinth instead", m.file_name);
        plan.files.push(PlanFile {
            path: m.path.clone(),
            urls: vec![file.url.clone()],
            hash: m.sha1.clone().map(Hash::Sha1),
            sha1: m.sha1.clone(),
            server: ServerSide::Unknown,
            meta: Some(ModMeta {
                source: Source::Modrinth,
                project_id: Some(file.project_id.clone()),
                version_id: Some(file.version_id.clone()),
                title: m.title.clone(),
                version_number: Some(file.version_number.clone()),
                icon_url: None,
                from_modpack: false,
            }),
        });
        false
    });
}

/// Downloads the files a server needs. Returns the files it kept.
async fn download_files(
    launcher: &Launcher,
    files: &[PlanFile],
    dir: &Path,
    reporter: &Reporter,
) -> Result<Vec<PlanFile>> {
    let files: Vec<PlanFile> = files
        .iter()
        .filter(|f| f.server != ServerSide::Unsupported && !is_client_path(f.path.as_str()))
        .cloned()
        .collect();
    let files = drop_client_only(launcher, files).await;
    let total = files.len() as u64;
    let done = Arc::new(AtomicU64::new(0));
    let message = format!("Downloading {total} mods and files");
    progress::fraction(reporter, &message, 0, total);

    // Each future owns its data, so the stream of futures is Send.
    let results: Vec<Result<()>> = futures_util::stream::iter(files.clone())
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
    results.into_iter().collect::<Result<()>>()?;
    Ok(files)
}

/// Folders only the game client reads. Packs do not always mark their files
/// as client-only, so these are skipped by path.
const CLIENT_FOLDERS: [&str; 4] = [
    "shaderpacks/",
    "resourcepacks/",
    "kubejs/assets/",
    "kubejs/client_scripts/",
];

fn is_client_path(path: &str) -> bool {
    CLIENT_FOLDERS.iter().any(|folder| path.starts_with(folder))
}

/// Files in a ready-made server pack that install or start the server.
fn is_launch_file(path: &str) -> bool {
    if path.starts_with("libraries/") {
        return true;
    }
    let top_level = !path.trim_end_matches('/').contains('/');
    let lower = path.to_ascii_lowercase();
    top_level
        && [".jar", ".sh", ".bat", ".cmd", ".command", ".ps1"]
            .iter()
            .any(|ext| lower.ends_with(ext))
}

/// Drops files of unknown server support that Modrinth says are client-only.
/// If Modrinth cannot be reached, keeps every file.
async fn drop_client_only(launcher: &Launcher, files: Vec<PlanFile>) -> Vec<PlanFile> {
    let hashes: Vec<Digest> = files
        .iter()
        .filter(|f| f.server == ServerSide::Unknown)
        .filter_map(|f| f.sha1.clone())
        .collect();
    if hashes.is_empty() {
        return files;
    }
    let client_only = match client_only_hashes(launcher, &hashes).await {
        Ok(set) => set,
        Err(error) => {
            tracing::warn!("could not check which modpack files are client-only: {error:#}");
            return files;
        }
    };
    files
        .into_iter()
        .filter(|f| {
            let skip = f.sha1.as_ref().is_some_and(|h| client_only.contains(h));
            if skip {
                tracing::info!("skipping client-only {}", f.path);
            }
            !skip
        })
        .collect()
}

/// Returns the sha1 hashes, out of `hashes`, of files whose Modrinth project
/// does not run on a server.
async fn client_only_hashes(launcher: &Launcher, hashes: &[Digest]) -> Result<HashSet<Digest>> {
    let versions = modrinth::versions_by_sha1(launcher, hashes).await?;
    let mut ids: Vec<&str> = versions.values().map(|v| v.project_id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let projects = launcher.modrinth().project_get_multiple(&ids).await?;
    let unsupported: HashSet<&str> = projects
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

/// Downloads one file, trying each of its mirrors in turn.
async fn download_one(launcher: &Launcher, file: &PlanFile, dir: &Path) -> Result<()> {
    let dest = file.path.under(dir);
    if file.urls.is_empty() {
        bail!("{} has no download links", file.path);
    }
    let mut last_error = None;
    for url in &file.urls {
        match launcher
            .http()
            .download(url, &dest, file.hash.as_ref(), &|_, _| {})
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

/// Copies each of `overrides.folders` from the archive into `dir`.
fn extract(overrides: &Overrides, dir: &Path) -> Result<()> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&overrides.archive)?)?;
    for prefix in &overrides.folders {
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i)?;
            let name = entry.name().replace('\\', "/");
            let Some(relative) = name.strip_prefix(prefix.as_str()) else {
                continue;
            };
            let relative = format!("{}{relative}", overrides.target);
            if relative.is_empty()
                || is_client_path(&relative)
                || (overrides.skip_launch_files && is_launch_file(&relative))
            {
                continue;
            }
            let dest = RelPath::new(&relative)
                .with_context(|| format!("the modpack has an unsafe path: {name}"))?
                .under(dir);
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

// ---------------------------------------------------------------------------
// Archives on disk
// ---------------------------------------------------------------------------

enum ArchiveKind {
    Mrpack,
    CurseForge,
}

impl ArchiveKind {
    fn detect(path: &Path) -> Result<Self> {
        let zip = zip::ZipArchive::new(std::fs::File::open(path)?)
            .context("the modpack is not a valid zip file")?;
        let has = |name: &str| zip.file_names().any(|n| n == name);
        if has(MRPACK_INDEX) {
            Ok(ArchiveKind::Mrpack)
        } else if has(curseforge::MANIFEST) {
            Ok(ArchiveKind::CurseForge)
        } else {
            bail!(
                "this is not a modpack Baleya knows: it has neither {MRPACK_INDEX} (Modrinth) \
                 nor {} (CurseForge)",
                curseforge::MANIFEST
            )
        }
    }
}

/// Reads a text file out of a zip.
pub(crate) fn read_zip_text(archive: &Path, name: &str) -> Result<String> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(archive)?)
        .context("the modpack is not a valid zip file")?;
    let mut text = String::new();
    zip.by_name(name)
        .with_context(|| format!("the modpack has no {name}"))?
        .read_to_string(&mut text)?;
    Ok(text)
}

// ---------------------------------------------------------------------------
// Modrinth's .mrpack format
//
// A zip holding `modrinth.index.json` (the Minecraft and loader versions, plus
// files to download with hashes and per-side support) and override folders:
// `overrides/` for both sides, `server-overrides/` on top for servers.
// Reference: https://support.modrinth.com/en/articles/8802351
// ---------------------------------------------------------------------------

const MRPACK_INDEX: &str = "modrinth.index.json";

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackIndex {
    pub game: String,
    pub version_id: String,
    pub name: String,
    pub files: Vec<PackFile>,
    pub dependencies: HashMap<String, String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackFile {
    pub path: RelPath,
    pub hashes: HashMap<String, String>,
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    pub downloads: Vec<String>,
}

impl PackFile {
    fn server_side(&self) -> ServerSide {
        match self.env.as_ref().and_then(|env| env.get("server")) {
            Some(side) if side == "unsupported" => ServerSide::Unsupported,
            Some(side) if side == "required" || side == "optional" => ServerSide::Needed,
            _ => ServerSide::Unknown,
        }
    }

    fn into_plan_file(self) -> PlanFile {
        let server = self.server_side();
        let sha1 = self.hashes.get("sha1").and_then(|h| Digest::parse(h));
        let hash = self
            .hashes
            .get("sha512")
            .and_then(|h| Digest::parse(h))
            .map(Hash::Sha512)
            .or_else(|| sha1.clone().map(Hash::Sha1));
        PlanFile {
            path: self.path,
            urls: self.downloads,
            hash,
            sha1,
            server,
            meta: None,
        }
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

fn mrpack_plan(
    archive: &Path,
    link: Option<ModpackLink>,
    icon_url: Option<String>,
) -> Result<PackPlan> {
    let index: PackIndex = serde_json::from_str(&read_zip_text(archive, MRPACK_INDEX)?)
        .context("modrinth.index.json is not valid")?;
    if index.game != "minecraft" {
        bail!("the modpack is for {}, not Minecraft", index.game);
    }
    let (game_version, loader, loader_version) = index.target()?;
    let link = link.unwrap_or_else(|| ModpackLink {
        source: Source::Modrinth,
        project_id: None,
        version_id: None,
        title: index.name.clone(),
        version_number: index.version_id.clone(),
    });
    Ok(PackPlan {
        name: index.name,
        game_version,
        loader,
        loader_version,
        files: index
            .files
            .into_iter()
            .map(PackFile::into_plan_file)
            .collect(),
        overrides: vec![Overrides::new(
            archive,
            vec!["overrides/".into(), "server-overrides/".into()],
        )],
        manual: Vec::new(),
        link,
        icon_url,
        bundled_jar: None,
        jar_mods: Vec::new(),
    })
}

async fn modrinth_plan(
    launcher: &Launcher,
    project_id: &str,
    version_id: &str,
    reporter: &Reporter,
) -> Result<PackPlan> {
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
            Some(&Hash::Sha1(Digest::new(&file.hashes.sha1))),
            &|d, t| progress::fraction(reporter, &message, d, t.unwrap_or(file.size as u64)),
        )
        .await?;
    let link = ModpackLink {
        source: Source::Modrinth,
        project_id: Some(project.id.clone()),
        version_id: Some(version.id.clone()),
        title: project.title.clone(),
        version_number: version.version_number.clone(),
    };
    let icon = project.icon_url.map(|u| u.to_string());
    let mut plan = mrpack_plan(&dest, Some(link), icon)?;
    plan.name = project.title;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(env: Option<(&str, &str)>) -> PackFile {
        PackFile {
            path: RelPath::parse("mods/a.jar").unwrap(),
            hashes: HashMap::new(),
            env: env.map(|(c, s)| {
                HashMap::from([("client".into(), c.into()), ("server".into(), s.into())])
            }),
            downloads: vec![],
        }
    }

    #[test]
    fn mrpack_server_side() {
        assert_eq!(file(None).server_side(), ServerSide::Unknown);
        assert_eq!(
            file(Some(("required", "required"))).server_side(),
            ServerSide::Needed
        );
        assert_eq!(
            file(Some(("required", "optional"))).server_side(),
            ServerSide::Needed
        );
        assert_eq!(
            file(Some(("required", "unknown"))).server_side(),
            ServerSide::Unknown
        );
        assert_eq!(
            file(Some(("required", "unsupported"))).server_side(),
            ServerSide::Unsupported
        );
    }

    #[test]
    fn client_folders() {
        assert!(is_client_path("shaderpacks/x/shaders/a.fsh"));
        assert!(is_client_path("kubejs/assets/kubejs/textures/a.png"));
        assert!(!is_client_path("kubejs/server_scripts/a.js"));
        assert!(!is_client_path("datapacks/ftb/data/a.json"));
    }

    #[test]
    fn target_from_dependencies() {
        let index = PackIndex {
            game: "minecraft".into(),
            version_id: "1".into(),
            name: "Pack".into(),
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
