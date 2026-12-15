//! The places Baleya finds mods and modpacks: Modrinth, CurseForge, FTB,
//! ATLauncher and Technic.
//!
//! Every source returns the same types, so the UI treats them alike. Each
//! source lives in its own module; the functions here pick the right one.

use crate::server::loader::Loader;
use crate::{
    Launcher, content::atlauncher, content::curseforge, content::ftb, content::modrinth,
    content::technic,
};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    #[default]
    Modrinth,
    CurseForge,
    Ftb,
    #[serde(rename = "atlauncher")]
    AtLauncher,
    Technic,
}

impl Source {
    pub const ALL: [Source; 5] = [
        Source::Modrinth,
        Source::CurseForge,
        Source::Ftb,
        Source::AtLauncher,
        Source::Technic,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Source::Modrinth => "Modrinth",
            Source::CurseForge => "CurseForge",
            Source::Ftb => "FTB",
            Source::AtLauncher => "ATLauncher",
            Source::Technic => "Technic",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Source::Modrinth => "modrinth",
            Source::CurseForge => "curseforge",
            Source::Ftb => "ftb",
            Source::AtLauncher => "atlauncher",
            Source::Technic => "technic",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id)
    }

    /// Modrinth and CurseForge host mods and modpacks; the others only
    /// modpacks.
    pub fn has(self, kind: ProjectKind) -> bool {
        kind == ProjectKind::Modpack || matches!(self, Source::Modrinth | Source::CurseForge)
    }

    /// The sources that host `kind`.
    pub fn hosting(kind: ProjectKind) -> Vec<Source> {
        Self::ALL.into_iter().filter(|s| s.has(kind)).collect()
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectKind {
    Mod,
    Modpack,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SortBy {
    #[default]
    Relevance,
    Downloads,
    Updated,
}

#[derive(Clone, Debug)]
pub struct SearchQuery {
    pub text: String,
    pub kind: ProjectKind,
    /// Only projects with a release for this Minecraft version.
    pub game_version: Option<String>,
    /// Only mods this loader can run.
    pub loader: Option<Loader>,
    pub sort: SortBy,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Clone, Debug)]
pub struct ProjectHit {
    pub source: Source,
    /// The source's own id. CurseForge and FTB ids are numbers, kept as text.
    pub project_id: String,
    pub slug: Option<String>,
    pub title: String,
    pub description: String,
    pub author: String,
    pub downloads: u64,
    pub icon_url: Option<String>,
    pub categories: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct SearchPage {
    pub hits: Vec<ProjectHit>,
    pub total: usize,
}

/// A modpack version, as shown in the "pick a version" list.
#[derive(Clone, Debug)]
pub struct PackVersion {
    pub id: String,
    pub name: String,
    pub version_number: String,
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,
    /// `YYYY-MM-DD`.
    pub published: String,
}

pub async fn search(
    launcher: &Launcher,
    source: Source,
    query: &SearchQuery,
) -> Result<SearchPage> {
    if !source.has(query.kind) {
        bail!("{source} does not host mods");
    }
    match source {
        Source::Modrinth => modrinth::search(launcher, query).await,
        Source::CurseForge => curseforge::search(launcher, query).await,
        Source::Ftb => ftb::search(launcher, query).await,
        Source::AtLauncher => atlauncher::search(launcher, query).await,
        Source::Technic => technic::search(launcher, query).await,
    }
}

/// A modpack's versions, newest first.
pub async fn modpack_versions(
    launcher: &Launcher,
    source: Source,
    project_id: &str,
) -> Result<Vec<PackVersion>> {
    match source {
        Source::Modrinth => modrinth::modpack_versions(launcher, project_id).await,
        Source::CurseForge => curseforge::modpack_versions(launcher, project_id).await,
        Source::Ftb => ftb::modpack_versions(launcher, project_id).await,
        Source::AtLauncher => atlauncher::modpack_versions(launcher, project_id).await,
        Source::Technic => technic::modpack_versions(launcher, project_id).await,
    }
}
