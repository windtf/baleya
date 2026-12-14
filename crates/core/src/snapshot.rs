//! Copies of a realm's server folder in its store, and how they move.
//!
//! ```text
//! <realm>/manifests/000043-00000007.json   one snapshot: every file and its hash
//! <realm>/blobs/<sha256>                    file contents, named by their hash
//! ```
//!
//! A snapshot uploads its new blobs first and its manifest last, so a reader
//! always sees a complete server. Unchanged files never upload twice.
//!
//! **Fencing.** A manifest's name starts with the host lock's generation,
//! and readers take the highest name. A host that slept through a takeover
//! can still write, but only under its old generation, which readers pass
//! over. Each manifest is created, never overwritten.
//!
//! **Files others can download.** A jar that Modrinth hosts is not
//! uploaded: the manifest records its public link instead, and hosts download
//! it from there. Everything else is uploaded, CurseForge files included.
//!
//! **Not synced:** logs, crash reports, caches, the EULA (each host agrees
//! to it on their own computer), and Baleya's own `.baleya` folder, where
//! each computer keeps what it last synced.

use crate::Launcher;
use crate::hostlock::{Beat, HostLock};
use crate::progress::{self, Reporter};
use crate::region;
use crate::store::SharedStore;
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha1::Digest;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const MANIFESTS: &str = "manifests";
pub const BLOBS: &str = "blobs";
/// Baleya's own folder inside a server folder. Never synced.
pub const LOCAL_DIR: &str = ".baleya";
const STATE_FILE: &str = "sync.json";
const STAGING: &str = "staging";
const FORMAT: u32 = 1;

/// One upload or download, boxed so many can run side by side.
type Job<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = Result<T>> + Send + 'a>>;
/// Files moving at once.
const PARALLEL: usize = 6;

/// One snapshot of a realm.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub format: u32,
    pub generation: u64,
    pub seq: u64,
    /// Who made it.
    pub by: String,
    pub at: Option<jiff::Timestamp>,
    /// Every file, by its path in the server folder (with `/`).
    pub files: BTreeMap<String, FileEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub size: u64,
    pub sha256: String,
    /// A public link to download it from instead of a blob.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// How the blob is stored, when not as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<Encoding>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Encoding {
    /// A region file, packed by [`crate::region`].
    Region,
}

impl FileEntry {
    fn blob_path(&self) -> String {
        blob_path(&self.sha256, self.encoding)
    }
}

fn blob_path(sha256: &str, encoding: Option<Encoding>) -> String {
    match encoding {
        None => format!("{BLOBS}/{sha256}"),
        Some(Encoding::Region) => format!("{BLOBS}/{sha256}.region"),
    }
}

impl Manifest {
    pub fn name(&self) -> String {
        manifest_name(self.generation, self.seq)
    }

    pub fn total_size(&self) -> u64 {
        self.files.values().map(|f| f.size).sum()
    }
}

fn manifest_name(generation: u64, seq: u64) -> String {
    format!("{generation:06}-{seq:08}.json")
}

fn parse_manifest_name(name: &str) -> Option<(u64, u64)> {
    let (generation, seq) = name.strip_suffix(".json")?.split_once('-')?;
    Some((generation.parse().ok()?, seq.parse().ok()?))
}

/// Paths that are never synced.
pub fn excluded(path: &str) -> bool {
    let mut parts = path.split('/');
    let first = parts.next().unwrap_or_default();
    let name = path.rsplit('/').next().unwrap_or_default();
    const TOP_DIRS: &[&str] = &[
        LOCAL_DIR,
        "logs",
        "crash-reports",
        "debug",
        ".fabric",
        ".mixin.out",
        ".cache",
        "cache",
    ];
    const TOP_FILES: &[&str] = &["eula.txt", "baleya-java8.security"];
    const NAMES: &[&str] = &["session.lock", ".DS_Store", "Thumbs.db", "desktop.ini"];
    if path.contains('/') && TOP_DIRS.contains(&first) {
        return true;
    }
    if !path.contains('/') && TOP_FILES.contains(&path) {
        return true;
    }
    NAMES.contains(&name)
        || name.ends_with(".tmp")
        || name.ends_with(".part")
        || name.ends_with(".download")
        || name.contains(".part-")
}

/// What one computer knows about a realm's copy in its server folder.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LocalState {
    /// The last manifest this computer pulled or pushed.
    pub remote: Option<Manifest>,
    /// Hashes of local files, so unchanged files are not read again.
    pub cache: BTreeMap<String, Cached>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Cached {
    pub size: u64,
    /// Modification time in nanoseconds since 1970.
    pub mtime: u64,
    pub sha256: String,
}

impl LocalState {
    pub fn load(dir: &Path) -> Self {
        std::fs::read(dir.join(LOCAL_DIR).join(STATE_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let folder = dir.join(LOCAL_DIR);
        std::fs::create_dir_all(&folder)?;
        let tmp = folder.join(format!("{STATE_FILE}.tmp"));
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(tmp, folder.join(STATE_FILE))?;
        Ok(())
    }
}

/// A file found on disk.
struct Found {
    path: String,
    size: u64,
    mtime: u64,
}

/// Every syncable file in `dir`, without reading any.
fn walk(dir: &Path) -> Result<Vec<Found>> {
    let mut found = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((folder, prefix)) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in read.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                tracing::warn!("skipping {}: not a UTF-8 name", entry.path().display());
                continue;
            };
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if excluded(&path) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                if !excluded(&format!("{path}/x")) {
                    stack.push((entry.path(), path));
                }
            } else if meta.is_file() {
                found.push(Found {
                    path,
                    size: meta.len(),
                    mtime: mtime_of(&meta),
                });
            }
        }
    }
    Ok(found)
}

fn mtime_of(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// True if any file changed since `state` was last saved: a quick check
/// that reads no file contents.
pub fn changed_since(dir: &Path, state: &LocalState) -> bool {
    let Ok(found) = walk(dir) else {
        return true;
    };
    if found.len() != state.cache.len() {
        return true;
    }
    found.iter().any(|f| {
        state
            .cache
            .get(&f.path)
            .is_none_or(|c| c.size != f.size || c.mtime != f.mtime)
    })
}

fn local_path(dir: &Path, path: &str) -> Result<PathBuf> {
    crate::util::safe_join(dir, path).with_context(|| format!("unsafe path in the realm: {path}"))
}

/// Hashes of a file: sha256 always, sha1 for jars (Modrinth looks them up by it).
struct Hashes {
    sha256: String,
    sha1: Option<String>,
    size: u64,
}

/// Copies `from` to `to`, hashing what it copies.
fn copy_hashing(from: &Path, to: &Path, want_sha1: bool) -> std::io::Result<Hashes> {
    use std::io::{Read, Write};
    let mut input = std::fs::File::open(from)?;
    let mut output = std::fs::File::create(to)?;
    let mut sha256 = sha2::Sha256::new();
    let mut sha1 = want_sha1.then(sha1::Sha1::new);
    let mut buf = vec![0u8; 256 * 1024];
    let mut size = 0u64;
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sha256.update(&buf[..n]);
        if let Some(h) = sha1.as_mut() {
            h.update(&buf[..n]);
        }
        output.write_all(&buf[..n])?;
        size += n as u64;
    }
    output.flush()?;
    Ok(Hashes {
        sha256: hex::encode(sha256.finalize()),
        sha1: sha1.map(|h| hex::encode(h.finalize())),
        size,
    })
}

fn hash_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut input = std::fs::File::open(path)?;
    let mut sha256 = sha2::Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sha256.update(&buf[..n]);
    }
    Ok(hex::encode(sha256.finalize()))
}

fn is_jar(path: &str) -> bool {
    path.ends_with(".jar") || path.ends_with(".jar.disabled")
}

/// A snapshot copied aside, ready to upload.
pub struct Staged {
    /// The manifest-to-be (links not yet looked up).
    pub files: BTreeMap<String, FileEntry>,
    /// New contents: sha256 → (copy in the staging folder, sha1 for jars).
    new: HashMap<String, (PathBuf, Option<String>)>,
    staging: PathBuf,
}

impl Staged {
    /// How many bytes are new.
    pub fn new_bytes(&self) -> u64 {
        self.new
            .values()
            .filter_map(|(p, _)| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .sum()
    }

    /// True when nothing differs from `remote`.
    pub fn unchanged_from(&self, remote: Option<&Manifest>) -> bool {
        let Some(remote) = remote else {
            return false;
        };
        remote.files.len() == self.files.len()
            && self
                .files
                .iter()
                .all(|(path, f)| remote.files.get(path).is_some_and(|r| r.sha256 == f.sha256))
    }
}

/// Copies every file that differs from the last synced snapshot into the
/// staging folder. Run it while the server is not writing (stopped, or after
/// `save-off`): it is quick, since unchanged files are not copied.
pub async fn stage(dir: &Path, state: &mut LocalState) -> Result<Staged> {
    let dir = dir.to_path_buf();
    let mut taken = std::mem::take(state);
    let (result, back) = tokio::task::spawn_blocking(move || {
        let result = stage_blocking(&dir, &mut taken);
        (result, taken)
    })
    .await?;
    *state = back;
    result
}

fn stage_blocking(dir: &Path, state: &mut LocalState) -> Result<Staged> {
    let staging = dir.join(LOCAL_DIR).join(STAGING);
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;
    let known: HashMap<&str, &FileEntry> = state
        .remote
        .iter()
        .flat_map(|m| m.files.values())
        .map(|f| (f.sha256.as_str(), f))
        .collect();
    let mut files = BTreeMap::new();
    let mut new = HashMap::new();
    let mut cache = BTreeMap::new();
    for found in walk(dir)? {
        let full = dir.join(&found.path);
        let cached = state
            .cache
            .get(&found.path)
            .filter(|c| c.size == found.size && c.mtime == found.mtime);
        // Unchanged since last hashed, and already in the store: nothing to copy.
        if let Some(c) = cached
            && let Some(remote) = known.get(c.sha256.as_str())
        {
            files.insert(
                found.path.clone(),
                FileEntry {
                    size: c.size,
                    sha256: c.sha256.clone(),
                    url: remote.url.clone(),
                    encoding: remote.encoding,
                },
            );
            cache.insert(found.path, c.clone());
            continue;
        }
        let tmp = staging.join(format!("copy-{}", crate::util::random_hex(6)));
        let hashes = match copy_hashing(&full, &tmp, is_jar(&found.path)) {
            Ok(h) => h,
            // Deleted while we looked: leave it out.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("could not read {}", full.display())),
        };
        let (url, encoding) = match known.get(hashes.sha256.as_str()) {
            Some(remote) => {
                let _ = std::fs::remove_file(&tmp);
                (remote.url.clone(), remote.encoding)
            }
            None => {
                let target = staging.join(&hashes.sha256);
                std::fs::rename(&tmp, &target)?;
                new.insert(hashes.sha256.clone(), (target, hashes.sha1.clone()));
                (None, None)
            }
        };
        files.insert(
            found.path.clone(),
            FileEntry {
                size: hashes.size,
                sha256: hashes.sha256.clone(),
                url,
                encoding,
            },
        );
        cache.insert(
            found.path,
            Cached {
                size: hashes.size,
                mtime: found.mtime,
                sha256: hashes.sha256,
            },
        );
    }
    state.cache = cache;
    Ok(Staged {
        files,
        new,
        staging,
    })
}

/// The newest manifest in the store, if any.
pub async fn latest(store: &SharedStore) -> Result<Option<Manifest>> {
    let mut names: Vec<(u64, u64, String)> = store
        .list(MANIFESTS)
        .await?
        .into_iter()
        .filter_map(|e| {
            let (g, s) = parse_manifest_name(&e.name)?;
            Some((g, s, e.name))
        })
        .collect();
    names.sort();
    let Some((_, _, name)) = names.pop() else {
        return Ok(None);
    };
    let bytes = store
        .read(&format!("{MANIFESTS}/{name}"))
        .await?
        .with_context(|| format!("{name} disappeared"))?;
    let manifest: Manifest =
        serde_json::from_slice(&bytes).with_context(|| format!("{name} is damaged"))?;
    if manifest.format > FORMAT {
        bail!("this realm was saved by a newer Baleya; update Baleya to host it");
    }
    Ok(Some(manifest))
}

/// Uploads a staged snapshot and publishes its manifest, as the holder of
/// `lock`. Refuses if the lock was taken over. `launcher` lets jars be
/// looked up on Modrinth; without it every new file is uploaded.
pub async fn upload(
    store: &SharedStore,
    lock: &HostLock,
    dir: &Path,
    state: &mut LocalState,
    staged: Staged,
    launcher: Option<&Launcher>,
    reporter: &Reporter,
) -> Result<Manifest> {
    let Staged {
        mut files,
        new,
        staging,
    } = staged;

    // Jars Modrinth hosts are linked, not uploaded.
    let mut links: HashMap<String, String> = HashMap::new();
    if let Some(launcher) = launcher {
        let sha1s: Vec<String> = new.values().filter_map(|(_, s)| s.clone()).collect();
        if !sha1s.is_empty() {
            match crate::modrinth::files_by_sha1(launcher, sha1s).await {
                Ok(found) => {
                    for (sha256, (_, sha1)) in &new {
                        if let Some(file) = sha1.as_ref().and_then(|s| found.get(s)) {
                            links.insert(sha256.clone(), file.url.clone());
                        }
                    }
                }
                Err(error) => tracing::warn!("could not look jars up on Modrinth: {error:#}"),
            }
        }
    }

    // Region files are packed smaller (see `region`).
    let region_paths: HashSet<String> = files
        .iter()
        .filter(|(path, _)| region::is_region_path(path))
        .map(|(_, f)| f.sha256.clone())
        .collect();

    let uploads: Vec<(String, PathBuf, Option<Encoding>)> = new
        .into_iter()
        .filter(|(sha256, _)| !links.contains_key(sha256))
        .map(|(sha256, (path, _))| {
            let encoding = region_paths.contains(&sha256).then_some(Encoding::Region);
            (sha256, path, encoding)
        })
        .collect();
    let total: u64 = uploads
        .iter()
        .filter_map(|(_, p, _)| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum();
    let done = std::sync::atomic::AtomicU64::new(0);
    let mut encodings: HashMap<String, Option<Encoding>> = HashMap::new();
    let jobs: Vec<Job<'_, (String, Option<Encoding>)>> = uploads
        .into_iter()
        .map(
            |(sha256, path, encoding)| -> Job<'_, (String, Option<Encoding>)> {
                let done = &done;
                Box::pin(async move {
                    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    let encoding = match encoding {
                        Some(Encoding::Region) => {
                            let packed = path.with_extension("region");
                            let source = path.clone();
                            let target = packed.clone();
                            match tokio::task::spawn_blocking(move || {
                                region::pack_file(&source, &target)
                            })
                            .await?
                            {
                                Ok(()) => {
                                    store
                                        .upload_new(
                                            &blob_path(&sha256, Some(Encoding::Region)),
                                            &packed,
                                        )
                                        .await?;
                                    Some(Encoding::Region)
                                }
                                // Not a region file we understand: store it as it is.
                                Err(error) => {
                                    tracing::debug!("not packing a region file: {error:#}");
                                    store.upload_new(&blob_path(&sha256, None), &path).await?;
                                    None
                                }
                            }
                        }
                        None => {
                            store.upload_new(&blob_path(&sha256, None), &path).await?;
                            None
                        }
                    };
                    let so_far = done.fetch_add(size, std::sync::atomic::Ordering::Relaxed) + size;
                    progress::fraction(reporter, "Uploading the realm", so_far, total);
                    anyhow::Ok((sha256, encoding))
                })
            },
        )
        .collect();
    let mut results = futures_util::stream::iter(jobs).buffer_unordered(PARALLEL);
    while let Some(result) = results.next().await {
        let (sha256, encoding) = result?;
        encodings.insert(sha256, encoding);
    }
    drop(results);

    for file in files.values_mut() {
        if let Some(url) = links.get(&file.sha256) {
            file.url = Some(url.clone());
        }
        if let Some(encoding) = encodings.get(&file.sha256) {
            file.encoding = *encoding;
        }
    }

    // Publish, only while still the host.
    if let Beat::Lost(by) = lock.check().await? {
        bail!(
            "{} took over hosting (lock {}), so this copy was not saved",
            by.name,
            by.generation
        );
    }
    let generation = lock.generation();
    let mut seq = store
        .list(MANIFESTS)
        .await?
        .iter()
        .filter_map(|e| parse_manifest_name(&e.name))
        .filter(|(g, _)| *g == generation)
        .map(|(_, s)| s)
        .max()
        .unwrap_or(0);
    let manifest = loop {
        seq += 1;
        let manifest = Manifest {
            format: FORMAT,
            generation,
            seq,
            by: lock.info().name.clone(),
            at: Some(store.now()),
            files: files.clone(),
        };
        let path = format!("{MANIFESTS}/{}", manifest.name());
        if store
            .create_new(&path, serde_json::to_vec(&manifest)?)
            .await?
        {
            break manifest;
        }
    };
    state.remote = Some(manifest.clone());
    state.save(dir)?;
    let _ = std::fs::remove_dir_all(&staging);
    Ok(manifest)
}

/// Makes the server folder `dir` match the realm's newest snapshot:
/// downloads what differs and deletes what the snapshot does not have.
/// Returns that snapshot, or `None` for a realm never saved.
pub async fn pull(
    store: &SharedStore,
    dir: &Path,
    launcher: Option<&Launcher>,
    reporter: &Reporter,
) -> Result<Option<Manifest>> {
    let Some(manifest) = latest(store).await? else {
        return Ok(None);
    };
    std::fs::create_dir_all(dir)?;
    let mut state = LocalState::load(dir);
    // Nobody saved the realm since this computer last did: what is here is
    // the same or newer (changes made after the last upload, before a crash
    // or while not hosting). Keep it; the next save uploads it.
    if state
        .remote
        .as_ref()
        .is_some_and(|r| r.name() == manifest.name())
    {
        return Ok(Some(manifest));
    }

    // What is here now.
    let found = {
        let dir = dir.to_path_buf();
        let cache = state.cache.clone();
        tokio::task::spawn_blocking(move || -> Result<BTreeMap<String, Cached>> {
            let mut hashes = BTreeMap::new();
            for f in walk(&dir)? {
                let sha256 = match cache.get(&f.path) {
                    Some(c) if c.size == f.size && c.mtime == f.mtime => c.sha256.clone(),
                    _ => hash_file(&dir.join(&f.path))?,
                };
                hashes.insert(
                    f.path,
                    Cached {
                        size: f.size,
                        mtime: f.mtime,
                        sha256,
                    },
                );
            }
            Ok(hashes)
        })
        .await??
    };

    // Remove what the snapshot does not have.
    for path in found.keys() {
        if !manifest.files.contains_key(path) {
            let full = local_path(dir, path)?;
            std::fs::remove_file(&full)
                .with_context(|| format!("could not remove {}", full.display()))?;
        }
    }

    let wanted: Vec<(String, FileEntry)> = manifest
        .files
        .iter()
        .filter(|(path, f)| found.get(*path).is_none_or(|c| c.sha256 != f.sha256))
        .map(|(path, f)| (path.clone(), f.clone()))
        .collect();
    let total: u64 = wanted.iter().map(|(_, f)| f.size).sum();
    let done = std::sync::atomic::AtomicU64::new(0);
    let http = launcher.map(|l| l.http());
    let jobs: Vec<Job<'_, ()>> = wanted
        .into_iter()
        .map(|(path, file)| -> Job<'_, ()> {
            let done = &done;
            Box::pin(async move {
                let target = local_path(dir, &path)?;
                fetch(store, http, &file, &target)
                    .await
                    .with_context(|| format!("could not download {path}"))?;
                let so_far =
                    done.fetch_add(file.size, std::sync::atomic::Ordering::Relaxed) + file.size;
                progress::fraction(reporter, "Downloading the realm", so_far, total);
                anyhow::Ok(())
            })
        })
        .collect();
    let mut results = futures_util::stream::iter(jobs).buffer_unordered(PARALLEL);
    while let Some(result) = results.next().await {
        result?;
    }
    drop(results);

    // Remember what is here now.
    let mut cache = BTreeMap::new();
    for (path, file) in &manifest.files {
        let meta = std::fs::metadata(local_path(dir, path)?)?;
        cache.insert(
            path.clone(),
            Cached {
                size: meta.len(),
                mtime: mtime_of(&meta),
                sha256: file.sha256.clone(),
            },
        );
    }
    state.cache = cache;
    state.remote = Some(manifest.clone());
    state.save(dir)?;
    Ok(Some(manifest))
}

/// Downloads one file to `target` and checks its hash.
async fn fetch(
    store: &SharedStore,
    http: Option<&crate::http::Http>,
    file: &FileEntry,
    target: &Path,
) -> Result<()> {
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    if let (Some(url), Some(http)) = (&file.url, http) {
        let hash = crate::http::Hash::Sha256(file.sha256.clone());
        match http.download(url, target, Some(&hash), &|_, _| {}).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                // Gone from Modrinth? Use an uploaded copy if there is one.
                if store.stat(&blob_path(&file.sha256, None)).await?.is_none() {
                    return Err(error).context("its download link no longer works");
                }
            }
        }
    } else if file.url.is_some() && store.stat(&file.blob_path()).await?.is_none() {
        bail!("it must be downloaded from the internet, which needs Baleya's downloader");
    }
    let mut tmp = target.as_os_str().to_owned();
    tmp.push(".part");
    let tmp = PathBuf::from(tmp);
    match file.encoding {
        None => store.download(&file.blob_path(), &tmp).await?,
        Some(Encoding::Region) => {
            let mut packed = target.as_os_str().to_owned();
            packed.push(".packed.part");
            let packed = PathBuf::from(packed);
            store.download(&file.blob_path(), &packed).await?;
            let (from, to) = (packed.clone(), tmp.clone());
            let unpacked =
                tokio::task::spawn_blocking(move || region::unpack_file(&from, &to)).await?;
            let _ = std::fs::remove_file(&packed);
            unpacked?;
        }
    }
    // A packed region comes back with the same chunks but maybe not the
    // same bytes; zstd's checksum has already checked it.
    if file.encoding.is_none() {
        let check = tmp.clone();
        let actual = tokio::task::spawn_blocking(move || hash_file(&check)).await??;
        if actual != file.sha256 {
            let _ = std::fs::remove_file(&tmp);
            bail!("it arrived damaged (hash mismatch)");
        }
    }
    tokio::fs::rename(&tmp, target).await?;
    Ok(())
}

/// Deletes old snapshots, keeping the newest `keep`, and blobs no remaining
/// snapshot uses. Blobs younger than an hour stay: a host may be uploading
/// them for a snapshot it has not published yet.
pub async fn prune(store: &SharedStore, keep: usize) -> Result<()> {
    let mut manifests: Vec<(u64, u64, String)> = store
        .list(MANIFESTS)
        .await?
        .into_iter()
        .filter_map(|e| {
            let (g, s) = parse_manifest_name(&e.name)?;
            Some((g, s, e.name))
        })
        .collect();
    manifests.sort();
    let cut = manifests.len().saturating_sub(keep);
    for (_, _, name) in &manifests[..cut] {
        store.delete(&format!("{MANIFESTS}/{name}")).await?;
    }
    let mut used = HashSet::new();
    for (_, _, name) in &manifests[cut..] {
        let Some(bytes) = store.read(&format!("{MANIFESTS}/{name}")).await? else {
            continue;
        };
        let manifest: Manifest = serde_json::from_slice(&bytes)?;
        for file in manifest.files.values() {
            used.insert(file.blob_path().trim_start_matches("blobs/").to_string());
        }
    }
    let young = store.now() - jiff::SignedDuration::from_secs(3600);
    for blob in store.list(BLOBS).await? {
        if !used.contains(&blob.name) && blob.modified < young {
            store.delete(&format!("{BLOBS}/{}", blob.name)).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hostlock::{self, Me, Take, Timing};
    use crate::store::LocalStore;
    use std::sync::Arc;

    #[test]
    fn what_is_not_synced() {
        for path in [
            "logs/latest.log",
            "crash-reports/x.txt",
            "eula.txt",
            "world/session.lock",
            ".baleya/sync.json",
            "mods/a.jar.part",
            "x.download",
            "world/level.dat.tmp",
        ] {
            assert!(excluded(path), "{path}");
        }
        for path in [
            "world/level.dat",
            "mods/a.jar",
            "server.properties",
            "config/logs/x.cfg",
            "baleya.json",
            "world/region/r.0.0.mca",
        ] {
            assert!(!excluded(path), "{path}");
        }
    }

    #[test]
    fn manifest_names_sort_by_generation_then_seq() {
        assert_eq!(manifest_name(43, 7), "000043-00000007.json");
        assert_eq!(parse_manifest_name("000043-00000007.json"), Some((43, 7)));
        assert_eq!(parse_manifest_name("notes.json"), None);
    }

    async fn host(store: &SharedStore, machine: &str) -> Arc<HostLock> {
        let me = Me {
            account: machine.into(),
            name: machine.into(),
            machine: machine.into(),
        };
        match hostlock::take(store, &me, Timing::default()).await.unwrap() {
            Take::Taken(lock) => lock,
            Take::Held { .. } => panic!("held"),
        }
    }

    fn write(dir: &Path, path: &str, text: &str) {
        let full = dir.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, text).unwrap();
    }

    #[tokio::test]
    async fn a_world_moves_between_hosts() {
        let remote = tempfile::tempdir().unwrap();
        let store: SharedStore = Arc::new(LocalStore::new(remote.path()));
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let quiet = progress::silent();

        // A makes the realm.
        write(a.path(), "server.properties", "motd=hi\n");
        write(a.path(), "world/level.dat", "level");
        write(a.path(), "mods/x.jar", "jar");
        write(a.path(), "logs/latest.log", "log");
        write(a.path(), "eula.txt", "eula=true");
        let region = crate::region::tests::sample();
        std::fs::create_dir_all(a.path().join("world/region")).unwrap();
        std::fs::write(a.path().join("world/region/r.0.0.mca"), &region).unwrap();
        let lock = host(&store, "a").await;
        let mut state = LocalState::load(a.path());
        let staged = stage(a.path(), &mut state).await.unwrap();
        assert_eq!(staged.files.len(), 4);
        let first = upload(&store, &lock, a.path(), &mut state, staged, None, &quiet)
            .await
            .unwrap();
        assert_eq!(first.name(), "000001-00000001.json");
        assert!(!changed_since(a.path(), &state));

        // Nothing changed: nothing new to upload.
        let staged = stage(a.path(), &mut state).await.unwrap();
        assert!(staged.unchanged_from(state.remote.as_ref()));
        assert_eq!(staged.new_bytes(), 0);

        // A changes a file and removes one.
        write(a.path(), "world/level.dat", "level 2");
        std::fs::remove_file(a.path().join("mods/x.jar")).unwrap();
        assert!(changed_since(a.path(), &state));
        let staged = stage(a.path(), &mut state).await.unwrap();
        assert_eq!(staged.new_bytes(), "level 2".len() as u64);
        upload(&store, &lock, a.path(), &mut state, staged, None, &quiet)
            .await
            .unwrap();
        lock.release().await.unwrap();

        // B hosts: gets A's server, and loses a stray file of its own.
        write(b.path(), "stray.txt", "stray");
        write(b.path(), "eula.txt", "eula=true");
        let lock_b = host(&store, "b").await;
        let pulled = pull(&store, b.path(), None, &quiet).await.unwrap().unwrap();
        assert_eq!(pulled.generation, 1);
        assert_eq!(
            std::fs::read_to_string(b.path().join("world/level.dat")).unwrap(),
            "level 2"
        );
        assert!(!b.path().join("mods/x.jar").exists());
        assert!(!b.path().join("stray.txt").exists());
        assert!(
            b.path().join("eula.txt").exists(),
            "never synced, never deleted"
        );
        let packed = std::fs::read(remote.path().join("blobs").join(format!(
            "{}.region",
            pulled.files["world/region/r.0.0.mca"].sha256
        )))
        .unwrap();
        assert!(packed.len() < region.len() / 4);
        let back = std::fs::read(b.path().join("world/region/r.0.0.mca")).unwrap();
        assert_eq!(
            crate::region::unpack(&crate::region::pack(&back).unwrap())
                .unwrap()
                .len(),
            back.len()
        );
        let state_b = LocalState::load(b.path());
        assert!(!changed_since(b.path(), &state_b));

        // B's copy changes after its last save (say B crashed): hosting
        // again keeps B's newer copy instead of the older upload.
        write(b.path(), "world/level.dat", "level 3, not uploaded");
        pull(&store, b.path(), None, &quiet).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(b.path().join("world/level.dat")).unwrap(),
            "level 3, not uploaded"
        );

        // A slept through B's takeover: its upload is refused.
        write(a.path(), "world/level.dat", "stale");
        let staged = stage(a.path(), &mut state).await.unwrap();
        let refused = upload(&store, &lock, a.path(), &mut state, staged, None, &quiet).await;
        assert!(refused.is_err());
        assert_eq!(latest(&store).await.unwrap().unwrap().generation, 1);
        let _ = lock_b;

        // Pruning keeps what the newest snapshot needs.
        prune(&store, 1).await.unwrap();
        let c = tempfile::tempdir().unwrap();
        pull(&store, c.path(), None, &quiet).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(c.path().join("world/level.dat")).unwrap(),
            "level 2"
        );
    }
}
