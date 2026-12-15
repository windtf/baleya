//! Managed Java runtimes from Eclipse Temurin (the Adoptium API).
//!
//! Each Minecraft version needs a particular Java major version. Rather than
//! depend on whatever the user has installed, Baleya downloads its own copy per
//! major version into `<root>/java/<major>/` and reuses it.

use crate::Launcher;
use crate::http::Hash;
use crate::progress::{self, Reporter};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::{Path, PathBuf};

const MARKER: &str = "baleya-java.json";

#[derive(Deserialize, serde::Serialize)]
struct Marker {
    /// Path to the `java` executable, relative to the runtime folder.
    executable: String,
    release: String,
}

#[derive(Deserialize)]
struct Asset {
    binary: Binary,
    release_name: String,
}

#[derive(Deserialize)]
struct Binary {
    package: Package,
}

#[derive(Deserialize)]
struct Package {
    link: String,
    name: String,
    checksum: Option<String>,
    size: u64,
}

fn adoptium_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "mac",
        "windows" => "windows",
        _ => "linux",
    }
}

fn adoptium_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "aarch64",
        "x86" => "x32",
        _ => "x64",
    }
}

fn java_exe_name() -> &'static str {
    if cfg!(windows) { "java.exe" } else { "java" }
}

/// Returns the path of a managed `java` executable if one is installed.
pub fn installed(launcher: &Launcher, major: u32) -> Option<PathBuf> {
    let dir = launcher.dirs().java().join(major.to_string());
    let marker: Marker = serde_json::from_slice(&std::fs::read(dir.join(MARKER)).ok()?).ok()?;
    let exe = dir.join(marker.executable);
    exe.is_file().then_some(exe)
}

/// Returns a `java` executable for `major`, downloading it first if needed.
pub async fn ensure(launcher: &Launcher, major: u32, reporter: &Reporter) -> Result<PathBuf> {
    if let Some(exe) = installed(launcher, major) {
        return Ok(exe);
    }
    progress::step(reporter, format!("Finding Java {major}"));
    let asset = find_asset(launcher, major).await?;
    let package = &asset.binary.package;

    let archive = launcher.dirs().cache().join(&package.name);
    let message = format!("Downloading Java {major}");
    let hash = package
        .checksum
        .as_deref()
        .and_then(crate::ids::Digest::parse)
        .map(Hash::Sha256);
    launcher
        .http()
        .download(&package.link, &archive, hash.as_ref(), &|done, total| {
            progress::fraction(reporter, &message, done, total.unwrap_or(package.size));
        })
        .await?;

    progress::step(reporter, format!("Unpacking Java {major}"));
    let final_dir = launcher.dirs().java().join(major.to_string());
    let staging = launcher.dirs().java().join(format!("{major}.partial"));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;
    let archive_clone = archive.clone();
    let staging_clone = staging.clone();
    tokio::task::spawn_blocking(move || extract(&archive_clone, &staging_clone)).await??;

    let exe = find_java(&staging).context("the Java download did not contain a java executable")?;
    let relative = exe
        .strip_prefix(&staging)?
        .to_string_lossy()
        .replace('\\', "/");
    let marker = Marker {
        executable: relative,
        release: asset.release_name.clone(),
    };
    std::fs::write(staging.join(MARKER), serde_json::to_vec_pretty(&marker)?)?;

    let _ = std::fs::remove_dir_all(&final_dir);
    std::fs::rename(&staging, &final_dir)?;
    let _ = std::fs::remove_file(&archive);
    installed(launcher, major).context("Java was unpacked but cannot be found")
}

async fn find_asset(launcher: &Launcher, major: u32) -> Result<Asset> {
    let os = adoptium_os();
    let arch = adoptium_arch();
    // Prefer a JRE (smaller). Some old versions only ship a JDK, and Java 8 has
    // no Apple Silicon build, so fall back to Intel builds (run by Rosetta).
    let mut attempts = vec![(arch, "jre"), (arch, "jdk")];
    if os == "mac" && arch == "aarch64" {
        attempts.push(("x64", "jre"));
        attempts.push(("x64", "jdk"));
    }
    for (arch, image) in attempts {
        let url = format!(
            "https://api.adoptium.net/v3/assets/latest/{major}/hotspot?architecture={arch}&image_type={image}&os={os}&vendor=eclipse"
        );
        let assets: Vec<Asset> = launcher.http().json(&url).await.unwrap_or_default();
        if let Some(asset) = assets.into_iter().next() {
            return Ok(asset);
        }
    }
    bail!("no Java {major} build is available for {os} {arch}")
}

fn extract(archive: &Path, into: &Path) -> Result<()> {
    let name = archive.to_string_lossy();
    let file = std::fs::File::open(archive)?;
    if name.ends_with(".zip") {
        let mut zip = zip::ZipArchive::new(file)?;
        zip.extract(into)?;
    } else {
        let gz = flate2::read::GzDecoder::new(file);
        let mut tar = tar::Archive::new(gz);
        tar.set_preserve_permissions(true);
        tar.unpack(into)?;
    }
    Ok(())
}

/// Finds `bin/java` inside an unpacked runtime. On macOS the runtime is a
/// bundle, so the executable is under `Contents/Home/bin`.
fn find_java(dir: &Path) -> Option<PathBuf> {
    let exe = java_exe_name();
    let mut stack = vec![(dir.to_path_buf(), 0)];
    while let Some((path, depth)) = stack.pop() {
        let candidate = path.join("bin").join(exe);
        if candidate.is_file() {
            return Some(candidate);
        }
        if depth < 4
            && let Ok(entries) = std::fs::read_dir(&path)
        {
            for entry in entries.flatten() {
                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    stack.push((entry.path(), depth + 1));
                }
            }
        }
    }
    None
}
