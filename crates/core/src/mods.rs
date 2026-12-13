//! The mods in a server's `mods/` folder.
//!
//! The folder is the source of truth: whatever jars are in it are the server's
//! mods, including ones the user copied in by hand. A disabled mod is the same
//! jar renamed to `<name>.jar.disabled`, so the server skips it.
//! `ServerConfig::mods` adds what we know from Modrinth (title, icon, ids).

use crate::http::{self, Hash};
use crate::instance::{ModMeta, ServerConfig};
use crate::progress::{self, Reporter};
use crate::{Launcher, modrinth};
use anyhow::{Context, Result, bail};
use ferinth::structures::version::DependencyType;
use std::collections::{HashSet, VecDeque};
use std::path::Path;

const DISABLED_SUFFIX: &str = ".disabled";

#[derive(Clone, Debug)]
pub struct ModEntry {
    /// The jar's name without any `.disabled` suffix.
    pub file_name: String,
    pub enabled: bool,
    pub size: u64,
    pub meta: Option<ModMeta>,
}

impl ModEntry {
    pub fn title(&self) -> &str {
        self.meta
            .as_ref()
            .map_or(self.file_name.trim_end_matches(".jar"), |m| {
                m.title.as_str()
            })
    }
}

pub fn list(launcher: &Launcher, config: &ServerConfig) -> Result<Vec<ModEntry>> {
    let dir = config.mods_dir(launcher);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Ok(Vec::new());
    };
    let mut mods: Vec<ModEntry> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let (file_name, enabled) = match name.strip_suffix(DISABLED_SUFFIX) {
                Some(base) => (base.to_string(), false),
                None => (name, true),
            };
            if !file_name.ends_with(".jar") {
                return None;
            }
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let meta = config.mods.get(&file_name).cloned();
            Some(ModEntry {
                file_name,
                enabled,
                size,
                meta,
            })
        })
        .collect();
    mods.sort_by_key(|m| m.title().to_lowercase());
    Ok(mods)
}

pub fn set_enabled(
    launcher: &Launcher,
    config: &ServerConfig,
    file_name: &str,
    enabled: bool,
) -> Result<()> {
    let dir = config.mods_dir(launcher);
    let on = dir.join(file_name);
    let off = dir.join(format!("{file_name}{DISABLED_SUFFIX}"));
    let (from, to) = if enabled { (off, on) } else { (on, off) };
    if from.exists() {
        std::fs::rename(from, to)?;
    }
    Ok(())
}

pub fn remove(launcher: &Launcher, config: &mut ServerConfig, file_name: &str) -> Result<()> {
    let dir = config.mods_dir(launcher);
    for path in [
        dir.join(file_name),
        dir.join(format!("{file_name}{DISABLED_SUFFIX}")),
    ] {
        if path.exists() {
            std::fs::remove_file(path)?;
        }
    }
    config.mods.remove(file_name);
    config.save(launcher)
}

fn installed_project_ids(config: &ServerConfig) -> HashSet<String> {
    config
        .mods
        .values()
        .filter_map(|m| m.project_id.clone())
        .collect()
}

/// Installs a Modrinth project and its required dependencies into the server.
/// Projects already installed are skipped. Returns the titles installed.
pub async fn install(
    launcher: &Launcher,
    config: &mut ServerConfig,
    project_id: &str,
    reporter: &Reporter,
) -> Result<Vec<String>> {
    if !config.loader.supports_mods() {
        bail!("a Vanilla server cannot run mods");
    }
    let mods_dir = config.mods_dir(launcher);
    std::fs::create_dir_all(&mods_dir)?;
    let mut done = installed_project_ids(config);
    let mut queue = VecDeque::from([project_id.to_string()]);
    let mut installed = Vec::new();

    while let Some(id) = queue.pop_front() {
        if done.contains(&id) {
            continue;
        }
        let project = launcher.modrinth().project_get(&id).await?;
        // Ids and slugs both work in the API; always record the real id.
        if done.contains(&project.id) {
            continue;
        }
        progress::step(reporter, format!("Finding a version of {}", project.title));
        let version =
            modrinth::best_version(launcher, &project.id, &config.game_version, config.loader)
                .await?
                .with_context(|| {
                    format!(
                        "{} has no version for {} {}",
                        project.title, config.loader, config.game_version
                    )
                })?;
        let file = version
            .files
            .iter()
            .find(|f| f.primary)
            .or(version.files.first())
            .with_context(|| {
                format!("{} {} has no files", project.title, version.version_number)
            })?;

        let message = format!("Downloading {}", project.title);
        let dest = crate::util::safe_join(&mods_dir, &file.filename)
            .with_context(|| format!("unsafe file name {}", file.filename))?;
        launcher
            .http()
            .download(
                file.url.as_str(),
                &dest,
                Some(&Hash::Sha512(file.hashes.sha512.clone())),
                &|d, t| progress::fraction(reporter, &message, d, t.unwrap_or(file.size as u64)),
            )
            .await?;

        // Replace an older file of the same project, if there is one.
        let old: Vec<String> = config
            .mods
            .iter()
            .filter(|(name, m)| {
                m.project_id.as_deref() == Some(&project.id) && **name != file.filename
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in old {
            let _ = std::fs::remove_file(mods_dir.join(&name));
            let _ = std::fs::remove_file(mods_dir.join(format!("{name}{DISABLED_SUFFIX}")));
            config.mods.remove(&name);
        }

        config.mods.insert(
            file.filename.clone(),
            ModMeta {
                project_id: Some(project.id.clone()),
                version_id: Some(version.id.clone()),
                title: project.title.clone(),
                version_number: Some(version.version_number.clone()),
                icon_url: project.icon_url.as_ref().map(|u| u.to_string()),
                from_modpack: false,
            },
        );
        config.save(launcher)?;
        done.insert(project.id.clone());
        done.insert(id);
        installed.push(project.title.clone());

        for dependency in &version.dependencies {
            if dependency.dependency_type != DependencyType::Required {
                continue;
            }
            let dep_project = match (&dependency.project_id, &dependency.version_id) {
                (Some(project_id), _) => Some(project_id.clone()),
                (None, Some(version_id)) => Some(
                    launcher
                        .modrinth()
                        .version_get(version_id)
                        .await?
                        .project_id,
                ),
                _ => None,
            };
            if let Some(dep) = dep_project
                && !done.contains(&dep)
            {
                queue.push_back(dep);
            }
        }
    }
    progress::step(reporter, "Done");
    Ok(installed)
}

/// Looks up jars in `mods/` that have no metadata yet (copied by hand or from
/// a modpack) on Modrinth by their hash, and records what it finds.
pub async fn identify_unknown(
    launcher: &Launcher,
    config: &mut ServerConfig,
    from_modpack: bool,
) -> Result<()> {
    let dir = config.mods_dir(launcher);
    let unknown: Vec<ModEntry> = list(launcher, config)?
        .into_iter()
        .filter(|m| m.meta.is_none())
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let mut by_hash = Vec::new();
    for entry in &unknown {
        let path = existing_path(&dir, entry);
        let hash = http::hash_file(&path, &Hash::Sha1(String::new())).await?;
        by_hash.push((hash, entry.file_name.clone()));
    }
    let versions = launcher
        .modrinth()
        .version_get_from_multiple_hashes(by_hash.iter().map(|(h, _)| h.clone()).collect())
        .await?;
    let project_ids: Vec<String> = versions.values().map(|v| v.project_id.clone()).collect();
    let ids: Vec<&str> = project_ids.iter().map(String::as_str).collect();
    let projects = if ids.is_empty() {
        Vec::new()
    } else {
        launcher.modrinth().project_get_multiple(&ids).await?
    };
    for (hash, file_name) in by_hash {
        let Some(version) = versions.get(&hash) else {
            continue;
        };
        let project = projects.iter().find(|p| p.id == version.project_id);
        config.mods.insert(
            file_name.clone(),
            ModMeta {
                project_id: Some(version.project_id.clone()),
                version_id: Some(version.id.clone()),
                title: project.map_or_else(|| file_name.clone(), |p| p.title.clone()),
                version_number: Some(version.version_number.clone()),
                icon_url: project.and_then(|p| p.icon_url.as_ref().map(|u| u.to_string())),
                from_modpack,
            },
        );
    }
    config.save(launcher)
}

fn existing_path(dir: &Path, entry: &ModEntry) -> std::path::PathBuf {
    if entry.enabled {
        dir.join(&entry.file_name)
    } else {
        dir.join(format!("{}{DISABLED_SUFFIX}", entry.file_name))
    }
}
