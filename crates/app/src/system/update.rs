//! Automatic updates.
//!
//! At launch Baleya asks GitHub whether a newer release exists. Each release
//! carries `latest.json`, which names the installer for each platform and its
//! signature. Baleya checks the signature against the public key built into
//! it, so only a release signed with Baleya's private key can install.
//!
//! Only installed copies update themselves: the Windows installer's copy, the
//! macOS app bundle and the Linux AppImage. A copy run from a build folder,
//! or installed from the `.deb`, is left alone.

use anyhow::{Context as _, Result};
use cargo_packager_updater::{Config, Update, UpdaterBuilder, semver::Version};
use std::path::PathBuf;
use std::time::Duration;

/// Where each release's `latest.json` lives. GitHub redirects `latest` to the
/// newest release that is not a draft or a prerelease.
const ENDPOINT: &str = "https://github.com/windtf/baleya/releases/latest/download/latest.json";

/// The public half of the key that signs releases.
const PUBLIC_KEY: &str = include_str!("../../assets/update-key.pub");

/// The running copy, if it is one that can update itself. Found once: after
/// an update replaces the file, the system reports the old, deleted one.
fn installed_copy() -> Option<PathBuf> {
    static COPY: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    COPY.get_or_init(find_installed_copy).clone()
}

fn find_installed_copy() -> Option<PathBuf> {
    // For testing: any build updates from this endpoint.
    if std::env::var_os("BALEYA_UPDATE_ENDPOINT").is_some() {
        return std::env::current_exe().ok();
    }
    if cfg!(debug_assertions) {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    if cfg!(target_os = "windows") {
        // The installer leaves its uninstaller next to the app.
        exe.with_file_name("uninstall.exe").exists().then_some(exe)
    } else if cfg!(target_os = "macos") {
        exe.to_string_lossy()
            .contains(".app/Contents/MacOS/")
            .then_some(exe)
    } else {
        std::env::var_os("APPIMAGE").map(PathBuf::from)
    }
}

/// Asks for a newer release. Blocks; call it off the main thread. `None`
/// when there is none, or when this copy cannot update itself.
pub fn check() -> Result<Option<Update>> {
    let Some(exe) = installed_copy() else {
        return Ok(None);
    };
    let endpoint = std::env::var("BALEYA_UPDATE_ENDPOINT").unwrap_or_else(|_| ENDPOINT.into());
    check_at(&endpoint, exe, env!("CARGO_PKG_VERSION"))
}

/// Asks `endpoint` for a release newer than `current`, to replace `exe`.
fn check_at(endpoint: &str, exe: PathBuf, current: &str) -> Result<Option<Update>> {
    let config = Config {
        endpoints: vec![endpoint.parse()?],
        pubkey: PUBLIC_KEY.trim().into(),
        windows: None,
    };
    let update = UpdaterBuilder::new(Version::parse(current)?, config)
        .executable_path(exe)
        .timeout(Duration::from_secs(30))
        .build()?
        .check()
        .context("could not check for updates")?;
    Ok(update)
}

/// Downloads the update and checks its signature. Blocks. `progress` gets
/// the share done, from 0 to 1, when the size is known.
pub fn download(update: &Update, progress: impl Fn(f32)) -> Result<Vec<u8>> {
    let done = std::cell::Cell::new(0usize);
    let bytes = update
        .download_extended(
            |chunk, total| {
                done.set(done.get() + chunk);
                if let Some(total) = total.filter(|t| *t > 0) {
                    progress(done.get() as f32 / total as f32);
                }
            },
            || {},
        )
        .context("could not download the update")?;
    Ok(bytes)
}

/// Installs a downloaded update and starts the new version. On Windows the
/// installer does both and this process exits at once. Elsewhere the caller
/// quits Baleya once this returns.
pub fn install_and_relaunch(update: &Update, bytes: Vec<u8>) -> Result<()> {
    update
        .install(bytes)
        .context("could not install the update")?;
    // The new version is in place either way; the user can open it.
    if let Err(error) = relaunch() {
        tracing::warn!("could not start the new version: {error:#}");
    }
    Ok(())
}

/// Starts the freshly installed copy.
fn relaunch() -> Result<()> {
    let exe = installed_copy().context("could not find Baleya's executable")?;
    #[cfg(target_os = "macos")]
    {
        // Open the bundle, not the binary, so macOS treats it as an app.
        let bundle = exe
            .ancestors()
            .find(|p| p.extension().is_some_and(|e| e == "app"))
            .context("could not find Baleya.app")?;
        std::process::Command::new("open")
            .arg("-n")
            .arg(bundle)
            .spawn()?;
    }
    #[cfg(not(target_os = "macos"))]
    std::process::Command::new(exe).spawn()?;
    Ok(())
}

// The tests install over a stand-in AppImage, so they run on Linux only.

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// Installs a real signed release over a stand-in AppImage. Needs a
    /// folder with `latest.json` served at BALEYA_TEST_ENDPOINT, naming a
    /// file signed with Baleya's key; see docs/DEVELOPING.md, "Updates".
    #[test]
    #[ignore]
    fn installs_a_signed_release() {
        let endpoint = std::env::var("BALEYA_TEST_ENDPOINT").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("Baleya.AppImage");
        std::fs::write(&exe, b"old").unwrap();
        let found = check_at(&endpoint, exe.clone(), "0.1.0")
            .unwrap()
            .expect("an update");
        let bytes = download(&found, |_| {}).unwrap();
        found.install(bytes.clone()).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), bytes);
        // The same release is not newer than itself.
        assert!(check_at(&endpoint, exe, &found.version).unwrap().is_none());
    }

    /// A file whose signature does not match is refused.
    #[test]
    #[ignore]
    fn refuses_a_bad_signature() {
        let endpoint = std::env::var("BALEYA_TEST_BAD_ENDPOINT").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("Baleya.AppImage");
        let found = check_at(&endpoint, exe, "0.1.0")
            .unwrap()
            .expect("an update");
        assert!(download(&found, |_| {}).is_err());
    }
}
