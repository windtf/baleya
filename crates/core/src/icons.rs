//! A disk cache for project icons, so the UI can draw them from local files
//! and they appear instantly on the next start.

use crate::Launcher;
use anyhow::Result;
use sha1::Digest;
use std::path::PathBuf;

/// Where the icon for `url` is (or will be) cached.
pub fn cache_path(launcher: &Launcher, url: &str) -> PathBuf {
    let key = hex::encode(sha1::Sha1::digest(url.as_bytes()));
    launcher.dirs().cache().join("icons").join(key)
}

/// Returns the cached icon for `url`, downloading it first if needed.
pub async fn fetch(launcher: &Launcher, url: &str) -> Result<PathBuf> {
    let path = cache_path(launcher, url);
    if !path.is_file() {
        launcher
            .http()
            .download(url, &path, None, &|_, _| {})
            .await?;
    }
    Ok(path)
}
