//! Technic modpacks.
//!
//! Technic's own launcher builds a client from a pack's zip or from a Solder
//! server, neither of which says which files a server needs. Many packs also
//! publish a ready-made server download, and Baleya builds servers from that:
//! it copies the pack's mods and configs, but installs and starts the loader
//! itself. Packs without a server download cannot be installed yet.
//!
//! Technic's API serves only a pack's latest server download, so each pack
//! offers one version. Its search returns at most a page of names, and it
//! has no list of popular packs; with no search text, a fixed list of
//! well-known packs is shown instead.

use crate::Launcher;
use crate::instance::ModpackLink;
use crate::loader::Loader;
use crate::modpack::{Overrides, PackPlan};
use crate::progress::{self, Reporter};
use crate::source::{PackVersion, ProjectHit, SearchPage, SearchQuery, SortBy, Source};
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde::Deserialize;
use std::io::{Cursor, Read};
use std::path::Path;
use tokio::sync::OnceCell;

const API: &str = "https://api.technicpack.net";
/// Used if Technic's launcher version cannot be fetched. The API refuses
/// requests that do not name a recent launcher build.
const FALLBACK_BUILD: u32 = 1183;

/// Shown when the search box is empty.
const WELL_KNOWN: [&str; 12] = [
    "tekkitmain",
    "tekkit-2",
    "tekkit-legends",
    "tekkit-smp",
    "hexxit",
    "attack-of-the-bteam",
    "blightfall",
    "voltz",
    "tekkitlite",
    "bigdig",
    "tekxit-3-official-1122",
    "tc-redux",
];

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pack {
    /// The slug, which the API uses as the id.
    pub name: String,
    pub display_name: String,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub minecraft: Option<String>,
    #[serde(default)]
    pub installs: u64,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub icon: Option<Image>,
    #[serde(default)]
    pub server_pack_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Image {
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Deserialize)]
struct SearchResults {
    #[serde(default)]
    modpacks: Vec<SearchResult>,
}

#[derive(Deserialize)]
struct SearchResult {
    slug: String,
}

#[derive(Deserialize)]
struct LauncherVersion {
    build: u32,
}

impl Pack {
    fn server_download(&self) -> Option<&str> {
        self.server_pack_url
            .as_deref()
            .filter(|u| !u.trim().is_empty())
    }

    fn version(&self) -> String {
        self.version.clone().unwrap_or_else(|| "latest".into())
    }
}

async fn build(launcher: &Launcher) -> u32 {
    static BUILD: OnceCell<u32> = OnceCell::const_new();
    *BUILD
        .get_or_init(|| async {
            match launcher
                .http()
                .json::<LauncherVersion>(&format!("{API}/launcher/version/stable4"))
                .await
            {
                Ok(v) => v.build,
                Err(error) => {
                    tracing::warn!("could not read Technic's launcher version: {error:#}");
                    FALLBACK_BUILD
                }
            }
        })
        .await
}

pub async fn get_pack(launcher: &Launcher, slug: &str) -> Result<Pack> {
    let build = build(launcher).await;
    let slug = url_escape(slug);
    launcher
        .http()
        .json(&format!("{API}/modpack/{slug}?build={build}"))
        .await
        .with_context(|| format!("could not load Technic pack {slug}"))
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

pub async fn search(launcher: &Launcher, query: &SearchQuery) -> Result<SearchPage> {
    let text = query.text.trim();
    let slugs: Vec<String> = if text.is_empty() {
        WELL_KNOWN.iter().map(|s| s.to_string()).collect()
    } else {
        let build = build(launcher).await;
        let results: SearchResults = launcher
            .http()
            .json(&format!(
                "{API}/search?q={}&build={build}",
                url_escape(text)
            ))
            .await
            .context("could not search Technic")?;
        results.modpacks.into_iter().map(|r| r.slug).collect()
    };
    let total = slugs.len();
    let page: Vec<String> = slugs
        .into_iter()
        .skip(query.offset)
        .take(query.limit)
        .collect();
    let results: Vec<Result<Pack>> = futures_util::stream::iter(page)
        .map(|slug| {
            let launcher = launcher.clone();
            async move { get_pack(&launcher, &slug).await }
        })
        .buffered(8)
        .collect()
        .await;
    let mut packs: Vec<Pack> = results
        .into_iter()
        .filter_map(|r| r.map_err(|e| tracing::warn!("{e:#}")).ok())
        .filter(|p| {
            query
                .game_version
                .as_ref()
                .is_none_or(|v| p.minecraft.as_ref() == Some(v))
        })
        .collect();
    if text.is_empty() || query.sort == SortBy::Downloads {
        packs.sort_by_key(|p| std::cmp::Reverse(p.installs));
    }
    Ok(SearchPage {
        total,
        hits: packs.into_iter().map(hit).collect(),
    })
}

fn hit(p: Pack) -> ProjectHit {
    let mut categories = Vec::new();
    if let Some(mc) = &p.minecraft {
        categories.push(mc.clone());
    }
    if p.server_download().is_none() {
        categories.push("No server download".into());
    }
    ProjectHit {
        source: Source::Technic,
        project_id: p.name.clone(),
        slug: Some(p.name.clone()),
        icon_url: p.icon.as_ref().and_then(|i| i.url.clone()),
        description: p.description.clone().unwrap_or_default(),
        author: p.user.clone().unwrap_or_default(),
        downloads: p.installs,
        categories,
        title: p.display_name,
    }
}

fn no_server_download(pack: &Pack) -> anyhow::Error {
    anyhow::anyhow!(
        "{} has no server download on Technic, and Baleya builds Technic servers from \
         that download.",
        pack.display_name
    )
}

pub async fn modpack_versions(launcher: &Launcher, slug: &str) -> Result<Vec<PackVersion>> {
    let pack = get_pack(launcher, slug).await?;
    if pack.server_download().is_none() {
        return Err(no_server_download(&pack));
    }
    let version = pack.version();
    Ok(vec![PackVersion {
        id: version.clone(),
        name: version.clone(),
        version_number: version,
        game_versions: pack.minecraft.into_iter().collect(),
        loaders: Vec::new(),
        published: String::new(),
    }])
}

pub async fn plan(
    launcher: &Launcher,
    slug: &str,
    _version: &str,
    reporter: &Reporter,
) -> Result<PackPlan> {
    let pack = get_pack(launcher, slug).await?;
    let url = pack
        .server_download()
        .ok_or_else(|| no_server_download(&pack))?;
    let game_version = pack
        .minecraft
        .clone()
        .context("the Technic pack does not say which Minecraft version it needs")?;
    let file_name: String = url
        .rsplit('/')
        .next()
        .unwrap_or("server.zip")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    let dest = launcher
        .dirs()
        .cache()
        .join("technic")
        .join(&pack.name)
        .join(file_name);
    // Technic gives no hash. A finished download is only renamed into place
    // once complete, so a file that exists is whole.
    if !dest.exists() {
        let message = format!("Downloading {}'s server files", pack.display_name);
        launcher
            .http()
            .download(url, &dest, None, &|d, t| {
                progress::fraction(reporter, &message, d, t.unwrap_or(0))
            })
            .await?;
    }
    progress::step(reporter, "Reading the server files");
    let (prefix, loader, loader_version) = {
        let (dest, game_version) = (dest.clone(), game_version.clone());
        tokio::task::spawn_blocking(move || inspect(&dest, &game_version)).await??
    };
    let version = pack.version();
    Ok(PackPlan {
        name: pack.display_name.clone(),
        game_version,
        loader,
        loader_version,
        files: Vec::new(),
        overrides: vec![Overrides {
            archive: dest,
            folders: vec![prefix],
            target: String::new(),
            skip_launch_files: true,
        }],
        manual: Vec::new(),
        link: ModpackLink {
            source: Source::Technic,
            project_id: Some(pack.name.clone()),
            version_id: Some(version.clone()),
            title: pack.display_name.clone(),
            version_number: version,
        },
        icon_url: pack.icon.and_then(|i| i.url),
    })
}

/// Finds the folder in a server download that holds the server, and the
/// loader it runs.
fn inspect(archive: &Path, game_version: &str) -> Result<(String, Loader, Option<String>)> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(archive)?)
        .context("the Technic server download is not a valid zip")?;
    let names: Vec<String> = zip.file_names().map(|n| n.replace('\\', "/")).collect();
    let prefix = common_folder(&names);
    let relative: Vec<&str> = names
        .iter()
        .filter_map(|n| n.strip_prefix(prefix.as_str()))
        .collect();
    if let Some((loader, version)) = loader_from_names(&relative, game_version) {
        return Ok((prefix, loader, version));
    }
    // Older packs ship Forge's jar under the pack's own name.
    for name in relative.iter().filter(|n| is_top_level_jar(n)) {
        let mut jar = Vec::new();
        zip.by_name(&format!("{prefix}{name}"))?
            .read_to_end(&mut jar)?;
        if let Some(version) = forge_version_in_jar(jar) {
            return Ok((prefix, Loader::Forge, Some(version)));
        }
    }
    if relative
        .iter()
        .any(|n| n.starts_with("mods/") && n.ends_with(".jar"))
    {
        bail!("Baleya could not tell which mod loader this Technic pack runs");
    }
    Ok((prefix, Loader::Vanilla, None))
}

/// The one folder every entry is in, like `Server/`, or empty.
fn common_folder(names: &[String]) -> String {
    let mut tops = names
        .iter()
        .filter(|n| !n.starts_with("__MACOSX/") && !n.is_empty())
        .map(|n| n.split_once('/').map(|(top, _)| top));
    let Some(Some(first)) = tops.next() else {
        return String::new();
    };
    if tops.all(|t| t == Some(first)) {
        format!("{first}/")
    } else {
        String::new()
    }
}

fn is_top_level_jar(name: &str) -> bool {
    !name.contains('/')
        && name.to_ascii_lowercase().ends_with(".jar")
        && !name.starts_with("minecraft_server")
}

/// The loader named by the libraries a server download carries, or by the
/// name of Forge's jar.
fn loader_from_names(names: &[&str], game_version: &str) -> Option<(Loader, Option<String>)> {
    let folder_after = |prefix: &str| {
        names.iter().find_map(|n| {
            let rest = n.strip_prefix(prefix)?;
            let (version, _) = rest.split_once('/')?;
            (!version.is_empty()).then(|| version.to_string())
        })
    };
    let plain = |v: &str| {
        let v = v.strip_prefix(&format!("{game_version}-")).unwrap_or(v);
        v.strip_suffix(&format!("-{game_version}"))
            .unwrap_or(v)
            .to_string()
    };
    if let Some(v) = folder_after("libraries/net/neoforged/neoforge/") {
        return Some((Loader::NeoForge, Some(v)));
    }
    if let Some(v) = folder_after("libraries/net/minecraftforge/forge/") {
        return Some((Loader::Forge, Some(plain(&v))));
    }
    if let Some(v) = folder_after("libraries/net/fabricmc/fabric-loader/") {
        return Some((Loader::Fabric, Some(v)));
    }
    if let Some(v) = folder_after("libraries/org/quiltmc/quilt-loader/") {
        return Some((Loader::Quilt, Some(v)));
    }
    let forge_jar = names.iter().find_map(|n| {
        if n.contains('/') {
            return None;
        }
        let rest = n.strip_prefix(&format!("forge-{game_version}-"))?;
        let rest = rest.strip_suffix(".jar")?;
        let rest = ["-universal", "-server", "-shim"]
            .iter()
            .find_map(|s| rest.strip_suffix(s))
            .unwrap_or(rest);
        Some(plain(rest))
    });
    if let Some(v) = forge_jar {
        return Some((Loader::Forge, Some(v)));
    }
    if names.contains(&"fabric-server-launch.jar") {
        return Some((Loader::Fabric, None));
    }
    None
}

/// Forge's version, read from `forgeversion.properties` inside its jar.
fn forge_version_in_jar(jar: Vec<u8>) -> Option<String> {
    let mut zip = zip::ZipArchive::new(Cursor::new(jar)).ok()?;
    let mut text = String::new();
    zip.by_name("forgeversion.properties")
        .ok()?
        .read_to_string(&mut text)
        .ok()?;
    let get = |key: &str| {
        text.lines().find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == key).then(|| v.trim().to_string())
        })
    };
    Some(format!(
        "{}.{}.{}.{}",
        get("forge.major.number")?,
        get("forge.minor.number")?,
        get("forge.revision.number")?,
        get("forge.build.number")?
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_loader() {
        let forge = [
            "mods/a.jar",
            "libraries/net/minecraftforge/forge/1.12.2-14.23.5.2860/forge-1.12.2-14.23.5.2860.jar",
        ];
        assert_eq!(
            loader_from_names(&forge, "1.12.2"),
            Some((Loader::Forge, Some("14.23.5.2860".into())))
        );
        let old = [
            "forge-1.7.10-10.13.4.1614-1.7.10-universal.jar",
            "mods/a.jar",
        ];
        assert_eq!(
            loader_from_names(&old, "1.7.10"),
            Some((Loader::Forge, Some("10.13.4.1614".into())))
        );
        let neo = ["libraries/net/neoforged/neoforge/21.1.83/x.jar"];
        assert_eq!(
            loader_from_names(&neo, "1.21.1"),
            Some((Loader::NeoForge, Some("21.1.83".into())))
        );
        let fabric = ["libraries/net/fabricmc/fabric-loader/0.16.7/x.jar"];
        assert_eq!(
            loader_from_names(&fabric, "1.20.1"),
            Some((Loader::Fabric, Some("0.16.7".into())))
        );
        assert_eq!(
            loader_from_names(&["Tekkit.jar", "mods/a.jar"], "1.6.4"),
            None
        );
    }

    #[test]
    fn finds_the_common_folder() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(common_folder(&names(&["mods/a.jar", "config/b"])), "");
        assert_eq!(
            common_folder(&names(&["Srv/", "Srv/mods/a.jar", "__MACOSX/x"])),
            "Srv/"
        );
        assert_eq!(common_folder(&names(&["start.sh", "Srv/mods/a.jar"])), "");
    }

    #[test]
    fn reads_forge_jar_version() {
        let mut jar = zip::ZipWriter::new(Cursor::new(Vec::new()));
        jar.start_file(
            "forgeversion.properties",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        std::io::Write::write_all(
            &mut jar,
            b"forge.major.number=9\nforge.minor.number=11\nforge.revision.number=1\nforge.build.number=965\n",
        )
        .unwrap();
        let bytes = jar.finish().unwrap().into_inner();
        assert_eq!(forge_version_in_jar(bytes), Some("9.11.1.965".into()));
    }
}
