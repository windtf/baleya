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
use std::sync::Arc;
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

/// A newer release on offer.
///
/// It wraps the updater library's `Update`, whose `install` takes any bytes
/// at all. The wrapper keeps that out of reach: the only way to install is
/// [`Release::download`], which gives back a [`Verified`] download only when
/// the signature checks out.
pub struct Release(Update);

impl Release {
    pub fn version(&self) -> &str {
        &self.0.version
    }

    /// Downloads the release and checks its signature against Baleya's
    /// public key. Blocks. `progress` gets the share done, from 0 to 1, when
    /// the size is known.
    pub fn download(self: &Arc<Self>, progress: impl Fn(f32)) -> Result<Verified> {
        let done = std::cell::Cell::new(0usize);
        let bytes = self
            .0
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
        // The library checks too, but install must not depend on that: a
        // `Verified` exists only after this check.
        Verified::check(self.clone(), bytes, &self.0.signature, PUBLIC_KEY)
    }
}

/// A downloaded release whose signature checked out. Only
/// [`Verified::check`] makes one, so nothing unchecked can be installed.
pub struct Verified {
    release: Arc<Release>,
    bytes: Vec<u8>,
}

impl Verified {
    /// Checks `bytes` against the release's `signature` and `public_key`
    /// (both base64 minisign files, as in `latest.json`).
    fn check(
        release: Arc<Release>,
        bytes: Vec<u8>,
        signature: &str,
        public_key: &str,
    ) -> Result<Verified> {
        check_signature(&bytes, signature, public_key)?;
        Ok(Verified { release, bytes })
    }

    pub fn release(&self) -> &Arc<Release> {
        &self.release
    }

    /// Installs the update and starts the new version. On Windows the
    /// installer does both and this process exits at once. Elsewhere the
    /// caller quits Baleya once this returns.
    pub fn install_and_relaunch(&self) -> Result<()> {
        self.release
            .0
            .install(self.bytes.clone())
            .context("could not install the update")?;
        // The new version is in place either way; the user can open it.
        if let Err(error) = relaunch() {
            tracing::warn!("could not start the new version: {error:#}");
        }
        Ok(())
    }
}

/// Fails unless `signature` signs `bytes` with `public_key`.
fn check_signature(bytes: &[u8], signature: &str, public_key: &str) -> Result<()> {
    use base64::Engine as _;
    let text = |b64: &str| -> Result<String> {
        let raw = base64::engine::general_purpose::STANDARD.decode(b64.trim())?;
        Ok(String::from_utf8(raw)?)
    };
    let key = minisign_verify::PublicKey::decode(&text(public_key)?)
        .map_err(|e| anyhow::anyhow!("the update key is damaged: {e}"))?;
    let signature = minisign_verify::Signature::decode(&text(signature)?)
        .map_err(|e| anyhow::anyhow!("the update's signature is damaged: {e}"))?;
    key.verify(bytes, &signature, false)
        .map_err(|e| anyhow::anyhow!("the update is not signed by Baleya ({e})"))
}

/// Asks for a newer release. Blocks; call it off the main thread. `None`
/// when there is none, or when this copy cannot update itself.
pub fn check() -> Result<Option<Release>> {
    let Some(exe) = installed_copy() else {
        return Ok(None);
    };
    let endpoint = std::env::var("BALEYA_UPDATE_ENDPOINT").unwrap_or_else(|_| ENDPOINT.into());
    check_at(&endpoint, exe, env!("CARGO_PKG_VERSION"))
}

/// Asks `endpoint` for a release newer than `current`, to replace `exe`.
fn check_at(endpoint: &str, exe: PathBuf, current: &str) -> Result<Option<Release>> {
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
    Ok(update.map(Release))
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

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    /// A throwaway key pair, and a function that signs with it, in the
    /// base64 form `latest.json` uses.
    fn throwaway_key() -> (String, impl Fn(&[u8]) -> String) {
        let b64 = |text: String| base64::engine::general_purpose::STANDARD.encode(text);
        let pair = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        let public = b64(pair.pk.to_box().unwrap().into_string());
        let sign = move |bytes: &[u8]| {
            let signed = minisign::sign(None, &pair.sk, bytes, None, None).unwrap();
            b64(signed.into_string())
        };
        (public, sign)
    }

    #[test]
    fn only_a_correctly_signed_download_is_verified() {
        let (key, sign) = throwaway_key();
        let (other_key, _) = throwaway_key();
        let update = b"the new Baleya";
        let signature = sign(update);

        assert!(check_signature(update, &signature, &key).is_ok());
        // Changed on the way.
        assert!(check_signature(b"the new Baleyb", &signature, &key).is_err());
        // Signed, but by someone else.
        assert!(check_signature(update, &signature, &other_key).is_err());
        // A signature for some other file.
        assert!(check_signature(update, &sign(b"something else"), &key).is_err());
        // Garbage.
        assert!(check_signature(update, "not base64!", &key).is_err());
    }

    #[test]
    fn the_built_in_key_reads() {
        let (_, sign) = throwaway_key();
        // Fails as a signature mismatch, not as a damaged key.
        let error = check_signature(b"x", &sign(b"x"), PUBLIC_KEY).unwrap_err();
        assert!(
            error.to_string().contains("not signed by Baleya"),
            "{error}"
        );
    }
}

// The tests install over a stand-in AppImage, so they run on Linux only.

#[cfg(all(test, target_os = "linux"))]
mod live_tests {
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
        let found = Arc::new(
            check_at(&endpoint, exe.clone(), "0.1.0")
                .unwrap()
                .expect("an update"),
        );
        let verified = found.download(|_| {}).unwrap();
        verified
            .release()
            .0
            .install(verified.bytes.clone())
            .unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), verified.bytes);
        // The same release is not newer than itself.
        assert!(check_at(&endpoint, exe, found.version()).unwrap().is_none());
    }
}
