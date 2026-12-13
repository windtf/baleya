//! The mods in a server's `mods/` folder.
//!
//! The folder is the source of truth: whatever jars are in it are the server's
//! mods, including ones the user copied in by hand. A disabled mod is the same
//! jar renamed to `<name>.jar.disabled`, so the server skips it.
//! `ServerConfig::mods` adds what we know from Modrinth or CurseForge (title,
//! icon, ids).

use crate::http::{self, Hash};
use crate::instance::{ModMeta, ServerConfig};
use crate::progress::{self, Reporter};
use crate::source::Source;
use crate::{Launcher, curseforge, modrinth};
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
        .filter(|m| m.source == Source::Modrinth)
        .filter_map(|m| m.project_id.clone())
        .collect()
}

/// Installs a mod and its required dependencies into the server. Mods
/// already installed are skipped. Returns the titles installed.
pub async fn install(
    launcher: &Launcher,
    config: &mut ServerConfig,
    source: Source,
    project_id: &str,
    reporter: &Reporter,
) -> Result<Vec<String>> {
    if !config.loader.supports_mods() {
        bail!("a Vanilla server cannot run mods");
    }
    match source {
        Source::Modrinth => install_modrinth(launcher, config, project_id, reporter).await,
        Source::CurseForge => curseforge::install_mod(launcher, config, project_id, reporter).await,
        Source::Ftb | Source::AtLauncher | Source::Technic => {
            bail!("{source} only hosts modpacks")
        }
    }
}

/// Records a mod just downloaded into `mods/`.
///
/// Two files with the same mod id crash a server, and the same mod can come
/// from different sources (Fabric API is a project on both Modrinth and
/// CurseForge). So the jar's mod ids are compared with the other jars'. A
/// dependency that is already there is not needed: the new file is deleted
/// and `false` returned. A mod the user asked for replaces the old copy.
/// Older files of the same project are always replaced.
pub(crate) fn record_install(
    launcher: &Launcher,
    config: &mut ServerConfig,
    file_name: &str,
    meta: ModMeta,
    dependency: bool,
) -> Result<bool> {
    let mods_dir = config.mods_dir(launcher);
    let ids = jar_mod_ids(&mods_dir.join(file_name));
    let clashing: Vec<String> = if ids.is_empty() {
        Vec::new()
    } else {
        list(launcher, config)?
            .into_iter()
            .filter(|m| m.file_name != file_name)
            .filter(|m| {
                let path = existing_path(&mods_dir, m);
                jar_mod_ids(&path).iter().any(|id| ids.contains(id))
            })
            .map(|m| m.file_name)
            .collect()
    };
    if dependency && !clashing.is_empty() {
        tracing::info!(
            "{file_name} is already installed as {}",
            clashing.join(", ")
        );
        std::fs::remove_file(mods_dir.join(file_name))?;
        return Ok(false);
    }
    let old: Vec<String> = config
        .mods
        .iter()
        .filter(|(name, m)| {
            m.source == meta.source
                && m.project_id.is_some()
                && m.project_id == meta.project_id
                && name.as_str() != file_name
        })
        .map(|(name, _)| name.clone())
        .chain(clashing)
        .collect();
    for name in old {
        let _ = std::fs::remove_file(mods_dir.join(&name));
        let _ = std::fs::remove_file(mods_dir.join(format!("{name}{DISABLED_SUFFIX}")));
        config.mods.remove(&name);
    }
    config.mods.insert(file_name.to_string(), meta);
    config.save(launcher)?;
    Ok(true)
}

/// The mod ids a jar declares, from whichever metadata file it has:
/// `fabric.mod.json`, `quilt.mod.json`, `META-INF/mods.toml` and
/// `META-INF/neoforge.mods.toml` (Forge and NeoForge), or `mcmod.info`
/// (Forge 1.12 and older). Empty when the jar cannot be read.
pub fn jar_mod_ids(path: &Path) -> Vec<String> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(mut zip) = zip::ZipArchive::new(file) else {
        return Vec::new();
    };
    let mut read = |name: &str| -> Option<String> {
        use std::io::Read;
        let mut text = String::new();
        zip.by_name(name).ok()?.read_to_string(&mut text).ok()?;
        Some(text)
    };
    let mut ids = Vec::new();
    if let Some(text) = read("fabric.mod.json") {
        let json: Option<serde_json::Value> = serde_json::from_str(&text).ok();
        ids.extend(json.and_then(|j| Some(j.get("id")?.as_str()?.to_string())));
    }
    if let Some(text) = read("quilt.mod.json") {
        let json: Option<serde_json::Value> = serde_json::from_str(&text).ok();
        ids.extend(
            json.and_then(|j| Some(j.get("quilt_loader")?.get("id")?.as_str()?.to_string())),
        );
    }
    for name in ["META-INF/mods.toml", "META-INF/neoforge.mods.toml"] {
        if let Some(text) = read(name) {
            ids.extend(toml_mod_ids(&text));
        }
    }
    if let Some(text) = read("mcmod.info") {
        ids.extend(mcmod_info_ids(&text));
    }
    ids.sort();
    ids.dedup();
    ids
}

/// `modId`s of the `[[mods]]` tables; `[[dependencies.*]]` tables name other
/// mods and are skipped. A line-based read is enough for these files.
fn toml_mod_ids(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut in_mods = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_mods = line.split('#').next().unwrap_or("").trim() == "[[mods]]";
            continue;
        }
        if !in_mods {
            continue;
        }
        if let Some(rest) = line.strip_prefix("modId")
            && let Some(value) = rest.trim_start().strip_prefix('=')
        {
            let value = value.split('#').next().unwrap_or("").trim();
            let value = value.trim_matches(|c| c == '"' || c == '\'');
            if !value.is_empty() {
                ids.push(value.to_string());
            }
        }
    }
    ids
}

/// `mcmod.info` is either a list of mods or `{"modList": [...]}`.
fn mcmod_info_ids(text: &str) -> Vec<String> {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let list = json
        .get("modList")
        .and_then(|l| l.as_array())
        .or(json.as_array())
        .cloned()
        .unwrap_or_default();
    list.iter()
        .filter_map(|m| Some(m.get("modid")?.as_str()?.to_string()))
        .collect()
}

async fn install_modrinth(
    launcher: &Launcher,
    config: &mut ServerConfig,
    project_id: &str,
    reporter: &Reporter,
) -> Result<Vec<String>> {
    let mods_dir = config.mods_dir(launcher);
    std::fs::create_dir_all(&mods_dir)?;
    let mut done = installed_project_ids(config);
    // Everything installed after the first project is a dependency.
    let before = done.len();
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

        let dependency = done.len() > before;
        let kept = record_install(
            launcher,
            config,
            &file.filename,
            ModMeta {
                source: Source::Modrinth,
                project_id: Some(project.id.clone()),
                version_id: Some(version.id.clone()),
                title: project.title.clone(),
                version_number: Some(version.version_number.clone()),
                icon_url: project.icon_url.as_ref().map(|u| u.to_string()),
                from_modpack: false,
            },
            dependency,
        )?;
        done.insert(project.id.clone());
        done.insert(id);
        if !kept {
            // Another file already provides this mod and its dependencies.
            continue;
        }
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
                source: Source::Modrinth,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_forge_mod_ids_but_not_dependencies() {
        let toml = r#"
modLoader="javafml"
[[mods]] #mandatory
modId="create" # the id
version="6.0.0"
[[dependencies.create]]
    modId="forge"
    mandatory=true
[[mods]]
modId = 'flywheel'
"#;
        assert_eq!(toml_mod_ids(toml), vec!["create", "flywheel"]);
    }

    #[test]
    fn reads_mcmod_info_in_both_shapes() {
        assert_eq!(
            mcmod_info_ids(r#"[{"modid":"jei","name":"JEI"}]"#),
            vec!["jei"]
        );
        assert_eq!(
            mcmod_info_ids(r#"{"modListVersion":2,"modList":[{"modid":"gregtech"}]}"#),
            vec!["gregtech"]
        );
        assert!(mcmod_info_ids("not json").is_empty());
    }
}
