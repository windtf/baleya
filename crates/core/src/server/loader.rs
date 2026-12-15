//! Mod loaders: listing their versions and installing their server software.
//!
//! Every loader ends up producing the same thing: a [`LaunchTarget`] that says
//! which arguments start the server. How they get there differs:
//!
//! - **Vanilla**: download Mojang's `server.jar`.
//! - **Fabric**: download the vanilla jar plus Fabric's ready-made server
//!   launcher jar from its metadata API.
//! - **Quilt**: run Quilt's installer jar.
//! - **Forge / NeoForge**: run the installer jar with `--installServer`, then
//!   read the `run.sh` / `run.bat` it writes to learn the launch arguments.

use crate::Launcher;
use crate::http::Hash;
use crate::progress::{self, Reporter};
use crate::util::compare_versions;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Loader {
    Vanilla,
    Fabric,
    Quilt,
    Forge,
    NeoForge,
}

impl Loader {
    pub const ALL: [Loader; 5] = [
        Loader::Vanilla,
        Loader::Fabric,
        Loader::Quilt,
        Loader::Forge,
        Loader::NeoForge,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            Loader::Vanilla => "Vanilla",
            Loader::Fabric => "Fabric",
            Loader::Quilt => "Quilt",
            Loader::Forge => "Forge",
            Loader::NeoForge => "NeoForge",
        }
    }

    /// The loader's id on Modrinth (also used in `.mrpack` files).
    pub fn modrinth_id(self) -> &'static str {
        match self {
            Loader::Vanilla => "minecraft",
            Loader::Fabric => "fabric",
            Loader::Quilt => "quilt",
            Loader::Forge => "forge",
            Loader::NeoForge => "neoforge",
        }
    }

    pub fn from_id(id: &str) -> Option<Loader> {
        Some(match id.to_ascii_lowercase().as_str() {
            "vanilla" | "minecraft" => Loader::Vanilla,
            "fabric" | "fabric-loader" => Loader::Fabric,
            "quilt" | "quilt-loader" => Loader::Quilt,
            "forge" => Loader::Forge,
            "neoforge" | "neo-forge" => Loader::NeoForge,
            _ => return None,
        })
    }

    /// Modrinth loader ids whose mods this loader can run. Quilt runs most
    /// Fabric mods.
    pub fn compatible_mod_loaders(self) -> &'static [&'static str] {
        match self {
            Loader::Vanilla => &[],
            Loader::Fabric => &["fabric"],
            Loader::Quilt => &["quilt", "fabric"],
            Loader::Forge => &["forge"],
            Loader::NeoForge => &["neoforge"],
        }
    }

    pub fn supports_mods(self) -> bool {
        self != Loader::Vanilla
    }
}

impl std::fmt::Display for Loader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.display_name())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoaderVersion {
    pub id: String,
    /// False for betas and other builds the loader marks unstable.
    pub stable: bool,
    /// The build the loader recommends (Forge's "recommended" promotion).
    pub recommended: bool,
}

/// How to start an installed server: the Java arguments that follow the
/// memory flags, for example `-jar server.jar`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchTarget {
    pub args: Vec<String>,
    /// Forge and NeoForge use a different arguments file on Windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows_args: Option<Vec<String>>,
}

impl LaunchTarget {
    pub fn jar(path: &str) -> Self {
        Self {
            args: vec!["-jar".into(), path.into()],
            windows_args: None,
        }
    }

    pub fn for_this_platform(&self) -> &[String] {
        if cfg!(windows) {
            self.windows_args.as_deref().unwrap_or(&self.args)
        } else {
            &self.args
        }
    }
}

// ---------------------------------------------------------------------------
// Version lists
// ---------------------------------------------------------------------------

/// Versions of `loader` that support Minecraft `game_version`, newest first.
/// Empty when the loader does not support that Minecraft version.
pub async fn versions(
    launcher: &Launcher,
    loader: Loader,
    game_version: &str,
) -> Result<Vec<LoaderVersion>> {
    match loader {
        Loader::Vanilla => Ok(Vec::new()),
        Loader::Fabric => fabric_versions(launcher, game_version).await,
        Loader::Quilt => quilt_versions(launcher, game_version).await,
        Loader::Forge => forge_versions(launcher, game_version).await,
        Loader::NeoForge => neoforge_versions(launcher, game_version).await,
    }
}

/// The version to use when the user does not pick one: the recommended build,
/// else the newest stable build, else the newest build.
pub fn default_version(versions: &[LoaderVersion]) -> Option<&LoaderVersion> {
    versions
        .iter()
        .find(|v| v.recommended)
        .or_else(|| versions.iter().find(|v| v.stable))
        .or_else(|| versions.first())
}

#[derive(Deserialize)]
struct FabricLike {
    loader: FabricLoaderInfo,
}

#[derive(Deserialize)]
struct FabricLoaderInfo {
    version: String,
    #[serde(default)]
    stable: Option<bool>,
}

async fn fabric_versions(launcher: &Launcher, game_version: &str) -> Result<Vec<LoaderVersion>> {
    let url = format!("https://meta.fabricmc.net/v2/versions/loader/{game_version}");
    let list: Vec<FabricLike> = launcher.http().json(&url).await.unwrap_or_default();
    Ok(list
        .into_iter()
        .map(|v| LoaderVersion {
            stable: v.loader.stable.unwrap_or(true),
            id: v.loader.version,
            recommended: false,
        })
        .collect())
}

async fn quilt_versions(launcher: &Launcher, game_version: &str) -> Result<Vec<LoaderVersion>> {
    let url = format!("https://meta.quiltmc.org/v3/versions/loader/{game_version}");
    let list: Vec<FabricLike> = launcher.http().json(&url).await.unwrap_or_default();
    let mut versions: Vec<LoaderVersion> = list
        .into_iter()
        .map(|v| LoaderVersion {
            stable: !(v.loader.version.contains("beta") || v.loader.version.contains("pre")),
            id: v.loader.version,
            recommended: false,
        })
        .collect();
    versions.sort_by(|a, b| compare_versions(&b.id, &a.id));
    Ok(versions)
}

fn maven_versions(xml: &str) -> Vec<String> {
    xml.split("<version>")
        .skip(1)
        .filter_map(|part| part.split("</version>").next())
        .map(|v| v.trim().to_string())
        .collect()
}

#[derive(Deserialize)]
struct ForgePromotions {
    promos: std::collections::HashMap<String, String>,
}

async fn forge_versions(launcher: &Launcher, game_version: &str) -> Result<Vec<LoaderVersion>> {
    let xml = launcher
        .http()
        .text("https://maven.minecraftforge.net/net/minecraftforge/forge/maven-metadata.xml")
        .await?;
    let prefix = format!("{game_version}-");
    let mut ids: Vec<String> = maven_versions(&xml)
        .into_iter()
        .filter_map(|v| v.strip_prefix(&prefix).map(str::to_string))
        // Some old builds carry a branch suffix ("-1.7.10"); keep plain ones.
        .filter(|v| !v.contains('-'))
        .collect();
    ids.sort_by(|a, b| compare_versions(b, a));

    let promos: Option<ForgePromotions> = launcher
        .http()
        .json("https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json")
        .await
        .ok();
    let recommended = promos.and_then(|p| {
        p.promos
            .get(&format!("{game_version}-recommended"))
            .cloned()
    });

    Ok(ids
        .into_iter()
        .map(|id| LoaderVersion {
            recommended: Some(&id) == recommended.as_ref(),
            stable: true,
            id,
        })
        .collect())
}

/// NeoForge numbers its builds after the Minecraft version: Minecraft 1.21.1
/// becomes `21.1.x`, 1.21 becomes `21.0.x`, and from 2026 on Minecraft 26.4
/// becomes `26.4.0.x` and 26.1.2 becomes `26.1.2.x`.
pub fn neoforge_prefix(game_version: &str) -> String {
    if let Some(rest) = game_version.strip_prefix("1.") {
        let mut parts = rest.split('.');
        let major = parts.next().unwrap_or("0");
        let minor = parts.next().unwrap_or("0");
        format!("{major}.{minor}.")
    } else {
        let parts: Vec<&str> = game_version.split('.').collect();
        if parts.len() == 2 {
            format!("{game_version}.0.")
        } else {
            format!("{game_version}.")
        }
    }
}

async fn neoforge_versions(launcher: &Launcher, game_version: &str) -> Result<Vec<LoaderVersion>> {
    let xml = launcher
        .http()
        .text("https://maven.neoforged.net/releases/net/neoforged/neoforge/maven-metadata.xml")
        .await?;
    let prefix = neoforge_prefix(game_version);
    // Without this check "21.1." would also match a later "21.1.x" scheme for
    // a different Minecraft version; the build part must be a number.
    let mut ids: Vec<String> = maven_versions(&xml)
        .into_iter()
        .filter(|v| {
            v.strip_prefix(&prefix)
                .and_then(|rest| rest.split('-').next())
                .is_some_and(|build| !build.is_empty() && build.chars().all(|c| c.is_ascii_digit()))
        })
        .collect();
    ids.sort_by(|a, b| compare_versions(b, a));
    Ok(ids
        .into_iter()
        .map(|id| LoaderVersion {
            stable: !id.contains("beta"),
            recommended: false,
            id,
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Installing
// ---------------------------------------------------------------------------

/// What to install into a server folder.
pub struct InstallRequest<'a> {
    pub loader: Loader,
    pub game_version: &'a str,
    /// Required for every loader except Vanilla.
    pub loader_version: Option<&'a str>,
    pub java: &'a Path,
    pub server_dir: &'a Path,
}

pub async fn install(
    launcher: &Launcher,
    request: InstallRequest<'_>,
    reporter: &Reporter,
) -> Result<LaunchTarget> {
    std::fs::create_dir_all(request.server_dir)?;
    let loader_version = || {
        request
            .loader_version
            .with_context(|| format!("no {} version was chosen", request.loader))
    };
    match request.loader {
        Loader::Vanilla => install_vanilla(launcher, &request, reporter).await,
        Loader::Fabric => install_fabric(launcher, &request, loader_version()?, reporter).await,
        Loader::Quilt => install_quilt(launcher, &request, loader_version()?, reporter).await,
        Loader::Forge => {
            let version = loader_version()?;
            let full = format!("{}-{}", request.game_version, version);
            let url = format!(
                "https://maven.minecraftforge.net/net/minecraftforge/forge/{full}/forge-{full}-installer.jar"
            );
            install_forge_like(launcher, &request, &url, &format!("forge-{full}"), reporter).await
        }
        Loader::NeoForge => {
            let version = loader_version()?;
            let url = format!(
                "https://maven.neoforged.net/releases/net/neoforged/neoforge/{version}/neoforge-{version}-installer.jar"
            );
            install_forge_like(
                launcher,
                &request,
                &url,
                &format!("neoforge-{version}"),
                reporter,
            )
            .await
        }
    }
}

async fn install_vanilla(
    launcher: &Launcher,
    request: &InstallRequest<'_>,
    reporter: &Reporter,
) -> Result<LaunchTarget> {
    let detail = crate::server::mojang::version_detail(launcher, request.game_version).await?;
    crate::server::mojang::download_server_jar(
        launcher,
        &detail,
        &request.server_dir.join("server.jar"),
        reporter,
    )
    .await?;
    Ok(LaunchTarget::jar("server.jar"))
}

#[derive(Deserialize)]
struct FabricInstaller {
    version: String,
    stable: bool,
}

async fn install_fabric(
    launcher: &Launcher,
    request: &InstallRequest<'_>,
    loader_version: &str,
    reporter: &Reporter,
) -> Result<LaunchTarget> {
    // Fabric's launcher looks for the vanilla jar as `server.jar`. Fetching it
    // ourselves (with a hash check) avoids a download on first start.
    install_vanilla(launcher, request, reporter).await?;

    let installers: Vec<FabricInstaller> = launcher
        .http()
        .json("https://meta.fabricmc.net/v2/versions/installer")
        .await?;
    let installer = installers
        .iter()
        .find(|i| i.stable)
        .or(installers.first())
        .context("Fabric lists no installer versions")?;
    let url = format!(
        "https://meta.fabricmc.net/v2/versions/loader/{}/{}/{}/server/jar",
        request.game_version, loader_version, installer.version
    );
    let message = format!("Downloading Fabric {loader_version}");
    progress::step(reporter, &message);
    let jar = "fabric-server-launch.jar";
    launcher
        .http()
        .download(&url, &request.server_dir.join(jar), None, &|done, total| {
            progress::fraction(reporter, &message, done, total.unwrap_or(0));
        })
        .await?;
    Ok(LaunchTarget::jar(jar))
}

#[derive(Deserialize)]
struct QuiltInstaller {
    version: String,
    url: String,
    hashes: Option<QuiltHashes>,
}

#[derive(Deserialize)]
struct QuiltHashes {
    sha256: Option<String>,
}

async fn install_quilt(
    launcher: &Launcher,
    request: &InstallRequest<'_>,
    loader_version: &str,
    reporter: &Reporter,
) -> Result<LaunchTarget> {
    let installers: Vec<QuiltInstaller> = launcher
        .http()
        .json("https://meta.quiltmc.org/v3/versions/installer")
        .await?;
    let installer = installers
        .first()
        .context("Quilt lists no installer versions")?;
    let jar = launcher
        .dirs()
        .cache()
        .join(format!("quilt-installer-{}.jar", installer.version));
    let hash = installer
        .hashes
        .as_ref()
        .and_then(|h| h.sha256.as_deref())
        .and_then(crate::ids::Digest::parse)
        .map(Hash::Sha256);
    progress::step(reporter, "Downloading the Quilt installer");
    launcher
        .http()
        .download(&installer.url, &jar, hash.as_ref(), &|_, _| {})
        .await?;

    progress::step(reporter, format!("Installing Quilt {loader_version}"));
    let install_dir = format!("--install-dir={}", request.server_dir.display());
    run_installer(
        request.java,
        &[
            "-jar".as_ref(),
            jar.as_os_str(),
            "install".as_ref(),
            "server".as_ref(),
            request.game_version.as_ref(),
            loader_version.as_ref(),
            "--download-server".as_ref(),
            install_dir.as_ref(),
        ],
        request.server_dir,
        reporter,
    )
    .await?;
    let launch = "quilt-server-launch.jar";
    if !request.server_dir.join(launch).is_file() {
        bail!("the Quilt installer finished but did not create {launch}");
    }
    Ok(LaunchTarget::jar(launch))
}

async fn install_forge_like(
    launcher: &Launcher,
    request: &InstallRequest<'_>,
    installer_url: &str,
    name: &str,
    reporter: &Reporter,
) -> Result<LaunchTarget> {
    let jar = launcher
        .dirs()
        .cache()
        .join(format!("{name}-installer.jar"));
    let message = format!("Downloading the {} installer", request.loader);
    progress::step(reporter, &message);
    launcher
        .http()
        .download(installer_url, &jar, None, &|done, total| {
            progress::fraction(reporter, &message, done, total.unwrap_or(0));
        })
        .await?;

    // Installers for Minecraft 1.16 and older download the vanilla server
    // themselves from old Mojang URLs, unless `minecraft_server.<ver>.jar`
    // is already there. Fetch it from the current manifest so the installer
    // does not depend on those URLs.
    if compare_versions(request.game_version, "1.17") == std::cmp::Ordering::Less {
        let detail = crate::server::mojang::version_detail(launcher, request.game_version).await?;
        let vanilla = request
            .server_dir
            .join(format!("minecraft_server.{}.jar", request.game_version));
        crate::server::mojang::download_server_jar(launcher, &detail, &vanilla, reporter).await?;
        // Forge for 1.5.2 finds the vanilla server by its old plain name.
        if compare_versions(request.game_version, "1.6") == std::cmp::Ordering::Less {
            std::fs::copy(&vanilla, request.server_dir.join("minecraft_server.jar"))?;
        }
    }

    progress::step(reporter, format!("Installing {}", request.loader));
    run_installer(
        request.java,
        &[
            "-jar".as_ref(),
            jar.as_os_str(),
            "--installServer".as_ref(),
            request.server_dir.as_os_str(),
        ],
        request.server_dir,
        reporter,
    )
    .await?;
    // The installer leaves its own log behind; ours is kept instead.
    for leftover in std::fs::read_dir(request.server_dir)?.flatten() {
        let file_name = leftover.file_name().to_string_lossy().to_string();
        if file_name.ends_with("-installer.jar.log") {
            let _ = std::fs::remove_file(leftover.path());
        }
    }
    let launch = detect_forge_launch(request.server_dir)?;
    if let ["-jar", jar] = launch.args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        let jar = request.server_dir.join(jar);
        fetch_legacy_fml_libs(launcher, request.server_dir, &jar, request.game_version).await?;
    }
    Ok(launch)
}

/// The oldest Minecraft version Forge has an installer for. Before it, Forge
/// and other "jar mods" were copied into the server jar itself.
pub const FIRST_FORGE_INSTALLER: &str = "1.5.2";

/// True for Minecraft versions whose Forge is a jar mod, not an installer.
pub fn forge_is_jar_mod(game_version: &str) -> bool {
    compare_versions(game_version, FIRST_FORGE_INSTALLER) == std::cmp::Ordering::Less
}

/// Builds a server jar the old way: the vanilla server with each jar mod's
/// files laid on top, in order, so later mods replace earlier files. Of
/// `META-INF`, only the vanilla manifest (which names the class to start) is
/// kept: signatures would no longer match the changed classes. This is what Forge's own instructions said to do
/// before it had an installer.
pub(crate) fn merge_jar_mods(vanilla: &Path, mods: &[PathBuf], out: &Path) -> Result<()> {
    use std::collections::HashSet;
    let mut sources = vec![vanilla.to_path_buf()];
    sources.extend(mods.iter().cloned());
    let part = out.with_extension("jar.part");
    let mut writer = zip::ZipWriter::new(std::fs::File::create(&part)?);
    let mut written = HashSet::new();
    // The last source wins, so go backwards and skip names already written.
    for (index, source) in sources.iter().enumerate().rev() {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(source)?)
            .with_context(|| format!("{} is not a valid zip", source.display()))?;
        for i in 0..zip.len() {
            let entry = zip.by_index_raw(i)?;
            let name = entry.name().replace('\\', "/");
            let vanilla_manifest = index == 0 && name == "META-INF/MANIFEST.MF";
            if (name.starts_with("META-INF/") && !vanilla_manifest)
                || entry.is_dir()
                || !written.insert(name)
            {
                continue;
            }
            writer.raw_copy_file(entry)?;
        }
    }
    writer.finish()?;
    std::fs::rename(&part, out)?;
    Ok(())
}

/// Where Prism Launcher mirrors the files old Forge downloads at first start.
const LEGACY_FML_MIRROR: &str = "https://files.prismlauncher.org/fmllibs";

/// Forge for Minecraft 1.5.2 and older downloads helper libraries into `lib/`
/// the first time it starts, from a Forge address that no longer exists, and
/// stops if they are missing. Downloads them from Prism Launcher's mirror
/// first. The names are read from Forge's own jar, so each version gets the
/// files it asks for. Does nothing for jars that do not ask for any.
pub(crate) async fn fetch_legacy_fml_libs(
    launcher: &Launcher,
    server_dir: &Path,
    forge_jar: &Path,
    game_version: &str,
) -> Result<()> {
    let names = {
        let (jar, game_version) = (forge_jar.to_path_buf(), game_version.to_string());
        tokio::task::spawn_blocking(move || legacy_fml_lib_names(&jar, &game_version)).await??
    };
    for name in names {
        let dest = server_dir.join("lib").join(&name);
        if dest.exists() {
            continue;
        }
        let url = format!("{LEGACY_FML_MIRROR}/{name}");
        if let Err(error) = launcher
            .http()
            .download(&url, &dest, None, &|_, _| {})
            .await
        {
            tracing::warn!("could not download Forge library {name}: {error:#}");
        }
    }
    Ok(())
}

/// The files an old Forge jar downloads into `lib/`, read from the string
/// constants in its `cpw/mods/fml/relauncher` classes.
fn legacy_fml_lib_names(jar: &Path, game_version: &str) -> Result<Vec<String>> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(jar)?)?;
    let mut names = Vec::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        if !entry.name().starts_with("cpw/mods/fml/relauncher/")
            || !entry.name().ends_with(".class")
        {
            continue;
        }
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut bytes)?;
        for text in printable_runs(&bytes) {
            if text == "deobfuscation_data_" {
                names.push(format!("deobfuscation_data_{game_version}.zip"));
            } else if (text.ends_with(".jar") || text.ends_with(".zip"))
                && !text.starts_with('.')
                && text
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            {
                names.push(text);
            }
        }
    }
    names.sort();
    names.dedup();
    Ok(names)
}

/// Runs of printable ASCII, as the `strings` tool finds them.
fn printable_runs(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| !(0x20..0x7f).contains(b))
        .filter(|run| run.len() >= 4)
        .map(|run| String::from_utf8_lossy(run).into_owned())
        .collect()
}

/// Works out how to start a Forge or NeoForge server after its installer ran.
///
/// Modern installers (Minecraft 1.17 and later) write `run.sh` and `run.bat`
/// with a line like `java @user_jvm_args.txt @libraries/.../unix_args.txt "$@"`
/// (or `-jar forge-...-shim.jar` on some versions). We copy the arguments from
/// that line rather than guess paths. Older installers write a single
/// `forge-<version>.jar` (or, before 1.7, `minecraftforge-universal-...jar`)
/// to run with `-jar`.
pub fn detect_forge_launch(dir: &Path) -> Result<LaunchTarget> {
    let unix = std::fs::read_to_string(dir.join("run.sh"))
        .ok()
        .and_then(|s| args_from_script(&s));
    let windows = std::fs::read_to_string(dir.join("run.bat"))
        .ok()
        .and_then(|s| args_from_script(&s));
    match (unix, windows) {
        (Some(args), windows_args) => return Ok(LaunchTarget { args, windows_args }),
        (None, Some(args)) => {
            return Ok(LaunchTarget {
                args,
                windows_args: None,
            });
        }
        (None, None) => {}
    }
    let mut jars: Vec<String> = std::fs::read_dir(dir)?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| {
            n.ends_with(".jar")
                && (n.starts_with("forge-")
                    || n.starts_with("neoforge-")
                    // Installers for Minecraft 1.5.2 to 1.6.4.
                    || n.starts_with("minecraftforge-universal-"))
                && !n.contains("installer")
        })
        .collect();
    jars.sort();
    let jar = jars
        .first()
        .context("the installer finished but no server jar or run script was found")?;
    Ok(LaunchTarget::jar(jar))
}

fn args_from_script(script: &str) -> Option<Vec<String>> {
    // Newer installers write `exec java ...`, and Forge first runs a
    // `java -jar ...shim.jar --onlyCheckJava` version check: the real launch
    // is the last `java` line that is not that check.
    let line = script
        .lines()
        .rev()
        .map(|l| l.trim().trim_start_matches("exec ").trim_start())
        .find(|l| l.starts_with("java ") && !l.contains("--onlyCheckJava"))?;
    let args: Vec<String> = line
        .split_whitespace()
        .skip(1)
        .filter(|a| !a.starts_with("@user_jvm_args"))
        .filter(|a| !matches!(*a, "\"$@\"" | "$@" | "%*"))
        .map(|a| a.trim_matches('"').to_string())
        .collect();
    (!args.is_empty()).then_some(args)
}

/// Runs a Java installer to completion, forwarding its output as progress and
/// keeping a full log in `installer.log` in the server folder.
async fn run_installer(
    java: &Path,
    args: &[&std::ffi::OsStr],
    cwd: &Path,
    reporter: &Reporter,
) -> Result<()> {
    let log_path = cwd.join("installer.log");
    let mut command = tokio::process::Command::new(java);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    crate::server::runner::hide_console_window(&mut command);
    let mut child = command
        .spawn()
        .with_context(|| format!("could not start {}", java.display()))?;

    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    for stream in [
        Box::new(stdout) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        Box::new(stderr),
    ] {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = tx.send(line);
            }
        });
    }
    drop(tx);

    let mut log = String::new();
    while let Some(line) = rx.recv().await {
        let shown = line.trim();
        if !shown.is_empty() {
            progress::step(reporter, truncate(shown, 120));
        }
        log.push_str(&line);
        log.push('\n');
    }
    let status = child.wait().await?;
    let _ = std::fs::write(&log_path, &log);
    // Old Forge installers report failure in their output but exit with 0.
    let failed = !status.success() || log.contains("There was an error during installation");
    if failed {
        let tail: Vec<&str> = log.lines().rev().take(15).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        bail!(
            "the installer failed ({status}). Full log: {}\n{}",
            log_path.display(),
            tail.join("\n")
        );
    }
    Ok(())
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neoforge_prefixes() {
        assert_eq!(neoforge_prefix("1.21.1"), "21.1.");
        assert_eq!(neoforge_prefix("1.21"), "21.0.");
        assert_eq!(neoforge_prefix("1.20.4"), "20.4.");
        assert_eq!(neoforge_prefix("26.4"), "26.4.0.");
        assert_eq!(neoforge_prefix("26.1.2"), "26.1.2.");
    }

    #[test]
    fn reads_forge_run_scripts() {
        let sh = "#!/usr/bin/env sh\n# comment\njava @user_jvm_args.txt @libraries/net/neoforged/neoforge/21.1.1/unix_args.txt \"$@\"\n";
        assert_eq!(
            args_from_script(sh).unwrap(),
            vec!["@libraries/net/neoforged/neoforge/21.1.1/unix_args.txt"]
        );
        let bat = "REM comment\njava @user_jvm_args.txt @libraries/net/neoforged/neoforge/21.1.1/win_args.txt %*\npause\n";
        assert_eq!(
            args_from_script(bat).unwrap(),
            vec!["@libraries/net/neoforged/neoforge/21.1.1/win_args.txt"]
        );
        let exec = "#!/usr/bin/env sh\nexec java @user_jvm_args.txt @libraries/net/neoforged/neoforge/26.4.0.25-beta/unix_args.txt \"$@\"\n";
        assert_eq!(
            args_from_script(exec).unwrap(),
            vec!["@libraries/net/neoforged/neoforge/26.4.0.25-beta/unix_args.txt"]
        );
        let forge = "#!/usr/bin/env sh\njava -jar forge-1.21.1-52.1.20-shim.jar --onlyCheckJava || exit 1\njava @user_jvm_args.txt @libraries/net/minecraftforge/forge/1.21.1-52.1.20/unix_args.txt \"$@\"\n";
        assert_eq!(
            args_from_script(forge).unwrap(),
            vec!["@libraries/net/minecraftforge/forge/1.21.1-52.1.20/unix_args.txt"]
        );
        let shim = "java @user_jvm_args.txt -jar forge-1.20.4-49.0.1-shim.jar \"$@\"";
        assert_eq!(
            args_from_script(shim).unwrap(),
            vec!["-jar", "forge-1.20.4-49.0.1-shim.jar"]
        );
    }

    #[test]
    fn default_prefers_recommended_then_stable() {
        let v = |id: &str, stable, recommended| LoaderVersion {
            id: id.into(),
            stable,
            recommended,
        };
        let list = vec![
            v("3", false, false),
            v("2", true, false),
            v("1", true, true),
        ];
        assert_eq!(default_version(&list).unwrap().id, "1");
        let list = vec![v("3", false, false), v("2", true, false)];
        assert_eq!(default_version(&list).unwrap().id, "2");
    }
}
