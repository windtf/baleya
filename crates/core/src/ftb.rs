//! FTB (Feed The Beast) modpacks.
//!
//! FTB's API needs no key. A pack version lists every file with its folder,
//! download link, sha1 and whether it is client-only, so a version maps
//! straight onto a [`PackPlan`]. There are no override archives.
//!
//! The list endpoints return pack ids only, without paging, so search pages
//! are cut from the full id list and each pack's details are fetched.

use crate::Launcher;
use crate::http::Hash;
use crate::instance::{ManualDownload, ModpackLink};
use crate::loader::Loader;
use crate::modpack::{PackPlan, PlanFile, ServerSide};
use crate::progress::{self, Reporter};
use crate::source::{PackVersion, ProjectHit, SearchPage, SearchQuery, SortBy, Source};
use crate::util::safe_join;
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde::Deserialize;
use std::path::Path;

const API: &str = "https://api.feed-the-beast.com/v1/modpacks/public/modpack";
/// More than FTB has public packs, so one list holds them all.
const LIST_LIMIT: usize = 200;

#[derive(Deserialize)]
struct IdList {
    #[serde(default)]
    packs: Vec<u64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Pack {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub synopsis: String,
    #[serde(default)]
    pub installs: u64,
    #[serde(default)]
    pub updated: u64,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub art: Vec<Art>,
    #[serde(default)]
    pub authors: Vec<Named>,
    #[serde(default)]
    pub tags: Vec<Named>,
    #[serde(default)]
    pub versions: Vec<VersionSummary>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Art {
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Named {
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct VersionSummary {
    pub id: u64,
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub updated: u64,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub targets: Vec<Target>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Target {
    pub name: String,
    pub version: String,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Version {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub targets: Vec<Target>,
    #[serde(default)]
    pub files: Vec<File>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct File {
    /// The folder, like `./mods`.
    pub path: String,
    pub name: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub mirrors: Vec<String>,
    #[serde(default)]
    pub sha1: String,
    #[serde(default)]
    pub clientonly: bool,
    #[serde(default)]
    pub serveronly: bool,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub curseforge: Option<CurseForgeRef>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CurseForgeRef {
    #[serde(deserialize_with = "number_or_text")]
    pub project: u64,
    #[serde(deserialize_with = "number_or_text")]
    pub file: u64,
}

/// FTB sends some ids as numbers and some as text.
fn number_or_text<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Id {
        Number(u64),
        Text(String),
    }
    match Id::deserialize(d)? {
        Id::Number(n) => Ok(n),
        Id::Text(t) => t.trim().parse().map_err(serde::de::Error::custom),
    }
}

impl Pack {
    fn icon(&self) -> Option<String> {
        self.art
            .iter()
            .find(|a| a.kind == "square")
            .or_else(|| self.art.iter().find(|a| a.kind == "logo"))
            .map(|a| a.url.clone())
    }
}

/// The game version and the loader with its version, from a version's targets.
fn target(targets: &[Target]) -> Result<(String, Loader, Option<String>)> {
    let game = targets
        .iter()
        .find(|t| t.kind == "game")
        .context("the FTB pack does not say which Minecraft version it needs")?
        .version
        .clone();
    match targets.iter().find(|t| t.kind == "modloader") {
        None => Ok((game, Loader::Vanilla, None)),
        Some(t) => {
            let loader = Loader::from_id(&t.name)
                .with_context(|| format!("Baleya cannot install the {} mod loader", t.name))?;
            Ok((game, loader, Some(t.version.clone())))
        }
    }
}

impl File {
    /// The file's path in the server, like `mods/x.jar`.
    fn relative_path(&self) -> String {
        let folder = self.path.trim_start_matches("./").trim_matches('/');
        if folder.is_empty() || folder == "." {
            self.name.clone()
        } else {
            format!("{folder}/{}", self.name)
        }
    }

    /// FTB marks every client-only file, so its word is final. A second
    /// opinion from Modrinth would be wrong here: a pack's world generation
    /// can use a mod that Modrinth calls client-only (StoneBlock 4 uses
    /// Particular's fireflies), and the server then fails to load the world.
    fn server_side(&self) -> ServerSide {
        if self.clientonly {
            ServerSide::Unsupported
        } else {
            ServerSide::Needed
        }
    }
}

async fn ids(launcher: &Launcher, query: &SearchQuery) -> Result<Vec<u64>> {
    let url = if !query.text.trim().is_empty() {
        let term: String = url_escape(query.text.trim());
        format!("{API}/search/{LIST_LIMIT}?term={term}")
    } else if query.sort == SortBy::Updated {
        format!("{API}/all")
    } else {
        format!("{API}/popular/installs/FTB/{LIST_LIMIT}")
    };
    Ok(launcher.http().json::<IdList>(&url).await?.packs)
}

fn url_escape(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub async fn get_pack(launcher: &Launcher, id: &str) -> Result<Pack> {
    launcher
        .http()
        .json(&format!("{API}/{id}"))
        .await
        .with_context(|| format!("could not load FTB pack {id}"))
}

async fn get_packs(launcher: &Launcher, ids: &[u64]) -> Vec<Pack> {
    let results: Vec<Result<Pack>> = futures_util::stream::iter(ids.to_vec())
        .map(|id| {
            let launcher = launcher.clone();
            async move { get_pack(&launcher, &id.to_string()).await }
        })
        .buffered(8)
        .collect()
        .await;
    results
        .into_iter()
        .filter_map(|r| r.map_err(|e| tracing::warn!("{e:#}")).ok())
        .filter(|p| !p.private)
        .collect()
}

pub async fn search(launcher: &Launcher, query: &SearchQuery) -> Result<SearchPage> {
    let ids = ids(launcher, query).await?;
    let total = ids.len();
    let packs = if query.sort != SortBy::Updated {
        // The list is already in the right order: fetch only this page.
        let page: Vec<u64> = ids
            .into_iter()
            .skip(query.offset)
            .take(query.limit)
            .collect();
        let mut packs = get_packs(launcher, &page).await;
        if query.sort == SortBy::Downloads {
            packs.sort_by_key(|p| std::cmp::Reverse(p.installs));
        }
        packs
    } else {
        // No list is ordered by update time: fetch them all and sort.
        let mut packs = get_packs(launcher, &ids).await;
        packs.sort_by_key(|p| std::cmp::Reverse(p.updated));
        packs
            .into_iter()
            .skip(query.offset)
            .take(query.limit)
            .collect()
    };
    let packs = packs.into_iter().filter(|p| {
        query.game_version.as_ref().is_none_or(|v| {
            p.versions.iter().any(|ver| {
                ver.targets
                    .iter()
                    .any(|t| t.kind == "game" && &t.version == v)
            })
        })
    });
    Ok(SearchPage {
        total,
        hits: packs.map(hit).collect(),
    })
}

fn hit(p: Pack) -> ProjectHit {
    ProjectHit {
        source: Source::Ftb,
        project_id: p.id.to_string(),
        icon_url: p.icon(),
        slug: p.slug.clone(),
        description: p.synopsis.clone(),
        author: p
            .authors
            .first()
            .map(|a| a.name.clone())
            .unwrap_or_default(),
        downloads: p.installs,
        categories: p
            .tags
            .iter()
            .map(|t| t.name.clone())
            .filter(|t| !t.starts_with(|c: char| c.is_ascii_digit()))
            .take(4)
            .collect(),
        title: p.name,
    }
}

fn date(unix: u64) -> String {
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let days = (unix / 86_400) as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

pub async fn modpack_versions(launcher: &Launcher, project_id: &str) -> Result<Vec<PackVersion>> {
    let pack = get_pack(launcher, project_id).await?;
    let mut versions: Vec<VersionSummary> =
        pack.versions.into_iter().filter(|v| !v.private).collect();
    versions.sort_by_key(|v| std::cmp::Reverse(v.updated));
    Ok(versions
        .into_iter()
        .map(|v| {
            let game_versions = v
                .targets
                .iter()
                .filter(|t| t.kind == "game")
                .map(|t| t.version.clone())
                .collect();
            let loaders = v
                .targets
                .iter()
                .filter(|t| t.kind == "modloader")
                .map(|t| t.name.clone())
                .collect();
            let name = if v.kind.is_empty() || v.kind == "release" {
                v.name.clone()
            } else {
                format!("{} ({})", v.name, v.kind)
            };
            PackVersion {
                id: v.id.to_string(),
                version_number: v.name,
                name,
                game_versions,
                loaders,
                published: date(v.updated),
            }
        })
        .collect())
}

pub async fn plan(
    launcher: &Launcher,
    project_id: &str,
    version_id: &str,
    reporter: &Reporter,
) -> Result<PackPlan> {
    let pack = get_pack(launcher, project_id).await?;
    progress::step(reporter, format!("Looking up {}", pack.name));
    let version: Version = launcher
        .http()
        .json(&format!("{API}/{project_id}/{version_id}"))
        .await
        .with_context(|| format!("could not load {} version {version_id}", pack.name))?;
    let (game_version, loader, loader_version) = target(&version.targets)?;
    let (files, manual) = plan_files(&version.files)?;
    Ok(PackPlan {
        name: pack.name.clone(),
        game_version,
        loader,
        loader_version,
        files,
        overrides: Vec::new(),
        manual,
        link: ModpackLink {
            source: Source::Ftb,
            project_id: Some(pack.id.to_string()),
            version_id: Some(version.id.to_string()),
            title: pack.name.clone(),
            version_number: version.name,
        },
        icon_url: pack.icon(),
        bundled_jar: None,
        jar_mods: Vec::new(),
    })
}

fn plan_files(files: &[File]) -> Result<(Vec<PlanFile>, Vec<ManualDownload>)> {
    let mut planned = Vec::new();
    let mut manual = Vec::new();
    for file in files {
        let server = file.server_side();
        if server == ServerSide::Unsupported {
            continue;
        }
        let path = file.relative_path();
        if safe_join(Path::new("/"), &path).is_none() {
            bail!("the FTB pack has an unsafe path: {path}");
        }
        let urls: Vec<String> = std::iter::once(file.url.clone())
            .chain(file.mirrors.iter().cloned())
            .filter(|u| !u.is_empty())
            .collect();
        if urls.is_empty() {
            let page_url = file.curseforge.as_ref().map_or_else(
                || "https://www.feed-the-beast.com/modpacks".to_string(),
                |cf| {
                    format!(
                        "https://www.curseforge.com/projects/{}/files/{}",
                        cf.project, cf.file
                    )
                },
            );
            manual.push(ManualDownload {
                title: file.name.clone(),
                file_name: file.name.clone(),
                page_url,
                path,
                sha1: (!file.sha1.is_empty()).then(|| file.sha1.to_lowercase()),
            });
            continue;
        }
        let sha1 = (!file.sha1.is_empty()).then(|| file.sha1.to_lowercase());
        planned.push(PlanFile {
            path,
            urls,
            hash: sha1.clone().map(Hash::Sha1),
            sha1,
            server,
            meta: None,
        });
    }
    Ok((planned, manual))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, name: &str, kind: &str, clientonly: bool, url: &str) -> File {
        File {
            path: path.into(),
            name: name.into(),
            url: url.into(),
            mirrors: vec![],
            sha1: "ABC".into(),
            clientonly,
            serveronly: false,
            kind: kind.into(),
            curseforge: None,
        }
    }

    #[test]
    fn paths() {
        assert_eq!(
            file("./mods", "a.jar", "mod", false, "").relative_path(),
            "mods/a.jar"
        );
        assert_eq!(
            file("./", "a.txt", "config", false, "").relative_path(),
            "a.txt"
        );
        assert_eq!(
            file("./config/x/", "y.toml", "config", false, "").relative_path(),
            "config/x/y.toml"
        );
    }

    #[test]
    fn plans_files() {
        let files = vec![
            file(
                "./mods",
                "a.jar",
                "mod",
                false,
                "https://files.feed-the-beast.com/a",
            ),
            file("./mods", "client.jar", "mod", true, "https://x/c"),
            file("./config", "c.toml", "config", false, "https://x/t"),
            file("./mods", "gone.jar", "mod", false, ""),
        ];
        let (planned, manual) = plan_files(&files).unwrap();
        let paths: Vec<&str> = planned.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["mods/a.jar", "config/c.toml"]);
        assert_eq!(planned[0].server, ServerSide::Needed);
        assert_eq!(planned[1].server, ServerSide::Needed);
        assert_eq!(planned[0].sha1.as_deref(), Some("abc"));
        assert_eq!(manual.len(), 1);
        assert!(plan_files(&[file("./../x", "a", "mod", false, "u")]).is_err());
    }

    #[test]
    fn targets() {
        let t = |name: &str, version: &str, kind: &str| Target {
            name: name.into(),
            version: version.into(),
            kind: kind.into(),
        };
        let (game, loader, version) = target(&[
            t("minecraft", "1.21.1", "game"),
            t("neoforge", "21.1.268", "modloader"),
            t("java", "21", "runtime"),
        ])
        .unwrap();
        assert_eq!(
            (game.as_str(), loader, version.as_deref()),
            ("1.21.1", Loader::NeoForge, Some("21.1.268"))
        );
    }

    #[test]
    fn curseforge_ids_as_numbers_or_text() {
        let r: CurseForgeRef = serde_json::from_str(r#"{"project":"609977","file":5}"#).unwrap();
        assert_eq!((r.project, r.file), (609977, 5));
    }

    #[test]
    fn dates() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_796_372_402), "2026-12-04");
    }
}
