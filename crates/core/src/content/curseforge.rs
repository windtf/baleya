//! CurseForge: searching, installing mods, and turning modpacks into plans.
//!
//! The API needs a key (see [`Launcher::curseforge_key`]). CurseForge
//! modpacks are zips with a `manifest.json` that lists mods by project and
//! file id, plus an `overrides/` folder. Ids are turned into download links
//! through the API.
//!
//! Some authors forbid other apps from downloading their files; the API then
//! gives no download link. Those files become [`ManualDownload`]s that the
//! user downloads from the CurseForge website, as Prism Launcher does.
//!
//! API reference: <https://docs.curseforge.com/rest-api/>

use crate::content::modpack::{Overrides, PackPlan, PlanFile, ServerSide, read_zip_text};
use crate::content::source::{
    PackVersion, ProjectHit, ProjectKind, SearchPage, SearchQuery, SortBy, Source,
};
use crate::http::Hash;
use crate::ids::Digest;
use crate::progress::{self, Reporter};
use crate::server::instance::{ManualDownload, ModMeta, ModpackLink, ServerConfig};
use crate::server::loader::Loader;
use crate::util::RelPath;
use crate::{Launcher, content::mods};
use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

pub const MANIFEST: &str = "manifest.json";
pub const NO_KEY: &str = "This build of Baleya has no CurseForge API key.";

const API: &str = "https://api.curseforge.com/v1";
const MINECRAFT: u32 = 432;
const CLASS_MODS: u32 = 6;
const CLASS_MODPACKS: u32 = 4471;
/// `relationType` of a dependency the mod cannot run without.
const REQUIRED_DEPENDENCY: u8 = 3;
/// The API refuses `index + pageSize` above this.
const MAX_RESULTS: usize = 10_000;

// ---------------------------------------------------------------------------
// API types (only the fields Baleya uses)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct Envelope<T> {
    data: T,
    #[serde(default)]
    pagination: Option<Pagination>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pagination {
    total_count: usize,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CfMod {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub download_count: f64,
    #[serde(default)]
    pub authors: Vec<Named>,
    #[serde(default)]
    pub logo: Option<Logo>,
    #[serde(default)]
    pub class_id: Option<u32>,
    #[serde(default)]
    pub links: Links,
    #[serde(default)]
    pub categories: Vec<Named>,
}

impl CfMod {
    fn icon(&self) -> Option<String> {
        self.logo
            .as_ref()
            .and_then(|l| l.thumbnail_url.clone().or_else(|| l.url.clone()))
            .filter(|u| !u.is_empty())
    }

    /// The file's page on the CurseForge website, where it can be downloaded.
    fn file_page(&self, file_id: u64) -> String {
        let base = self
            .links
            .website_url
            .clone()
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| {
                format!("https://www.curseforge.com/minecraft/mc-mods/{}", self.slug)
            });
        format!("{}/files/{file_id}", base.trim_end_matches('/'))
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Named {
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Logo {
    #[serde(default)]
    pub thumbnail_url: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Links {
    #[serde(default)]
    pub website_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CfFile {
    pub id: u64,
    pub mod_id: u64,
    pub display_name: String,
    pub file_name: String,
    /// 1 release, 2 beta, 3 alpha.
    pub release_type: u8,
    #[serde(default)]
    pub hashes: Vec<FileHash>,
    pub file_date: String,
    #[serde(default)]
    pub file_length: u64,
    /// Missing when the author forbids downloads from other apps.
    #[serde(default)]
    pub download_url: Option<String>,
    #[serde(default)]
    pub game_versions: Vec<String>,
    #[serde(default)]
    pub dependencies: Vec<Dependency>,
    #[serde(default)]
    pub is_server_pack: Option<bool>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct FileHash {
    pub value: String,
    /// 1 sha1, 2 md5.
    pub algo: u8,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Dependency {
    pub mod_id: u64,
    pub relation_type: u8,
}

impl CfFile {
    fn sha1(&self) -> Option<Digest> {
        self.hashes
            .iter()
            .find(|h| h.algo == 1)
            .and_then(|h| Digest::parse(&h.value))
    }

    /// CurseForge tags files with "Client" and "Server" when the author says
    /// which sides they run on. Most files have neither tag.
    fn server_side(&self) -> ServerSide {
        let has = |tag: &str| self.game_versions.iter().any(|v| v == tag);
        if has("Server") {
            ServerSide::Needed
        } else if has("Client") {
            ServerSide::Unsupported
        } else {
            ServerSide::Unknown
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

fn key(launcher: &Launcher) -> Result<String> {
    launcher.curseforge_key().context(NO_KEY)
}

async fn send<T: DeserializeOwned>(
    launcher: &Launcher,
    request: reqwest::RequestBuilder,
    what: &str,
) -> Result<Envelope<T>> {
    let response = request
        .header("x-api-key", key(launcher)?)
        .header("accept", "application/json")
        .send()
        .await
        .with_context(|| format!("could not reach CurseForge ({what})"))?;
    let status = response.status();
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::UNAUTHORIZED {
        bail!("CurseForge refused this build's API key ({status}).");
    }
    if !status.is_success() {
        bail!("CurseForge returned HTTP {status} ({what})");
    }
    response
        .json()
        .await
        .with_context(|| format!("unexpected response from CurseForge ({what})"))
}

async fn get<T: DeserializeOwned>(
    launcher: &Launcher,
    path: &str,
    query: &[(&str, String)],
) -> Result<Envelope<T>> {
    let request = launcher
        .http()
        .client()
        .get(format!("{API}{path}"))
        .query(query);
    send(launcher, request, path).await
}

async fn post<T: DeserializeOwned, B: Serialize>(
    launcher: &Launcher,
    path: &str,
    body: &B,
) -> Result<T> {
    let request = launcher
        .http()
        .client()
        .post(format!("{API}{path}"))
        .json(body);
    Ok(send(launcher, request, path).await?.data)
}

pub async fn get_mod(launcher: &Launcher, id: &str) -> Result<CfMod> {
    Ok(get(launcher, &format!("/mods/{id}"), &[]).await?.data)
}

async fn get_file(launcher: &Launcher, mod_id: &str, file_id: &str) -> Result<CfFile> {
    Ok(
        get(launcher, &format!("/mods/{mod_id}/files/{file_id}"), &[])
            .await?
            .data,
    )
}

async fn get_mods(launcher: &Launcher, ids: Vec<u64>) -> Result<HashMap<u64, CfMod>> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Body {
        mod_ids: Vec<u64>,
    }
    let mut out = HashMap::new();
    for chunk in ids.chunks(500) {
        let mods: Vec<CfMod> = post(
            launcher,
            "/mods",
            &Body {
                mod_ids: chunk.to_vec(),
            },
        )
        .await?;
        out.extend(mods.into_iter().map(|m| (m.id, m)));
    }
    Ok(out)
}

async fn get_files(launcher: &Launcher, ids: Vec<u64>) -> Result<HashMap<u64, CfFile>> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Body {
        file_ids: Vec<u64>,
    }
    let mut out = HashMap::new();
    for chunk in ids.chunks(500) {
        let files: Vec<CfFile> = post(
            launcher,
            "/mods/files",
            &Body {
                file_ids: chunk.to_vec(),
            },
        )
        .await?;
        out.extend(files.into_iter().map(|f| (f.id, f)));
    }
    Ok(out)
}

/// CurseForge's numbers for mod loaders.
fn loader_type(loader: Loader) -> Option<u8> {
    match loader {
        Loader::Vanilla => None,
        Loader::Forge => Some(1),
        Loader::Fabric => Some(4),
        Loader::Quilt => Some(5),
        Loader::NeoForge => Some(6),
    }
}

/// Loaders whose mods run on `loader`, best first (Quilt runs Fabric mods).
fn loader_types(loader: Loader) -> Vec<u8> {
    loader
        .compatible_mod_loaders()
        .iter()
        .filter_map(|id| Loader::from_id(id))
        .filter_map(loader_type)
        .collect()
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

pub async fn search(launcher: &Launcher, query: &SearchQuery) -> Result<SearchPage> {
    let limit = query.limit.clamp(1, 50);
    if query.offset + limit > MAX_RESULTS {
        return Ok(SearchPage {
            hits: Vec::new(),
            total: MAX_RESULTS,
        });
    }
    let class = match query.kind {
        ProjectKind::Mod => CLASS_MODS,
        ProjectKind::Modpack => CLASS_MODPACKS,
    };
    // CurseForge has no relevance sort; popularity ranks search results best.
    let sort = match query.sort {
        SortBy::Relevance => 2,
        SortBy::Updated => 3,
        SortBy::Downloads => 6,
    };
    let mut params = vec![
        ("gameId", MINECRAFT.to_string()),
        ("classId", class.to_string()),
        ("searchFilter", query.text.clone()),
        ("sortField", sort.to_string()),
        ("sortOrder", "desc".to_string()),
        ("index", query.offset.to_string()),
        ("pageSize", limit.to_string()),
    ];
    if let Some(version) = &query.game_version {
        params.push(("gameVersion", version.clone()));
    }
    if let Some(loader) = query.loader {
        let types = loader_types(loader);
        if !types.is_empty() {
            let list: Vec<String> = types.iter().map(u8::to_string).collect();
            params.push(("modLoaderTypes", format!("[{}]", list.join(","))));
        }
    }
    let response: Envelope<Vec<CfMod>> = get(launcher, "/mods/search", &params)
        .await
        .context("CurseForge search failed")?;
    let total = response
        .pagination
        .map_or(response.data.len(), |p| p.total_count.min(MAX_RESULTS));
    Ok(SearchPage {
        total,
        hits: response.data.into_iter().map(hit).collect(),
    })
}

fn hit(m: CfMod) -> ProjectHit {
    ProjectHit {
        source: Source::CurseForge,
        project_id: m.id.to_string(),
        icon_url: m.icon(),
        slug: Some(m.slug),
        title: m.name,
        description: m.summary,
        author: m
            .authors
            .first()
            .map(|a| a.name.clone())
            .unwrap_or_default(),
        downloads: m.download_count.max(0.0) as u64,
        categories: m.categories.into_iter().map(|c| c.name).take(4).collect(),
    }
}

/// Splits CurseForge's `gameVersions` into Minecraft versions and loaders.
fn split_game_versions(tags: &[String]) -> (Vec<String>, Vec<String>) {
    let (games, others): (Vec<&String>, Vec<&String>) = tags
        .iter()
        .partition(|t| t.starts_with(|c: char| c.is_ascii_digit()));
    let loaders = others
        .into_iter()
        .map(|t| t.to_lowercase())
        .filter(|t| Loader::from_id(t).is_some())
        .collect();
    (games.into_iter().cloned().collect(), loaders)
}

pub async fn modpack_versions(launcher: &Launcher, project_id: &str) -> Result<Vec<PackVersion>> {
    let params = [("pageSize", "50".to_string())];
    let files: Vec<CfFile> = get(launcher, &format!("/mods/{project_id}/files"), &params)
        .await?
        .data;
    let mut files: Vec<CfFile> = files
        .into_iter()
        .filter(|f| f.is_server_pack != Some(true))
        .collect();
    files.sort_by(|a, b| b.file_date.cmp(&a.file_date));
    Ok(files
        .into_iter()
        .map(|f| {
            let (game_versions, loaders) = split_game_versions(&f.game_versions);
            PackVersion {
                id: f.id.to_string(),
                version_number: f.display_name.clone(),
                name: f.display_name,
                game_versions,
                loaders,
                published: f.file_date.chars().take(10).collect(),
            }
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Modpacks
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub minecraft: ManifestMinecraft,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub files: Vec<ManifestFile>,
    #[serde(default = "default_overrides")]
    pub overrides: String,
}

fn default_overrides() -> String {
    "overrides".into()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestMinecraft {
    pub version: String,
    #[serde(default)]
    pub mod_loaders: Vec<ManifestLoader>,
}

#[derive(Debug, Deserialize)]
pub struct ManifestLoader {
    pub id: String,
    #[serde(default)]
    pub primary: bool,
}

#[derive(Debug, Deserialize)]
pub struct ManifestFile {
    #[serde(rename = "projectID")]
    pub project_id: u64,
    #[serde(rename = "fileID")]
    pub file_id: u64,
    #[serde(default = "yes")]
    pub required: bool,
}

fn yes() -> bool {
    true
}

impl Manifest {
    /// The loader and its version, from an id like `forge-47.2.0`.
    pub fn loader(&self) -> Result<(Loader, Option<String>)> {
        let Some(entry) = self
            .minecraft
            .mod_loaders
            .iter()
            .find(|l| l.primary)
            .or(self.minecraft.mod_loaders.first())
        else {
            return Ok((Loader::Vanilla, None));
        };
        let (name, version) = entry
            .id
            .split_once('-')
            .with_context(|| format!("unknown mod loader {}", entry.id))?;
        let loader = Loader::from_id(name)
            .with_context(|| format!("Baleya cannot install the {name} mod loader"))?;
        Ok((loader, Some(version.to_string())))
    }
}

/// Plans a modpack version from CurseForge.
pub async fn plan(
    launcher: &Launcher,
    project_id: &str,
    file_id: &str,
    reporter: &Reporter,
) -> Result<PackPlan> {
    let project = get_mod(launcher, project_id).await?;
    let file = get_file(launcher, project_id, file_id).await?;
    let url = file.download_url.clone().with_context(|| {
        format!(
            "{}'s author does not allow other apps to download it. Download it from {} and \
             import the .zip instead.",
            project.name,
            project.file_page(file.id)
        )
    })?;
    let dest = launcher
        .dirs()
        .cache()
        .join(format!("curseforge-{}.zip", file.id));
    let message = format!("Downloading {}", project.name);
    let hash = file.sha1().map(Hash::Sha1);
    launcher
        .http()
        .download(&url, &dest, hash.as_ref(), &|d, t| {
            progress::fraction(reporter, &message, d, t.unwrap_or(file.file_length))
        })
        .await?;
    let link = ModpackLink {
        source: Source::CurseForge,
        project_id: Some(project.id.to_string()),
        version_id: Some(file.id.to_string()),
        title: project.name.clone(),
        version_number: file.display_name.clone(),
    };
    plan_from_zip(launcher, &dest, Some(link), project.icon(), reporter).await
}

/// Plans a CurseForge modpack zip, resolving its mods through the API.
pub async fn plan_from_zip(
    launcher: &Launcher,
    archive: &Path,
    link: Option<ModpackLink>,
    icon_url: Option<String>,
    reporter: &Reporter,
) -> Result<PackPlan> {
    let manifest: Manifest = {
        let archive = archive.to_path_buf();
        let text = tokio::task::spawn_blocking(move || read_zip_text(&archive, MANIFEST)).await??;
        serde_json::from_str(&text).context("manifest.json is not valid")?
    };
    let (loader, loader_version) = manifest.loader()?;
    progress::step(reporter, "Looking up the modpack's mods on CurseForge");
    let wanted: Vec<&ManifestFile> = manifest.files.iter().filter(|f| f.required).collect();
    let files = get_files(launcher, wanted.iter().map(|f| f.file_id).collect()).await?;
    let mods = get_mods(launcher, wanted.iter().map(|f| f.project_id).collect()).await?;
    let (files, manual) = plan_files(&wanted, &files, &mods);

    let link = link.unwrap_or_else(|| ModpackLink {
        source: Source::CurseForge,
        project_id: None,
        version_id: None,
        title: manifest.name.clone(),
        version_number: manifest.version.clone(),
    });
    Ok(PackPlan {
        name: link.title.clone(),
        game_version: manifest.minecraft.version.clone(),
        loader,
        loader_version,
        files,
        overrides: vec![Overrides::new(
            archive,
            vec![format!("{}/", manifest.overrides.trim_end_matches('/'))],
        )],
        manual,
        link,
        icon_url,
        bundled_jar: None,
        jar_mods: Vec::new(),
    })
}

/// Turns manifest entries into downloads, and files without a download link
/// into manual downloads. Only mods go on a server; resource packs, shaders
/// and the like are skipped.
fn plan_files(
    wanted: &[&ManifestFile],
    files: &HashMap<u64, CfFile>,
    mods: &HashMap<u64, CfMod>,
) -> (Vec<PlanFile>, Vec<ManualDownload>) {
    let mut planned = Vec::new();
    let mut manual = Vec::new();
    for entry in wanted {
        let Some(file) = files.get(&entry.file_id) else {
            tracing::warn!(
                "CurseForge has no file {} (project {}); skipping it",
                entry.file_id,
                entry.project_id
            );
            continue;
        };
        let project = mods.get(&entry.project_id);
        if project
            .and_then(|p| p.class_id)
            .is_some_and(|c| c != CLASS_MODS)
        {
            continue;
        }
        let server = file.server_side();
        if server == ServerSide::Unsupported {
            continue;
        }
        let Some(path) = RelPath::new(&format!("mods/{}", file.file_name)) else {
            tracing::warn!("skipping {}: unsafe file name", file.file_name);
            continue;
        };
        let title = project.map_or_else(|| file.display_name.clone(), |p| p.name.clone());
        let Some(url) = file.download_url.clone() else {
            manual.push(ManualDownload {
                title,
                file_name: file.file_name.clone(),
                page_url: project.map_or_else(
                    || format!("https://www.curseforge.com/projects/{}", entry.project_id),
                    |p| p.file_page(file.id),
                ),
                path,
                sha1: file.sha1(),
            });
            continue;
        };
        let sha1 = file.sha1();
        planned.push(PlanFile {
            path,
            urls: vec![url],
            hash: sha1.clone().map(Hash::Sha1),
            sha1,
            server,
            meta: Some(meta(project, file, title)),
        });
    }
    (planned, manual)
}

fn meta(project: Option<&CfMod>, file: &CfFile, title: String) -> ModMeta {
    ModMeta {
        source: Source::CurseForge,
        project_id: Some(file.mod_id.to_string()),
        version_id: Some(file.id.to_string()),
        title,
        version_number: Some(file.display_name.clone()),
        icon_url: project.and_then(CfMod::icon),
        from_modpack: false,
    }
}

// ---------------------------------------------------------------------------
// Mods
// ---------------------------------------------------------------------------

/// The newest file of a mod for this server, preferring the server's own
/// loader over a compatible one, then releases over betas and alphas.
async fn best_file(
    launcher: &Launcher,
    mod_id: u64,
    config: &ServerConfig,
) -> Result<Option<CfFile>> {
    for loader in loader_types(config.loader) {
        let params = [
            ("gameVersion", config.game_version.clone()),
            ("modLoaderType", loader.to_string()),
            ("pageSize", "50".to_string()),
        ];
        let mut files: Vec<CfFile> = get(launcher, &format!("/mods/{mod_id}/files"), &params)
            .await?
            .data;
        files.retain(|f| f.server_side() != ServerSide::Unsupported);
        files.sort_by(|a, b| {
            (a.release_type, std::cmp::Reverse(&a.file_date))
                .cmp(&(b.release_type, std::cmp::Reverse(&b.file_date)))
        });
        if let Some(file) = files.into_iter().next() {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

/// Installs a CurseForge mod and its required dependencies into the server.
/// Mods already installed are skipped. Returns the titles installed.
pub async fn install_mod(
    launcher: &Launcher,
    config: &mut ServerConfig,
    project_id: &str,
    reporter: &Reporter,
) -> Result<Vec<String>> {
    let first: u64 = project_id
        .parse()
        .with_context(|| format!("{project_id} is not a CurseForge project id"))?;
    let mods_dir = config.mods_dir(launcher);
    std::fs::create_dir_all(&mods_dir)?;
    let mut done: HashSet<u64> = config
        .mods
        .values()
        .filter(|m| m.source == Source::CurseForge)
        .filter_map(|m| m.project_id.as_deref()?.parse().ok())
        .collect();
    let mut queue = VecDeque::from([first]);
    let mut installed = Vec::new();

    while let Some(id) = queue.pop_front() {
        if !done.insert(id) {
            continue;
        }
        let project = get_mod(launcher, &id.to_string()).await?;
        progress::step(reporter, format!("Finding a version of {}", project.name));
        let file = best_file(launcher, id, config).await?.with_context(|| {
            format!(
                "{} has no version for {} {}",
                project.name, config.loader, config.game_version
            )
        })?;
        let url = match file.download_url.clone() {
            Some(url) => url,
            None => modrinth_copy(launcher, &file).await.with_context(|| {
                format!(
                    "{}'s author does not allow other apps to download it. Download it from \
                     {} and put it in the server's mods folder.",
                    project.name,
                    project.file_page(file.id)
                )
            })?,
        };
        let dest = RelPath::parse(&file.file_name)?.under(&mods_dir);
        let message = format!("Downloading {}", project.name);
        let hash = file.sha1().map(Hash::Sha1);
        launcher
            .http()
            .download(&url, &dest, hash.as_ref(), &|d, t| {
                progress::fraction(reporter, &message, d, t.unwrap_or(file.file_length))
            })
            .await?;
        let meta = meta(Some(&project), &file, project.name.clone());
        if !mods::record_install(launcher, config, &file.file_name, meta, id != first)? {
            // Another file already provides this mod and its dependencies.
            continue;
        }
        installed.push(project.name.clone());
        for dependency in &file.dependencies {
            if dependency.relation_type == REQUIRED_DEPENDENCY && !done.contains(&dependency.mod_id)
            {
                queue.push_back(dependency.mod_id);
            }
        }
    }
    progress::step(reporter, "Done");
    Ok(installed)
}

/// The link to the same file on Modrinth, for a file CurseForge will not
/// let Baleya download.
async fn modrinth_copy(launcher: &Launcher, file: &CfFile) -> Option<String> {
    let sha1 = file.sha1()?;
    let found = crate::content::modrinth::files_by_sha1(launcher, std::slice::from_ref(&sha1))
        .await
        .map_err(|e| tracing::warn!("could not ask Modrinth for {}: {e:#}", file.file_name))
        .ok()?;
    found.get(&sha1).map(|f| f.url.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(loader: &str) -> Manifest {
        serde_json::from_str(&format!(
            r#"{{"minecraft":{{"version":"1.12.2","modLoaders":[{{"id":"{loader}","primary":true}}]}},
                "manifestType":"minecraftModpack","name":"nomi-ceu","version":"1.7.7",
                "files":[{{"projectID":32274,"fileID":5172461,"required":true}}],
                "overrides":"overrides"}}"#
        ))
        .unwrap()
    }

    #[test]
    fn manifest_loader() {
        let (loader, version) = manifest("forge-14.23.5.2860").loader().unwrap();
        assert_eq!(
            (loader, version.as_deref()),
            (Loader::Forge, Some("14.23.5.2860"))
        );
        let (loader, version) = manifest("neoforge-21.1.77").loader().unwrap();
        assert_eq!(
            (loader, version.as_deref()),
            (Loader::NeoForge, Some("21.1.77"))
        );
        let (loader, _) = manifest("fabric-0.16.5").loader().unwrap();
        assert_eq!(loader, Loader::Fabric);
        assert!(manifest("liteloader-1.0").loader().is_err());
    }

    fn file(tags: &[&str], url: Option<&str>) -> CfFile {
        CfFile {
            id: 7,
            mod_id: 1,
            display_name: "Mod 1.0".into(),
            file_name: "mod-1.0.jar".into(),
            release_type: 1,
            hashes: vec![FileHash {
                value: "ABC".into(),
                algo: 1,
            }],
            file_date: "2025-01-01T00:00:00Z".into(),
            file_length: 1,
            download_url: url.map(str::to_string),
            game_versions: tags.iter().map(|t| t.to_string()).collect(),
            dependencies: vec![],
            is_server_pack: None,
        }
    }

    fn project(class_id: u32) -> CfMod {
        CfMod {
            id: 1,
            name: "Mod".into(),
            slug: "mod".into(),
            summary: String::new(),
            download_count: 0.0,
            authors: vec![],
            logo: None,
            class_id: Some(class_id),
            links: Links {
                website_url: Some("https://www.curseforge.com/minecraft/mc-mods/mod".into()),
            },
            categories: vec![],
        }
    }

    #[test]
    fn server_side_tags() {
        assert_eq!(
            file(&["Forge", "1.12.2"], None).server_side(),
            ServerSide::Unknown
        );
        assert_eq!(
            file(&["Client", "Server"], None).server_side(),
            ServerSide::Needed
        );
        assert_eq!(
            file(&["Client", "Forge"], None).server_side(),
            ServerSide::Unsupported
        );
    }

    #[test]
    fn plans_downloads_manual_files_and_skips_the_rest() {
        let entry = |p, f| ManifestFile {
            project_id: p,
            file_id: f,
            required: true,
        };
        let (a, b, c, d) = (entry(1, 10), entry(2, 20), entry(3, 30), entry(4, 40));
        let wanted = vec![&a, &b, &c, &d];
        let mut f10 = file(&["Forge"], Some("https://edge.forgecdn.net/files/a.jar"));
        f10.id = 10;
        let mut f20 = file(&["Forge"], None);
        f20.id = 20;
        f20.mod_id = 2;
        let mut f30 = file(&["Client"], Some("https://x/c.jar"));
        f30.id = 30;
        let mut f40 = file(&[], Some("https://x/pack.zip"));
        f40.id = 40;
        let files = HashMap::from([(10, f10), (20, f20), (30, f30), (40, f40)]);
        let mods = HashMap::from([
            (1, project(CLASS_MODS)),
            (2, project(CLASS_MODS)),
            (3, project(CLASS_MODS)),
            (4, project(12)), // a resource pack
        ]);
        let (planned, manual) = plan_files(&wanted, &files, &mods);
        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0].path.as_str(), "mods/mod-1.0.jar");
        assert_eq!(planned[0].sha1.as_ref().map(Digest::as_str), Some("abc"));
        assert_eq!(manual.len(), 1);
        assert_eq!(
            manual[0].page_url,
            "https://www.curseforge.com/minecraft/mc-mods/mod/files/20"
        );
    }

    #[test]
    fn splits_game_versions() {
        let tags: Vec<String> = ["Forge", "1.12.2", "Client", "NeoForge"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (games, loaders) = split_game_versions(&tags);
        assert_eq!(games, vec!["1.12.2"]);
        assert_eq!(loaders, vec!["forge", "neoforge"]);
    }
}
