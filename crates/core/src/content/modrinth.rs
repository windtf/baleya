//! Searching Modrinth for server mods and modpacks.
//!
//! A thin layer over the `ferinth` client that returns Baleya's own types, so
//! the UI does not depend on the client library.

use crate::Launcher;
use crate::content::source::{
    PackVersion, ProjectHit, ProjectKind, SearchPage, SearchQuery, SortBy, Source,
};
use crate::ids::Digest;
use crate::server::loader::Loader;
use anyhow::{Context, Result};
use ferinth::structures::search::{Facet, Sort};
use ferinth::structures::version::{Version, VersionType};
use std::collections::HashMap;

fn kind_facet(kind: ProjectKind) -> &'static str {
    match kind {
        ProjectKind::Mod => "mod",
        ProjectKind::Modpack => "modpack",
    }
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
        vec![facet("project_type", ":", kind_facet(query.kind))],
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
                source: Source::Modrinth,
                project_id: hit.project_id,
                slug: hit.slug,
                title: hit.title,
                description: hit.description,
                author: hit.author,
                downloads: hit.downloads as u64,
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

/// The Modrinth versions that hold files with these sha1 hashes.
pub async fn versions_by_sha1(
    launcher: &Launcher,
    hashes: &[Digest],
) -> Result<HashMap<Digest, Version>> {
    if hashes.is_empty() {
        return Ok(HashMap::new());
    }
    let hashes = hashes.iter().map(|h| h.as_str().to_string()).collect();
    let versions = launcher
        .modrinth()
        .version_get_from_multiple_hashes(hashes)
        .await?;
    Ok(versions
        .into_iter()
        .map(|(hash, version)| (Digest::new(&hash), version))
        .collect())
}

/// A file on Modrinth found by its hash.
#[derive(Clone, Debug)]
pub struct HashedFile {
    pub url: String,
    pub project_id: String,
    pub version_id: String,
    pub version_number: String,
}

/// Looks files up on Modrinth by sha1. A file another site will not let
/// Baleya download is often on Modrinth too; a matching hash means the same
/// bytes, so it can come from there instead.
pub async fn files_by_sha1(
    launcher: &Launcher,
    hashes: &[Digest],
) -> Result<HashMap<Digest, HashedFile>> {
    let versions = versions_by_sha1(launcher, hashes).await?;
    Ok(versions
        .into_iter()
        .filter_map(|(hash, version)| {
            let file = version
                .files
                .iter()
                .find(|f| Digest::new(&f.hashes.sha1) == hash)?;
            let found = HashedFile {
                url: file.url.to_string(),
                project_id: version.project_id.clone(),
                version_id: version.id.clone(),
                version_number: version.version_number.clone(),
            };
            Some((hash, found))
        })
        .collect())
}
