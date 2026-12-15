//! ATLauncher modpacks.
//!
//! ATLauncher publishes one list of all its packs, and one `Configs.json` per
//! pack version. That file names the Minecraft version, the loader and every
//! mod, with its folder type, download link, md5 and whether the server needs
//! it. Most versions also have a `Configs.zip` holding the pack's config
//! folders. Some mods are zips to unpack rather than jars to copy.
//!
//! The format is ATLauncher's own; this module reads only the fields servers
//! need. ATLauncher's source (GPL) was not copied: the field meanings come
//! from reading the published JSON.

use crate::Launcher;
use crate::content::modpack::{Overrides, PackPlan, PlanFile, ServerSide};
use crate::content::source::{PackVersion, ProjectHit, SearchPage, SearchQuery, SortBy, Source};
use crate::http::Hash;
use crate::ids::Digest;
use crate::progress::{self, Reporter};
use crate::server::instance::{ManualDownload, ModpackLink};
use crate::server::loader::Loader;
use crate::util::RelPath;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

const CDN: &str = "https://download.nodecdn.net/containers/atl";

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pack {
    pub id: u64,
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub position: u64,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub create_server: bool,
    #[serde(default)]
    pub versions: Vec<VersionSummary>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct VersionSummary {
    pub version: String,
    #[serde(default)]
    pub minecraft: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub version: String,
    pub minecraft: String,
    #[serde(default)]
    pub loader: Option<LoaderConfig>,
    #[serde(default)]
    pub configs: Option<ConfigsZip>,
    #[serde(default)]
    pub no_configs: bool,
    #[serde(default)]
    pub mods: Vec<Mod>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct LoaderConfig {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub metadata: LoaderMetadata,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct LoaderMetadata {
    /// Forge and NeoForge.
    #[serde(default)]
    pub version: Option<String>,
    /// Fabric and Quilt.
    #[serde(default)]
    pub loader: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ConfigsZip {
    #[serde(default)]
    pub sha1: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mod {
    pub name: String,
    #[serde(default)]
    pub version: String,
    pub url: String,
    pub file: String,
    /// `server` (on ATLauncher's CDN), `direct` (a full link) or `browser`
    /// (a web page; the user downloads it by hand).
    pub download: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub md5: Option<String>,
    #[serde(default = "yes")]
    pub server: bool,
    #[serde(default)]
    pub optional: bool,
    #[serde(default)]
    pub server_optional: Option<bool>,
    #[serde(default)]
    pub selected: bool,
    /// Installed only when the named mod is.
    #[serde(default)]
    pub linked: Option<String>,
    /// Names of mods this one needs.
    #[serde(default)]
    pub depends: Vec<String>,
    /// For `extract` mods: `root`, `mods` or `coremods`.
    #[serde(default)]
    pub extract_to: Option<String>,
    /// For `extract` mods: the folder inside the zip to unpack.
    #[serde(default)]
    pub extract_folder: Option<String>,
    #[serde(default)]
    pub website: Option<String>,
}

fn yes() -> bool {
    true
}

/// ATLauncher's folder name for a pack: its name with only letters and
/// digits kept.
fn safe_name(name: &str) -> String {
    name.chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

fn icon(name: &str) -> String {
    format!(
        "{CDN}/launcher/images/{}.png",
        safe_name(name).to_lowercase()
    )
}

async fn packs(launcher: &Launcher) -> Result<Vec<Pack>> {
    let packs: Vec<Pack> = launcher
        .http()
        .json(&format!("{CDN}/launcher/json/packsnew.json"))
        .await
        .context("could not load ATLauncher's pack list")?;
    Ok(packs
        .into_iter()
        .filter(|p| p.kind == "public" && p.create_server && !p.versions.is_empty())
        .collect())
}

async fn get_pack(launcher: &Launcher, id: &str) -> Result<Pack> {
    packs(launcher)
        .await?
        .into_iter()
        .find(|p| p.id.to_string() == id)
        .with_context(|| format!("ATLauncher has no public pack {id}"))
}

pub async fn search(launcher: &Launcher, query: &SearchQuery) -> Result<SearchPage> {
    let text = query.text.trim().to_lowercase();
    let mut packs: Vec<Pack> = packs(launcher)
        .await?
        .into_iter()
        .filter(|p| {
            text.is_empty()
                || p.name.to_lowercase().contains(&text)
                || p.description
                    .as_deref()
                    .unwrap_or("")
                    .to_lowercase()
                    .contains(&text)
        })
        .filter(|p| {
            query
                .game_version
                .as_ref()
                .is_none_or(|v| p.versions.iter().any(|ver| &ver.minecraft == v))
        })
        .collect();
    // ATLauncher has no download counts or dates; its own order is the
    // only one there is. Name matches come before description matches.
    packs.sort_by_key(|p| p.position);
    if !text.is_empty() && query.sort == SortBy::Relevance {
        packs.sort_by_key(|p| !p.name.to_lowercase().contains(&text));
    }
    let total = packs.len();
    Ok(SearchPage {
        total,
        hits: packs
            .into_iter()
            .skip(query.offset)
            .take(query.limit)
            .map(hit)
            .collect(),
    })
}

fn hit(p: Pack) -> ProjectHit {
    ProjectHit {
        source: Source::AtLauncher,
        project_id: p.id.to_string(),
        slug: Some(safe_name(&p.name)),
        icon_url: Some(icon(&p.name)),
        description: p
            .description
            .as_deref()
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        author: String::new(),
        downloads: 0,
        categories: Vec::new(),
        title: p.name,
    }
}

pub async fn modpack_versions(launcher: &Launcher, project_id: &str) -> Result<Vec<PackVersion>> {
    let pack = get_pack(launcher, project_id).await?;
    Ok(pack
        .versions
        .into_iter()
        .map(|v| PackVersion {
            id: v.version.clone(),
            name: v.version.clone(),
            version_number: v.version,
            game_versions: vec![v.minecraft],
            loaders: Vec::new(),
            published: String::new(),
        })
        .collect())
}

impl Config {
    fn target(&self) -> Result<(Loader, Option<String>)> {
        if let Some(loader) = &self.loader {
            let kind = Loader::from_id(&loader.kind)
                .with_context(|| format!("Baleya cannot install the {} mod loader", loader.kind))?;
            let version = match kind {
                Loader::Fabric | Loader::Quilt => loader.metadata.loader.clone(),
                _ => loader.metadata.version.clone(),
            };
            // No version means "the latest" or "let the user pick": either way
            // Baleya's default choice is right.
            let version = version.filter(|v| !v.is_empty());
            return Ok((kind, version.map(|v| self.plain_forge_version(&v))));
        }
        // Older packs list Forge's jar among their mods.
        if let Some(forge) = self.mods.iter().find(|m| m.kind == "forge") {
            return Ok((
                Loader::Forge,
                Some(self.plain_forge_version(&forge.version)),
            ));
        }
        // The oldest list it as a jar mod, with the version in the file name.
        if let Some(forge) = self
            .mods
            .iter()
            .find(|m| m.kind == "jar" && m.server && m.name.contains("Forge"))
        {
            return Ok((Loader::Forge, four_part_version(&forge.file)));
        }
        Ok((Loader::Vanilla, None))
    }

    /// Whether a mod goes into the server jar itself. Before Forge had an
    /// installer, Forge was one such mod.
    fn is_jar_mod(&self, m: &Mod) -> bool {
        m.kind == "jar"
            || (m.kind == "forge" && crate::server::loader::forge_is_jar_mod(&self.minecraft))
    }

    /// Strips the Minecraft version some Forge versions carry on either side
    /// (`1.7.10-10.13.4.1614-1.7.10` becomes `10.13.4.1614`).
    fn plain_forge_version(&self, version: &str) -> String {
        let prefix = format!("{}-", self.minecraft);
        let suffix = format!("-{}", self.minecraft);
        let v = version.strip_prefix(&prefix).unwrap_or(version);
        v.strip_suffix(&suffix).unwrap_or(v).to_string()
    }

    /// The mods a server gets: the ones the server needs that the pack
    /// selects by default, the mods linked to them and the mods they depend on.
    fn server_mods(&self) -> Vec<&Mod> {
        let by_name = |name: &str| self.mods.iter().find(|m| m.name == name);
        let mut chosen: HashSet<&str> = self
            .mods
            .iter()
            .filter(|m| m.server && m.linked.as_deref().is_none_or(str::is_empty))
            .filter(|m| {
                let optional = m.optional || m.server_optional == Some(true);
                !optional || m.selected
            })
            .map(|m| m.name.as_str())
            .collect();
        loop {
            let before = chosen.len();
            for m in &self.mods {
                if !m.server {
                    continue;
                }
                if let Some(parent) = m.linked.as_deref()
                    && chosen.contains(parent)
                {
                    chosen.insert(&m.name);
                }
                if chosen.contains(m.name.as_str()) {
                    for dep in &m.depends {
                        if let Some(dep) = by_name(dep).filter(|d| d.server) {
                            chosen.insert(&dep.name);
                        }
                    }
                }
            }
            if chosen.len() == before {
                break;
            }
        }
        self.mods
            .iter()
            .filter(|m| chosen.contains(m.name.as_str()))
            .collect()
    }
}

/// The first `a.b.c.d` version in a file name, like `6.6.2.534` in
/// `Forge-6.6.2.534.zip`.
fn four_part_version(name: &str) -> Option<String> {
    name.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map(|part| part.trim_matches('.'))
        .find(|part| part.split('.').count() == 4 && part.split('.').all(|n| !n.is_empty()))
        .map(str::to_string)
}

/// Where a mod of this type goes in a server, or `None` if servers do not
/// use it. `extract` mods are handled apart.
fn folder(kind: &str, minecraft: &str) -> Option<String> {
    Some(match kind {
        "mods" | "millenaire" => "mods/".into(),
        "dependency" => format!("mods/{minecraft}/"),
        "ic2lib" => "mods/ic2/".into(),
        "denlib" => "mods/denlib/".into(),
        "coremods" => "coremods/".into(),
        "flan" => "Flan/".into(),
        "plugins" => "plugins/".into(),
        _ => return None,
    })
}

impl Mod {
    fn url(&self) -> String {
        if self.download == "server" {
            format!("{CDN}/{}", self.url.trim_start_matches('/'))
        } else {
            self.url.clone()
        }
    }

    fn hash(&self) -> Option<Hash> {
        self.md5.as_deref().and_then(Digest::parse).map(Hash::Md5)
    }

    /// For `extract` mods: where to unpack, and which folder of the zip.
    fn extract_paths(&self) -> (String, String) {
        let target = match self.extract_to.as_deref() {
            Some("mods") => "mods/",
            Some("coremods") => "coremods/",
            _ => "",
        };
        let folder = self
            .extract_folder
            .as_deref()
            .unwrap_or("")
            .replace("%s%", "/")
            .replace('\\', "/");
        let folder = folder.trim_matches('/');
        let folder = if folder.is_empty() {
            String::new()
        } else {
            format!("{folder}/")
        };
        (target.into(), folder)
    }
}

/// Splits the server's mods into files to download, zips to unpack and
/// files the user must download by hand.
struct ModPlan<'a> {
    files: Vec<PlanFile>,
    /// Paths of jar mods (Forge before 1.5.2 among them), in order.
    jar_mods: Vec<RelPath>,
    extracts: Vec<&'a Mod>,
    manual: Vec<ManualDownload>,
}

fn plan_mods(config: &Config) -> Result<ModPlan<'_>> {
    let mut plan = ModPlan {
        files: Vec::new(),
        jar_mods: Vec::new(),
        extracts: Vec::new(),
        manual: Vec::new(),
    };
    for m in config.server_mods() {
        let jar_mod = config.is_jar_mod(m);
        let folder = if jar_mod {
            Some("jarmods/".to_string())
        } else if m.kind == "extract" {
            None
        } else {
            match folder(&m.kind, &config.minecraft) {
                Some(folder) => Some(folder),
                None => {
                    tracing::info!("skipping {} ({} files are not for servers)", m.name, m.kind);
                    continue;
                }
            }
        };
        let path = format!("{}{}", folder.as_deref().unwrap_or(""), m.file);
        let path = RelPath::new(&path)
            .with_context(|| format!("the ATLauncher pack has an unsafe path: {path}"))?;
        if m.download == "browser" {
            plan.manual.push(ManualDownload {
                title: m.name.clone(),
                file_name: m.file.clone(),
                page_url: m
                    .website
                    .clone()
                    .filter(|_| m.url.is_empty())
                    .unwrap_or(m.url.clone()),
                path,
                // ATLauncher gives md5 only, which Modrinth cannot look up.
                sha1: None,
            });
        } else if folder.is_none() {
            plan.extracts.push(m);
        } else {
            if jar_mod {
                plan.jar_mods.push(path.clone());
            }
            plan.files.push(PlanFile {
                path,
                urls: vec![m.url()],
                hash: m.hash(),
                sha1: None,
                // ATLauncher packs mark what the server needs.
                server: ServerSide::Needed,
                meta: None,
            });
        }
    }
    Ok(plan)
}

pub async fn plan(
    launcher: &Launcher,
    project_id: &str,
    version: &str,
    reporter: &Reporter,
) -> Result<PackPlan> {
    let pack = get_pack(launcher, project_id).await?;
    progress::step(reporter, format!("Looking up {}", pack.name));
    let safe = safe_name(&pack.name);
    let base = format!("{CDN}/packs/{safe}/versions/{version}");
    let config: Config = launcher
        .http()
        .json(&format!("{base}/Configs.json"))
        .await
        .with_context(|| format!("could not load {} version {version}", pack.name))?;
    let (loader, loader_version) = config.target()?;
    let mods = plan_mods(&config)?;
    let cache = launcher
        .dirs()
        .cache()
        .join("atlauncher")
        .join(&safe)
        .join(safe_name(version));

    let mut overrides = Vec::new();
    if config.configs.is_some() && !config.no_configs {
        let dest = cache.join("Configs.zip");
        let hash = config
            .configs
            .as_ref()
            .and_then(|c| c.sha1.as_deref())
            .and_then(Digest::parse)
            .map(Hash::Sha1);
        let message = format!("Downloading {}'s configs", pack.name);
        launcher
            .http()
            .download(
                &format!("{base}/Configs.zip"),
                &dest,
                hash.as_ref(),
                &|d, t| progress::fraction(reporter, &message, d, t.unwrap_or(0)),
            )
            .await?;
        overrides.push(Overrides::new(dest, vec![String::new()]));
    }
    for m in &mods.extracts {
        progress::step(reporter, format!("Downloading {}", m.name));
        let dest = cache.join("extract").join(&m.file);
        launcher
            .http()
            .download(&m.url(), &dest, m.hash().as_ref(), &|_, _| {})
            .await
            .with_context(|| format!("could not download {}", m.name))?;
        let (target, folder) = m.extract_paths();
        let folder = {
            let dest = dest.clone();
            tokio::task::spawn_blocking(move || existing_folder(&dest, folder)).await??
        };
        overrides.push(Overrides {
            archive: dest,
            folders: vec![folder],
            target,
            skip_launch_files: false,
        });
    }

    Ok(PackPlan {
        name: pack.name.clone(),
        game_version: config.minecraft.clone(),
        loader,
        loader_version,
        files: mods.files,
        overrides,
        manual: mods.manual,
        link: ModpackLink {
            source: Source::AtLauncher,
            project_id: Some(pack.id.to_string()),
            version_id: Some(config.version.clone()),
            title: pack.name.clone(),
            version_number: config.version.clone(),
        },
        icon_url: Some(icon(&pack.name)),
        bundled_jar: None,
        jar_mods: mods.jar_mods,
    })
}

/// `folder` if the zip has it, else the whole zip. Some packs name a folder
/// in words ("copy this into .minecraft") rather than a real path.
fn existing_folder(archive: &Path, folder: String) -> Result<String> {
    if folder.is_empty() {
        return Ok(folder);
    }
    let zip = zip::ZipArchive::new(std::fs::File::open(archive)?)
        .with_context(|| format!("{} is not a valid zip", archive.display()))?;
    let found = zip
        .file_names()
        .any(|n| n.replace('\\', "/").starts_with(&folder));
    Ok(if found { folder } else { String::new() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(json: &str) -> Config {
        serde_json::from_str(json).unwrap()
    }

    fn m(name: &str, extra: &str) -> String {
        format!(
            r#"{{"name":"{name}","url":"packs/P/files/{name}.jar","file":"{name}.jar",
                "download":"server","type":"mods","md5":"AB"{extra}}}"#
        )
    }

    #[test]
    fn safe_names() {
        assert_eq!(safe_name("SkyFactory One"), "SkyFactoryOne");
        assert_eq!(
            safe_name("Magicality: The Next Dimension"),
            "MagicalityTheNextDimension"
        );
    }

    #[test]
    fn loaders() {
        let c = config(
            r#"{"version":"1","minecraft":"1.7.10","mods":[],
                "loader":{"type":"forge","metadata":{"version":"1.7.10-10.13.4.1614-1.7.10"}}}"#,
        );
        assert_eq!(
            c.target().unwrap(),
            (Loader::Forge, Some("10.13.4.1614".into()))
        );
        let c = config(
            r#"{"version":"1","minecraft":"1.20.1","mods":[],
                "loader":{"type":"fabric","metadata":{"loader":"0.16.7"}}}"#,
        );
        assert_eq!(c.target().unwrap(), (Loader::Fabric, Some("0.16.7".into())));
        let c = config(
            r#"{"version":"1","minecraft":"1.12.2","mods":[],
                "loader":{"type":"forge","metadata":{"latest":true}}}"#,
        );
        assert_eq!(c.target().unwrap(), (Loader::Forge, None));
        let c = config(&format!(
            r#"{{"version":"1","minecraft":"1.6.4","mods":[{}]}}"#,
            m("forge", r#","type":"forge","version":"1.6.4-9.11.1.953""#)
                .replace(r#""type":"mods","#, "")
        ));
        assert_eq!(
            c.target().unwrap(),
            (Loader::Forge, Some("9.11.1.953".into()))
        );
        let c = config(r#"{"version":"1","minecraft":"1.2.5","mods":[]}"#);
        assert_eq!(c.target().unwrap(), (Loader::Vanilla, None));
    }

    #[test]
    fn picks_server_mods() {
        let mods = [
            m("base", r#","depends":["lib"]"#),
            m("lib", r#","optional":true"#),
            m("client", r#","server":false"#),
            m("extra", r#","optional":true"#),
            m("picked", r#","optional":true,"selected":true"#),
            m("addon", r#","optional":true,"linked":"picked""#),
            m("orphan", r#","optional":true,"linked":"extra""#),
            m("srvopt", r#","serverOptional":true"#),
        ];
        let c = config(&format!(
            r#"{{"version":"1","minecraft":"1.7.10","mods":[{}]}}"#,
            mods.join(",")
        ));
        let mut names: Vec<&str> = c.server_mods().iter().map(|m| m.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["addon", "base", "lib", "picked"]);
    }

    #[test]
    fn plans_folders_and_downloads() {
        let mods = [
            m("a", ""),
            m("dep", r#","type":"dependency""#).replace(r#""type":"mods","#, ""),
            m("res", r#","type":"resourcepack""#).replace(r#""type":"mods","#, ""),
            m(
                "web",
                r#","download":"browser","url":"https://example.com/x""#,
            )
            .replace(r#""download":"server","#, "")
            .replace(r#""url":"packs/P/files/web.jar","#, ""),
            m(
                "zip",
                r#","type":"extract","extractTo":"root","extractFolder":"%s%""#,
            )
            .replace(r#""type":"mods","#, ""),
        ];
        let c = config(&format!(
            r#"{{"version":"1","minecraft":"1.7.10","mods":[{}]}}"#,
            mods.join(",")
        ));
        let plan = plan_mods(&c).unwrap();
        let paths: Vec<&str> = plan.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["mods/a.jar", "mods/1.7.10/dep.jar"]);
        assert_eq!(plan.files[0].urls, [format!("{CDN}/packs/P/files/a.jar")]);
        assert_eq!(plan.files[0].hash, Some(Hash::Md5(Digest::new("ab"))));
        assert_eq!(plan.manual.len(), 1);
        assert_eq!(plan.manual[0].page_url, "https://example.com/x");
        assert_eq!(plan.extracts.len(), 1);
        assert_eq!(
            plan.extracts[0].extract_paths(),
            (String::new(), String::new())
        );
    }
}
