//! Minecraft versions and vanilla server jars, from Mojang's launcher metadata.

use crate::Launcher;
use crate::http::Hash;
use crate::progress::{self, Reporter};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::Path;

const MANIFEST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";

#[derive(Clone, Debug, Deserialize)]
pub struct Manifest {
    pub latest: Latest,
    pub versions: Vec<ManifestVersion>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Latest {
    pub release: String,
    pub snapshot: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ManifestVersion {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    pub sha1: String,
}

impl ManifestVersion {
    pub fn is_release(&self) -> bool {
        self.kind == "release"
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionDetail {
    pub id: String,
    pub java_version: Option<JavaVersion>,
    pub downloads: Downloads,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JavaVersion {
    pub major_version: u32,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Downloads {
    pub server: Option<Download>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Download {
    pub url: String,
    pub sha1: String,
    pub size: u64,
}

impl VersionDetail {
    /// The Java major version this Minecraft version needs. Very old versions
    /// do not say; they run on Java 8.
    pub fn java_major(&self) -> u32 {
        self.java_version.as_ref().map_or(8, |j| j.major_version)
    }
}

pub async fn manifest(launcher: &Launcher) -> Result<Manifest> {
    launcher.http().json(MANIFEST_URL).await
}

/// Minecraft release versions, newest first.
pub async fn release_versions(launcher: &Launcher) -> Result<Vec<String>> {
    let manifest = manifest(launcher).await?;
    Ok(manifest
        .versions
        .into_iter()
        .filter(|v| v.is_release())
        .map(|v| v.id)
        .collect())
}

/// A Minecraft version and whether it is a full release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameVersion {
    pub id: String,
    pub release: bool,
}

/// Every Minecraft version with a server, newest first: releases, and
/// snapshots, pre-releases and release candidates after 1.14 (when the
/// manifest's own "snapshot" type took them all).
pub async fn game_versions(launcher: &Launcher) -> Result<Vec<GameVersion>> {
    let manifest = manifest(launcher).await?;
    Ok(manifest
        .versions
        .into_iter()
        .filter(|v| v.is_release() || v.kind == "snapshot")
        .map(|v| GameVersion {
            release: v.is_release(),
            id: v.id,
        })
        .collect())
}

pub async fn version_detail(launcher: &Launcher, game_version: &str) -> Result<VersionDetail> {
    let manifest = manifest(launcher).await?;
    let entry = manifest
        .versions
        .iter()
        .find(|v| v.id == game_version)
        .with_context(|| format!("Minecraft {game_version} does not exist"))?;
    launcher.http().json(&entry.url).await
}

/// Downloads the vanilla server jar for `detail` to `dest`.
pub async fn download_server_jar(
    launcher: &Launcher,
    detail: &VersionDetail,
    dest: &Path,
    reporter: &Reporter,
) -> Result<()> {
    let server = detail
        .downloads
        .server
        .as_ref()
        .with_context(|| format!("Minecraft {} has no server download", detail.id))?;
    let message = format!("Downloading Minecraft {} server", detail.id);
    progress::step(reporter, &message);
    launcher
        .http()
        .download(
            &server.url,
            dest,
            Some(&Hash::Sha1(crate::ids::Digest::new(&server.sha1))),
            &|done, total| {
                progress::fraction(reporter, &message, done, total.unwrap_or(server.size));
            },
        )
        .await
}
