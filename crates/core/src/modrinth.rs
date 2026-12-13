//! Searching Modrinth for server mods and modpacks.
//!
//! A thin layer over the `ferinth` client that returns Baleya's own types, so
//! the UI does not depend on the client library.

use crate::Launcher;
use crate::loader::Loader;
use anyhow::{Context, Result};
use ferinth::structures::search::{Facet, Sort};
use ferinth::structures::version::{Version, VersionType};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectKind {
    Mod,
    Modpack,
}

impl ProjectKind {
    fn facet(self) -> &'static str {
        match self {
            ProjectKind::Mod => "mod",
            ProjectKind::Modpack => "modpack",
        }
    }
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
    pub project_id: String,
    pub slug: Option<String>,
    pub title: String,
    pub description: String,
    pub author: String,
    pub downloads: usize,
    pub icon_url: Option<String>,
    pub categories: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct SearchPage {
    pub hits: Vec<ProjectHit>,
    pub total: usize,
}

fn facet(kind: &str, op: &str, value: &str) -> Facet {
    Facet::Custom {
        _type: kind.to_string(),
        operation: op.to_string(),
        value: value.to_string(),
    }
}

/// Searches Modrinth. Results are always limited to projects that run on a
/// server (their `server_side` is not "unsupported").
pub async fn search(launcher: &Launcher, query: &SearchQuery) -> Result<SearchPage> {
    // Facets are ANDed between the inner lists and ORed inside each list.
    let mut facets = vec![
        vec![facet("project_type", ":", query.kind.facet())],
        vec![facet("server_side", "!=", "unsupported")],
    ];
    if let Some(version) = &query.game_version {
        facets.push(vec![facet("versions", ":", version)]);
    }
    if let Some(loader) = query.loader
        && loader.supports_mods()
    {
        facets.push(
            loader
                .compatible_mod_loaders()
                .iter()
                .map(|id| facet("categories", ":", id))
                .collect(),
        );
    }
    let sort = match query.sort {
        SortBy::Relevance => Sort::Relevance,
        SortBy::Downloads => Sort::Downloads,
        SortBy::Updated => Sort::Updated,
    };
    let response = launcher
        .modrinth()
        .search_paged(
            &query.text,
            sort,
            query.limit.clamp(1, 100),
            query.offset,
            facets,
        )
        .await
        .context("Modrinth search failed")?;
    Ok(SearchPage {
        total: response.total_hits,
        hits: response
            .hits
            .into_iter()
            .map(|hit| ProjectHit {
                project_id: hit.project_id,
                slug: hit.slug,
                title: hit.title,
                description: hit.description,
                author: hit.author,
                downloads: hit.downloads,
                icon_url: hit.icon_url.map(|u| u.to_string()),
                categories: hit.display_categories,
            })
            .collect(),
    })
}

/// The newest version of a project that runs on this server, preferring
/// releases over betas and alphas.
pub async fn best_version(
    launcher: &Launcher,
    project_id: &str,
    game_version: &str,
    loader: Loader,
) -> Result<Option<Version>> {
    let loaders = loader.compatible_mod_loaders();
    let versions = launcher
        .modrinth()
        .version_list_filtered(project_id, Some(loaders), Some(&[game_version]), None)
        .await
        .with_context(|| format!("could not list versions of {project_id}"))?;
    // The list is newest first. Prefer the server's own loader over a
    // compatible one (Quilt over Fabric), then releases over pre-releases.
    let rank = |v: &Version| {
        let native = v.loaders.iter().any(|l| l == loader.modrinth_id());
        let release = v.version_type == VersionType::Release;
        (!native as u8, !release as u8)
    };
    let mut best: Option<Version> = None;
    for version in versions {
        if best.as_ref().is_none_or(|b| rank(&version) < rank(b)) {
            best = Some(version);
        }
    }
    Ok(best)
}

/// A modpack version, as shown in the "pick a version" list.
#[derive(Clone, Debug)]
pub struct PackVersion {
    pub id: String,
    pub name: String,
    pub version_number: String,
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,
    pub published: String,
}

pub async fn modpack_versions(launcher: &Launcher, project_id: &str) -> Result<Vec<PackVersion>> {
    let versions = launcher.modrinth().version_list(project_id).await?;
    Ok(versions
        .into_iter()
        .map(|v| PackVersion {
            id: v.id,
            name: v.name,
            version_number: v.version_number,
            game_versions: v.game_versions,
            loaders: v.loaders,
            published: v.date_published.format("%Y-%m-%d").to_string(),
        })
        .collect())
}
