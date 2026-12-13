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
use crate::util::compare_versions;
use anyhow::{Context, Result};
use futures_util::StreamExt;
use serde::Deserialize;
use std::cmp::Ordering;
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
    // Technic's Minecraft version is often stale, so it is not shown.
    let mut categories = Vec::new();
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
        // Often stale; the server files tell the real one at install.
        game_versions: Vec::new(),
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
    // Technic's own Minecraft version is often stale (it says 1.4.7 for
    // packs long since moved to 1.6.4), so the server files decide; this is
    // only the fallback.
    let listed_version = pack.minecraft.clone().unwrap_or_default();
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
    let found = {
        let dest = dest.clone();
        tokio::task::spawn_blocking(move || inspect(&dest, &listed_version)).await??
    };
    let version = pack.version();
    Ok(PackPlan {
        name: pack.display_name.clone(),
        game_version: found.game_version,
        loader: found.loader,
        loader_version: found.loader_version,
        files: Vec::new(),
        overrides: vec![Overrides {
            archive: dest,
            folders: vec![found.prefix],
            target: String::new(),
            // A pack that brings its own server keeps all of it.
            skip_launch_files: found.bundled_jar.is_none(),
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
        bundled_jar: found.bundled_jar,
    })
}

/// What a server download holds.
#[derive(Debug, PartialEq)]
struct Inspection {
    /// The folder in the zip that holds the server, or empty.
    prefix: String,
    game_version: String,
    loader: Loader,
    loader_version: Option<String>,
    /// Set when Baleya cannot install the loader itself (Forge has no
    /// installer before Minecraft 1.5.2): the pack's own jar to start.
    bundled_jar: Option<String>,
}

/// The oldest Minecraft version Forge has an installer for.
const FIRST_FORGE_INSTALLER: &str = "1.5.2";

/// Reads a server download: its folder, Minecraft version and loader.
fn inspect(archive: &Path, listed_version: &str) -> Result<Inspection> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(archive)?)
        .context("the Technic server download is not a valid zip")?;
    let names: Vec<String> = zip.file_names().map(|n| n.replace('\\', "/")).collect();
    let prefix = common_folder(&names);
    let relative: Vec<String> = names
        .iter()
        .filter_map(|n| n.strip_prefix(prefix.as_str()))
        .map(str::to_string)
        .collect();
    let relative: Vec<&str> = relative.iter().map(String::as_str).collect();

    // Older packs ship Forge's jar under the pack's own name.
    let mut forge_jar = None;
    for name in relative.iter().filter(|n| is_top_level_jar(n)) {
        let mut bytes = Vec::new();
        zip.by_name(&format!("{prefix}{name}"))?
            .read_to_end(&mut bytes)?;
        if let Some(found) = forge_version_in_jar(bytes) {
            forge_jar = Some(found);
            break;
        }
    }
    let game_version = game_version_from_names(&relative)
        .or_else(|| forge_jar.as_ref().and_then(|f| f.game_version.clone()))
        .filter(|v| !v.is_empty())
        .or_else(|| (!listed_version.is_empty()).then(|| listed_version.to_string()))
        .context("Baleya could not tell which Minecraft version this Technic pack runs")?;

    let mut texts = Vec::new();
    for name in relative.iter().filter(|n| is_start_script(n)) {
        let mut text = String::new();
        if zip
            .by_name(&format!("{prefix}{name}"))?
            .read_to_string(&mut text)
            .is_ok()
        {
            texts.push(text);
        }
    }
    let bundled = || start_jar(&relative, &texts);

    let detected = loader_from_names(&relative, &game_version)
        .or_else(|| forge_jar.map(|f| (Loader::Forge, Some(f.version))));
    let has_mods = relative
        .iter()
        .any(|n| n.starts_with("mods/") || n.starts_with("coremods/"));
    let too_old = compare_versions(&game_version, FIRST_FORGE_INSTALLER) == Ordering::Less;
    let (loader, loader_version, bundled_jar) = match detected {
        Some((loader, version)) if !(too_old && loader == Loader::Forge) => (loader, version, None),
        detected if has_mods => {
            // Baleya cannot install this loader, so the pack's own server
            // jar starts the server.
            let jar = bundled().with_context(|| {
                format!(
                    "this Technic pack needs a Forge for Minecraft {game_version}, which Baleya \
                     cannot install, and has no server jar of its own to start"
                )
            })?;
            let (loader, version) = detected.unwrap_or((Loader::Forge, None));
            (loader, version, Some(jar))
        }
        _ => (Loader::Vanilla, None, None),
    };
    Ok(Inspection {
        prefix,
        game_version,
        loader,
        loader_version,
        bundled_jar,
    })
}

/// The Minecraft version named by the vanilla server jar or its library
/// folder.
fn game_version_from_names(names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|n| {
            n.strip_prefix("minecraft_server.")?
                .strip_suffix(".jar")
                .filter(|v| !v.contains('/'))
                .map(str::to_string)
        })
        .or_else(|| {
            names.iter().find_map(|n| {
                let rest = n.strip_prefix("libraries/net/minecraft/server/")?;
                let (version, _) = rest.split_once('/')?;
                (!version.is_empty()).then(|| version.to_string())
            })
        })
}

fn is_start_script(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !name.contains('/')
        && [".sh", ".bat", ".cmd", ".command"]
            .iter()
            .any(|ext| lower.ends_with(ext))
}

/// The jar a pack's start scripts run with `-jar`, or else its only jar
/// besides the vanilla server.
fn start_jar(names: &[&str], scripts: &[String]) -> Option<String> {
    let from_script = scripts.iter().find_map(|script| {
        let words: Vec<&str> = script.split_whitespace().collect();
        words.windows(2).find_map(|pair| {
            let jar = pair[1].trim_matches(|c| c == '"' || c == '\'');
            (pair[0] == "-jar" && names.contains(&jar)).then(|| jar.to_string())
        })
    });
    from_script.or_else(|| {
        let jars: Vec<&&str> = names.iter().filter(|n| is_top_level_jar(n)).collect();
        (jars.len() == 1).then(|| jars[0].to_string())
    })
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

struct ForgeJar {
    version: String,
    game_version: Option<String>,
}

/// Forge's version, from `forgeversion.properties` inside its jar, and the
/// Minecraft version, from `fmlversion.properties` next to it.
fn forge_version_in_jar(jar: Vec<u8>) -> Option<ForgeJar> {
    let mut zip = zip::ZipArchive::new(Cursor::new(jar)).ok()?;
    let mut read = |name: &str| {
        let mut text = String::new();
        zip.by_name(name).ok()?.read_to_string(&mut text).ok()?;
        Some(text)
    };
    let forge = read("forgeversion.properties")?;
    let fml = read("fmlversion.properties").unwrap_or_default();
    let get = |text: &str, key: &str| {
        text.lines().find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == key).then(|| v.trim().to_string())
        })
    };
    Some(ForgeJar {
        version: format!(
            "{}.{}.{}.{}",
            get(&forge, "forge.major.number")?,
            get(&forge, "forge.minor.number")?,
            get(&forge, "forge.revision.number")?,
            get(&forge, "forge.build.number")?
        ),
        game_version: get(&fml, "fmlbuild.mcversion"),
    })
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
    fn finds_the_game_version_and_start_jar() {
        assert_eq!(
            game_version_from_names(&["minecraft_server.1.6.4.jar", "Tekkit.jar"]),
            Some("1.6.4".into())
        );
        assert_eq!(
            game_version_from_names(&["libraries/net/minecraft/server/1.7.10/x.jar"]),
            Some("1.7.10".into())
        );
        assert_eq!(game_version_from_names(&["minecraft_server.jar"]), None);
        let names = ["minecraft_server.jar", "Voltz.jar", "launch.sh"];
        let script = "#!/bin/sh\njava -Xmx3G -jar \"Voltz.jar\" nogui\n".to_string();
        assert_eq!(start_jar(&names, &[script]), Some("Voltz.jar".into()));
        assert_eq!(start_jar(&names, &[]), Some("Voltz.jar".into()));
        assert_eq!(start_jar(&["a.jar", "b.jar"], &[]), None);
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
        let found = forge_version_in_jar(bytes).unwrap();
        assert_eq!(found.version, "9.11.1.965");
        assert_eq!(found.game_version, None);
    }
}
