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
//! **Regions change a little at a time.** Region files are packed smaller
//! (see [`crate::realm::region`]). When one changes, only what changed in its
//! chunks uploads, as a patch on the copy already stored; readers apply the
//! patches in order. To make a patch, each computer keeps a packed copy of
//! every region as it last synced it, in `.baleya/synced`. Once the patches add up to the size of the copy itself, the
//! next save uploads the whole region again, so downloads stay small.
//!
//! **Not synced:** logs, crash reports, caches, the EULA (each host agrees
//! to it on their own computer), and Baleya's own `.baleya` folder, where
//! each computer keeps what it last synced.

use crate::Launcher;
use crate::ids::{Digest, Generation, ManifestId};
use crate::progress::{self, Reporter};
use crate::realm::hostlock::{Beat, HostLock, LockInfo};
use crate::realm::region;
use crate::realm::store::SharedStore;
use crate::realm::trace::{self, About};
use crate::remote::RemoteError;
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha1::Digest as _;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const MANIFESTS: &str = "manifests";
pub const BLOBS: &str = "blobs";
/// Baleya's own folder inside a server folder. Never synced.
pub const LOCAL_DIR: &str = ".baleya";
const STATE_FILE: &str = "sync.json";
const STAGING: &str = "staging";
/// Where each computer keeps packed copies of the regions it last synced.
const SYNCED: &str = "synced";
/// The newest manifest format this Baleya reads. Format 2 adds patches.
const FORMAT: u32 = 2;
/// The most patches on one region before it is stored whole again.
const MAX_PATCHES: usize = 32;

/// One upload or download, boxed so many can run side by side.
type Job<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = Result<T>> + Send + 'a>>;
/// Files moving at once.
const PARALLEL: usize = 6;

/// One snapshot of a realm.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub format: u32,
    pub generation: Generation,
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
    /// For a packed region that was patched since: the file's hash when it
    /// was last stored whole, which names the packed blob.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// For a packed region: changes to apply to the packed blob, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patches: Vec<Patch>,
    /// For a packed region: the packed blob's size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packed: Option<u64>,
}

/// Changed chunks of a region, in the blob `blobs/<sha256>.patch`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Patch {
    pub sha256: String,
    pub size: u64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Encoding {
    /// A region file, packed by [`crate::realm::region`].
    Region,
}

impl FileEntry {
    /// A file stored as it is.
    fn plain(size: u64, sha256: String) -> FileEntry {
        FileEntry {
            size,
            sha256,
            url: None,
            encoding: None,
            base: None,
            patches: Vec::new(),
            packed: None,
        }
    }

    fn blob_path(&self) -> String {
        blob_path(self.base.as_ref().unwrap_or(&self.sha256), self.encoding)
    }

    /// Every blob the file needs.
    fn blob_paths(&self) -> Vec<String> {
        let mut paths = vec![self.blob_path()];
        paths.extend(self.patches.iter().map(|p| patch_path(&p.sha256)));
        paths
    }
}

fn patch_path(sha256: &str) -> String {
    format!("{BLOBS}/{sha256}.patch")
}

/// A packed copy of a region as this computer last synced it, after the
/// file's hash in the manifest. Without it, a changed region uploads whole.
fn synced_path(dir: &Path, path: &str) -> PathBuf {
    let name = hex::encode(&sha2::Sha256::digest(path.as_bytes())[..16]);
    dir.join(LOCAL_DIR).join(SYNCED).join(name)
}

fn save_synced(dir: &Path, path: &str, sha256: &str, packed: &[u8]) -> Result<()> {
    let target = synced_path(dir, path);
    std::fs::create_dir_all(target.parent().unwrap_or(dir))?;
    let tmp = target.with_extension("tmp");
    let mut bytes = sha256.as_bytes().to_vec();
    bytes.extend_from_slice(packed);
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, target)?;
    Ok(())
}

fn load_synced(dir: &Path, path: &str, sha256: &str) -> Option<region::Region> {
    let bytes = std::fs::read(synced_path(dir, path)).ok()?;
    let packed = bytes.strip_prefix(sha256.as_bytes())?;
    region::Region::unpack(packed).ok()
}

fn blob_path(sha256: &str, encoding: Option<Encoding>) -> String {
    match encoding {
        None => format!("{BLOBS}/{sha256}"),
        Some(Encoding::Region) => format!("{BLOBS}/{sha256}.region"),
    }
}

impl Manifest {
    pub fn id(&self) -> ManifestId {
        ManifestId {
            generation: self.generation,
            seq: self.seq,
        }
    }

    pub fn total_size(&self) -> u64 {
        self.files.values().map(|f| f.size).sum()
    }
}

/// The snapshots in the store, oldest first.
async fn manifest_ids(store: &SharedStore) -> Result<Vec<ManifestId>> {
    let mut ids: Vec<ManifestId> = store
        .list(MANIFESTS)
        .await?
        .iter()
        .filter_map(|e| ManifestId::from_file_name(&e.name))
        .collect();
    ids.sort();
    Ok(ids)
}

fn manifest_path(id: ManifestId) -> String {
    format!("{MANIFESTS}/{}", id.file_name())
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
    let path = crate::util::RelPath::new(path)
        .with_context(|| format!("unsafe path in the realm: {path}"))?;
    Ok(path.under(dir))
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
            files.insert(found.path.clone(), (*remote).clone());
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
        let entry = match known.get(hashes.sha256.as_str()) {
            Some(remote) => {
                let _ = std::fs::remove_file(&tmp);
                (*remote).clone()
            }
            None => {
                let target = staging.join(&hashes.sha256);
                std::fs::rename(&tmp, &target)?;
                new.insert(hashes.sha256.clone(), (target, hashes.sha1.clone()));
                FileEntry::plain(hashes.size, hashes.sha256.clone())
            }
        };
        files.insert(found.path.clone(), entry);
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

/// The newest manifest in the store, if any. One that cannot be read is
/// skipped for the one before it, with a warning, so a damaged file never
/// blocks a realm for good. One written by a newer Baleya is never skipped:
/// hosting an older copy would throw away that newer world.
pub async fn latest(store: &SharedStore) -> Result<Option<Manifest>> {
    for id in manifest_ids(store).await?.into_iter().rev() {
        let name = id.file_name();
        let Some(bytes) = store.read(&manifest_path(id)).await? else {
            tracing::warn!("{name} disappeared; using the snapshot before it");
            continue;
        };
        // Check the format first: a newer format may not parse here.
        let format = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|v| v.get("format")?.as_u64());
        if format.is_some_and(|f| f > u64::from(FORMAT)) {
            bail!("this realm was saved by a newer Baleya; update Baleya to host it");
        }
        match serde_json::from_slice::<Manifest>(&bytes) {
            Ok(manifest) => return Ok(Some(manifest)),
            Err(error) => {
                tracing::warn!("{name} is damaged ({error}); using the snapshot before it");
            }
        }
    }
    Ok(None)
}

/// Uploads a staged snapshot and publishes its manifest, as the holder of
/// `lock`. Refuses with [`UploadError::LockLost`] if the lock was taken
/// over. `launcher` lets jars be looked up on Modrinth; without it every new
/// file is uploaded.
pub async fn upload(
    store: &SharedStore,
    lock: &HostLock,
    dir: &Path,
    state: &mut LocalState,
    staged: Staged,
    launcher: Option<&Launcher>,
    reporter: &Reporter,
) -> Result<Uploaded, UploadError> {
    let Staged {
        mut files,
        new,
        staging,
    } = staged;

    // Jars Modrinth hosts are linked, not uploaded.
    let mut links: HashMap<String, String> = HashMap::new();
    if let Some(launcher) = launcher {
        let sha1s: Vec<Digest> = new
            .values()
            .filter_map(|(_, s)| s.as_deref().map(Digest::new))
            .collect();
        if !sha1s.is_empty() {
            match crate::content::modrinth::files_by_sha1(launcher, &sha1s).await {
                Ok(found) => {
                    for (sha256, (_, sha1)) in &new {
                        let file = sha1.as_deref().and_then(|s| found.get(&Digest::new(s)));
                        if let Some(file) = file {
                            links.insert(sha256.clone(), file.url.clone());
                        }
                    }
                }
                Err(error) => tracing::warn!("could not look jars up on Modrinth: {error:#}"),
            }
        }
    }

    // Region files are packed smaller, and patched when only some chunks
    // changed (see `region`). Every region path is handled on its own, since
    // what is already stored depends on the path.
    let mut regions: Vec<(String, PathBuf, Option<FileEntry>)> = Vec::new();
    let mut region_hashes = HashSet::new();
    for (path, file) in &files {
        let Some((copy, _)) = new.get(&file.sha256) else {
            continue;
        };
        if !region::is_region_path(path) {
            continue;
        }
        region_hashes.insert(file.sha256.clone());
        let before = state
            .remote
            .as_ref()
            .and_then(|m| m.files.get(path))
            .filter(|f| f.encoding == Some(Encoding::Region) && f.patches.len() < MAX_PATCHES)
            .cloned();
        regions.push((path.clone(), copy.clone(), before));
    }
    let plain: Vec<(String, PathBuf)> = new
        .iter()
        .filter(|(sha256, _)| !links.contains_key(*sha256) && !region_hashes.contains(*sha256))
        .map(|(sha256, (path, _))| (sha256.clone(), path.clone()))
        .collect();

    let size_of = |path: &Path| std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let total: u64 = plain.iter().map(|(_, p)| size_of(p)).sum::<u64>()
        + regions.iter().map(|(_, p, _)| size_of(p)).sum::<u64>();
    let done = std::sync::atomic::AtomicU64::new(0);
    let sent = std::sync::atomic::AtomicU64::new(0);
    let finished = |size: u64, uploaded: u64| {
        sent.fetch_add(uploaded, std::sync::atomic::Ordering::Relaxed);
        let so_far = done.fetch_add(size, std::sync::atomic::Ordering::Relaxed) + size;
        progress::fraction(reporter, "Uploading the realm", so_far, total);
    };
    let finished = &finished;

    // A region's new entry, and its packed copy to keep once published.
    type Stored = Option<(String, FileEntry, Option<Vec<u8>>)>;
    let mut jobs: Vec<Job<'_, Stored>> = Vec::new();
    for (sha256, path) in plain {
        jobs.push(Box::pin(async move {
            let size = size_of(&path);
            store.upload_new(&blob_path(&sha256, None), &path).await?;
            finished(size, size);
            anyhow::Ok(None)
        }));
    }
    for (path, copy, before) in regions {
        let entry = files[&path].clone();
        jobs.push(Box::pin(async move {
            let size = size_of(&copy);
            let (source, last, folder, name) = (
                copy.clone(),
                before.clone(),
                dir.to_path_buf(),
                path.clone(),
            );
            let work = tokio::task::spawn_blocking(move || {
                let last = last.and_then(|f| {
                    let region = load_synced(&folder, &name, &f.sha256)?;
                    Some((f, region))
                });
                store_region(&source, last)
            })
            .await??;
            let (stored, synced, uploaded) = match work {
                RegionWork::Patch { bytes, synced } => {
                    let Some(before) = before else {
                        bail!("a patch with nothing to patch");
                    };
                    let hash = hex::encode(sha2::Sha256::digest(&bytes));
                    let file = copy.with_extension("patch");
                    std::fs::write(&file, &bytes)?;
                    store.upload_new(&patch_path(&hash), &file).await?;
                    let mut patches = before.patches.clone();
                    patches.push(Patch {
                        sha256: hash,
                        size: bytes.len() as u64,
                    });
                    let stored = FileEntry {
                        encoding: Some(Encoding::Region),
                        base: Some(before.base.clone().unwrap_or(before.sha256.clone())),
                        patches,
                        packed: before.packed,
                        ..entry
                    };
                    (stored, Some(synced), bytes.len() as u64)
                }
                RegionWork::Whole { bytes } => {
                    let file = copy.with_extension("region");
                    std::fs::write(&file, &bytes)?;
                    store
                        .upload_new(&blob_path(&entry.sha256, Some(Encoding::Region)), &file)
                        .await?;
                    let stored = FileEntry {
                        encoding: Some(Encoding::Region),
                        packed: Some(bytes.len() as u64),
                        ..entry
                    };
                    let sent = bytes.len() as u64;
                    (stored, Some(bytes), sent)
                }
                // Not a region file we understand: store it as it is.
                RegionWork::Plain => {
                    store
                        .upload_new(&blob_path(&entry.sha256, None), &copy)
                        .await?;
                    (entry, None, size)
                }
            };
            finished(size, uploaded);
            anyhow::Ok(Some((path, stored, synced)))
        }));
    }
    let mut synced = Vec::new();
    let mut results = futures_util::stream::iter(jobs).buffer_unordered(PARALLEL);
    while let Some(result) = results.next().await {
        if let Some((path, entry, packed)) = result? {
            synced.push((path.clone(), entry.sha256.clone(), packed));
            files.insert(path, entry);
        }
    }
    drop(results);

    for file in files.values_mut() {
        if let Some(url) = links.get(&file.sha256) {
            file.url = Some(url.clone());
        }
    }

    // Publish, only while still the host, with a lease young enough that
    // this lands before anyone else may take over.
    let host = &lock.info().machine;
    let about = About::lock(lock.generation());
    match lock.check().await? {
        Beat::Held => {}
        Beat::Lost(by) => {
            trace::step("Lost", host, about);
            return Err(UploadError::LockLost(by));
        }
        Beat::Expired => {
            trace::step("SelfFence", host, about);
            return Err(UploadError::Expired);
        }
    }
    let generation = lock.generation();
    let mut seq = manifest_ids(store)
        .await?
        .iter()
        .filter(|id| id.generation == generation)
        .map(|id| id.seq)
        .max()
        .unwrap_or(0);
    let manifest = loop {
        seq += 1;
        let manifest = Manifest {
            format: if files.values().any(|f| !f.patches.is_empty()) {
                2
            } else {
                1
            },
            generation,
            seq,
            by: lock.info().name.clone(),
            at: Some(store.now()),
            files: files.clone(),
        };
        let path = manifest_path(manifest.id());
        let about = About {
            snapshot: Some(manifest.id()),
            parent: state.remote.as_ref().map(Manifest::id),
            ..about
        };
        trace::step("Publish", host, about);
        let created = store
            .create_new(
                &path,
                serde_json::to_vec(&manifest).map_err(anyhow::Error::from)?,
            )
            .await;
        match created {
            Ok(true) => {
                trace::step("Published", host, about);
                break manifest;
            }
            // Only this computer numbers snapshots under its lock, so the
            // name is taken only if an earlier try landed after all.
            Ok(false) => trace::step("PublishTaken", host, about),
            Err(error) => {
                trace::step("PublishDropped", host, about);
                return Err(error.into());
            }
        }
    };
    state.remote = Some(manifest.clone());
    state.save(dir)?;
    for (path, sha256, packed) in synced {
        match packed {
            Some(packed) => save_synced(dir, &path, &sha256, &packed)?,
            None => {
                let _ = std::fs::remove_file(synced_path(dir, &path));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&staging);
    Ok(Uploaded {
        manifest,
        sent: sent.into_inner(),
    })
}

/// Why an upload did not publish.
#[derive(Debug)]
pub enum UploadError {
    /// Someone took over hosting, so this copy must not be published. Not
    /// worth retrying: the new host's copy wins.
    LockLost(LockInfo),
    /// The lock could not be confirmed in time, so others may soon take
    /// over: publishing now could land after they have read the realm. Not
    /// worth retrying under this lock; see [`crate::realm::hostlock::retake`].
    Expired,
    /// Anything else: the network, the disk, OneDrive. Worth retrying.
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for UploadError {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LockLost(by) => write!(
                f,
                "{} took over hosting (lock {}), so this copy was not saved",
                by.name, by.generation
            ),
            Self::Expired => write!(
                f,
                "this computer could not reach the realm in time, so this copy was not saved yet"
            ),
            Self::Failed(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for UploadError {}

/// The failure keeps its kind inside: see [`UploadError::worth_retrying`].
impl From<RemoteError> for UploadError {
    fn from(error: RemoteError) -> Self {
        Self::Failed(error.into())
    }
}

impl UploadError {
    /// Whether trying the upload again might work: only when the store
    /// could not be reached. Never after losing the lock, and never for a
    /// refusal or a local failure, such as a full disk.
    pub fn worth_retrying(&self) -> bool {
        matches!(self, Self::Failed(error) if RemoteError::is_worth_retrying(error))
    }
}

/// A published snapshot.
pub struct Uploaded {
    pub manifest: Manifest,
    /// Bytes sent to the store.
    pub sent: u64,
}

/// How to store one changed region.
enum RegionWork {
    /// What changed since the region was last synced, and the whole region
    /// packed, to keep.
    Patch { bytes: Vec<u8>, synced: Vec<u8> },
    /// The whole region, packed.
    Whole { bytes: Vec<u8> },
    /// Not a region file: store it as it is.
    Plain,
}

/// Packs the region file `copy`, or patches the stored copy `last` (with
/// the region as it was then) when the patches stay smaller than the
/// region itself.
fn store_region(copy: &Path, last: Option<(FileEntry, region::Region)>) -> Result<RegionWork> {
    let bytes = std::fs::read(copy)?;
    let region = match region::Region::read(&bytes) {
        Ok(region) => region,
        Err(error) => {
            tracing::debug!("not packing a region file: {error:#}");
            return Ok(RegionWork::Plain);
        }
    };
    if let Some((entry, old)) = last {
        let (patch, _) = region.patch_from(&old)?;
        let patched: u64 = entry.patches.iter().map(|p| p.size).sum();
        if patched + patch.len() as u64 <= entry.packed.unwrap_or(0) {
            return Ok(RegionWork::Patch {
                bytes: patch,
                synced: region.pack()?,
            });
        }
    }
    Ok(RegionWork::Whole {
        bytes: region.pack()?,
    })
}

/// Makes the server folder `dir` match the realm's newest snapshot:
/// downloads what differs and deletes what the snapshot does not have.
/// Returns that snapshot, or `None` for a realm never saved.
pub async fn pull(
    store: &SharedStore,
    dir: &Path,
    launcher: Option<&Launcher>,
    reporter: &Reporter,
) -> Result<Pulled> {
    let Some(manifest) = latest(store).await? else {
        return Ok(Pulled::default());
    };
    std::fs::create_dir_all(dir)?;
    let mut state = LocalState::load(dir);
    // Nobody saved the realm since this computer last did: what is here is
    // the same or newer (changes made after the last upload, before a crash
    // or while not hosting). Keep it; the next save uploads it.
    if state
        .remote
        .as_ref()
        .is_some_and(|r| r.id() == manifest.id())
    {
        return Ok(Pulled {
            manifest: Some(manifest),
            set_aside: None,
        });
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

    // Someone else saved the realm since this computer last did. If this
    // computer also changed it since (it played on while out of touch, say),
    // those changes would be lost below: copy them aside first.
    let changed_here = state.remote.as_ref().is_some_and(|remote| {
        found.len() != remote.files.len()
            || found.iter().any(|(path, here)| {
                remote
                    .files
                    .get(path)
                    .is_none_or(|f| f.sha256 != here.sha256)
            })
    });
    let set_aside = if changed_here {
        Some(self::set_aside(dir)?)
    } else {
        None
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
                let synced = fetch(store, http, &file, &target)
                    .await
                    .with_context(|| format!("could not download {path}"))?;
                if let Some(packed) = synced {
                    save_synced(dir, &path, &file.sha256, &packed)?;
                }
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
    Ok(Pulled {
        manifest: Some(manifest),
        set_aside,
    })
}

/// What [`pull`] did.
#[derive(Default)]
pub struct Pulled {
    /// The realm's newest snapshot, now here. `None` if it has none yet.
    pub manifest: Option<Manifest>,
    /// Where this computer's own, newer changes were copied first.
    pub set_aside: Option<PathBuf>,
}

/// Copies a realm's server folder to a new server folder beside it, without
/// its link to the realm, so a world nobody uploaded is never lost. Returns
/// the copy's folder.
pub fn set_aside(dir: &Path) -> Result<PathBuf> {
    let name = dir
        .file_name()
        .context("the server folder has no name")?
        .to_string_lossy();
    let stamp = jiff::Zoned::now().strftime("%Y-%m-%d-%H%M%S");
    let aside = dir.with_file_name(format!("{name}-unsaved-{stamp}"));
    copy_tree(dir, &aside)?;
    tracing::warn!("copied this computer's newer world to {}", aside.display());
    Ok(aside)
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        if entry.file_name() == LOCAL_DIR {
            continue;
        }
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)
                .with_context(|| format!("could not copy {}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// Downloads one file to `target` and checks its hash. For a region,
/// returns it packed, to keep as the copy last synced.
async fn fetch(
    store: &SharedStore,
    http: Option<&crate::http::Http>,
    file: &FileEntry,
    target: &Path,
) -> Result<Option<Vec<u8>>> {
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    if let (Some(url), Some(http)) = (&file.url, http) {
        let hash = crate::http::Hash::Sha256(crate::ids::Digest::new(&file.sha256));
        match http.download(url, target, Some(&hash), &|_, _| {}).await {
            Ok(()) => return Ok(None),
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
    let mut synced = None;
    match file.encoding {
        None => store.download(&file.blob_path(), &tmp).await?,
        Some(Encoding::Region) => {
            let mut packed = target.as_os_str().to_owned();
            packed.push(".packed.part");
            let packed = PathBuf::from(packed);
            store.download(&file.blob_path(), &packed).await?;
            let mut patches = Vec::new();
            for patch in &file.patches {
                let path = patch_path(&patch.sha256);
                let bytes = store
                    .read(&path)
                    .await?
                    .with_context(|| format!("{path} is missing"))?;
                if hex::encode(sha2::Sha256::digest(&bytes)) != patch.sha256 {
                    bail!("{path} arrived damaged (hash mismatch)");
                }
                patches.push(bytes);
            }
            let (from, to) = (packed.clone(), tmp.clone());
            let unpacked = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                let bytes = std::fs::read(&from)?;
                let mut region = region::Region::unpack(&bytes)?;
                for patch in &patches {
                    region.apply(patch)?;
                }
                std::fs::write(&to, region.write()?)?;
                if patches.is_empty() {
                    Ok(bytes)
                } else {
                    region.pack()
                }
            })
            .await?;
            let _ = std::fs::remove_file(&packed);
            synced = Some(unpacked?);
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
    Ok(synced)
}

/// Deletes old snapshots, keeping the newest `keep`, and blobs no remaining
/// snapshot uses. Blobs younger than an hour stay: a host may be uploading
/// them for a snapshot it has not published yet. Only the holder of the
/// lock may prune, since it alone knows no other host is uploading; a host
/// that lost the lock prunes nothing.
pub async fn prune(lock: &HostLock, keep: usize) -> Result<()> {
    if lock.check().await? != Beat::Held {
        return Ok(());
    }
    let store = lock.store();
    let manifests = manifest_ids(store).await?;
    let cut = manifests.len().saturating_sub(keep);
    for &id in &manifests[..cut] {
        store.delete(&manifest_path(id)).await?;
    }
    let mut used = HashSet::new();
    for &id in &manifests[cut..] {
        let Some(bytes) = store.read(&manifest_path(id)).await? else {
            continue;
        };
        let manifest: Manifest = serde_json::from_slice(&bytes)?;
        for file in manifest.files.values() {
            for path in file.blob_paths() {
                used.insert(path.trim_start_matches("blobs/").to_string());
            }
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
    use crate::realm::hostlock::{self, Me, Take, Timing};
    use crate::realm::store::LocalStore;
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

    async fn host(store: &SharedStore, machine: &str) -> hostlock::Lease {
        let me = Me {
            account: crate::ids::AccountId::new(machine),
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
        let region = crate::realm::region::tests::sample();
        std::fs::create_dir_all(a.path().join("world/region")).unwrap();
        std::fs::write(a.path().join("world/region/r.0.0.mca"), &region).unwrap();
        let lock = host(&store, "a").await;
        let mut state = LocalState::load(a.path());
        let staged = stage(a.path(), &mut state).await.unwrap();
        assert_eq!(staged.files.len(), 4);
        let first = upload(&store, &lock, a.path(), &mut state, staged, None, &quiet)
            .await
            .unwrap();
        assert_eq!(first.manifest.id().file_name(), "000001-00000001.json");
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
        let a_lock = lock.shared();
        lock.release().await.unwrap();

        // B hosts: gets A's server, and loses a stray file of its own.
        write(b.path(), "stray.txt", "stray");
        write(b.path(), "eula.txt", "eula=true");
        let lock_b = host(&store, "b").await;
        let pulled = pull(&store, b.path(), None, &quiet)
            .await
            .unwrap()
            .manifest
            .unwrap();
        assert_eq!(pulled.generation, 1.into());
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
            crate::realm::region::unpack(&crate::realm::region::pack(&back).unwrap())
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
        let refused = upload(&store, &a_lock, a.path(), &mut state, staged, None, &quiet).await;
        match refused {
            Err(UploadError::LockLost(by)) => assert_eq!(by, *lock_b.info()),
            Err(UploadError::Failed(error)) => panic!("refused for the wrong reason: {error:#}"),
            Err(UploadError::Expired) => panic!("refused for the wrong reason: expired"),
            Ok(_) => panic!("a stale host uploaded"),
        }
        assert_eq!(latest(&store).await.unwrap().unwrap().generation, 1.into());

        // A host that lost the lock prunes nothing.
        prune(&a_lock, 0).await.unwrap();
        assert!(latest(&store).await.unwrap().is_some());

        // Pruning keeps what the newest snapshot needs.
        prune(&lock_b, 1).await.unwrap();
        let c = tempfile::tempdir().unwrap();
        pull(&store, c.path(), None, &quiet).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(c.path().join("world/level.dat")).unwrap(),
            "level 2"
        );
    }
    #[tokio::test]
    async fn a_changed_region_uploads_only_its_changed_chunks() {
        use crate::realm::region::{Region, tests::sample_changed};
        let remote = tempfile::tempdir().unwrap();
        let store: SharedStore = Arc::new(LocalStore::new(remote.path()));
        let quiet = progress::silent();
        let path = "world/region/r.0.0.mca";
        let same = |dir: &Path, want: &[u8]| {
            let have = std::fs::read(dir.join(path)).unwrap();
            assert_eq!(Region::read(&have).unwrap(), Region::read(want).unwrap());
        };

        // A stores the region whole.
        let a = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(a.path().join("world/region")).unwrap();
        std::fs::write(a.path().join(path), crate::realm::region::tests::sample()).unwrap();
        let lock = host(&store, "a").await;
        let mut state = LocalState::load(a.path());
        let staged = stage(a.path(), &mut state).await.unwrap();
        let first = upload(&store, &lock, a.path(), &mut state, staged, None, &quiet)
            .await
            .unwrap();
        let whole = first.manifest.files[path].clone();
        assert!(whole.patches.is_empty());
        assert_eq!(whole.packed, Some(first.sent));
        assert_eq!(first.manifest.format, 1);

        // One chunk changes: only a patch goes up.
        std::fs::write(a.path().join(path), sample_changed(1)).unwrap();
        let staged = stage(a.path(), &mut state).await.unwrap();
        let second = upload(&store, &lock, a.path(), &mut state, staged, None, &quiet)
            .await
            .unwrap();
        let patched = &second.manifest.files[path];
        assert_eq!(patched.base.as_ref(), Some(&whole.sha256));
        assert_eq!(patched.patches.len(), 1);
        assert!(
            second.sent < first.sent,
            "{} vs {}",
            second.sent,
            first.sent
        );
        assert_eq!(second.manifest.format, 2);
        lock.release().await.unwrap();

        // B gets the patched region, then patches it again.
        let b = tempfile::tempdir().unwrap();
        let lock = host(&store, "b").await;
        pull(&store, b.path(), None, &quiet).await.unwrap();
        same(b.path(), &sample_changed(1));
        std::fs::write(b.path().join(path), sample_changed(2)).unwrap();
        let mut state = LocalState::load(b.path());
        let staged = stage(b.path(), &mut state).await.unwrap();
        let third = upload(&store, &lock, b.path(), &mut state, staged, None, &quiet)
            .await
            .unwrap();
        assert_eq!(third.manifest.files[path].patches.len(), 2);

        // Pruning keeps the base and both patches.
        prune(&lock, 1).await.unwrap();
        let c = tempfile::tempdir().unwrap();
        pull(&store, c.path(), None, &quiet).await.unwrap();
        same(c.path(), &sample_changed(2));

        // Patches as big as the region itself: store it whole again.
        let big = FileEntry {
            packed: Some(0),
            ..third.manifest.files[path].clone()
        };
        let old = Region::read(&sample_changed(2)).unwrap();
        let copy = c.path().join(path);
        assert!(matches!(
            store_region(&copy, Some((big, old.clone()))).unwrap(),
            RegionWork::Whole { .. }
        ));
        std::fs::write(&copy, sample_changed(3)).unwrap();
        let small = third.manifest.files[path].clone();
        assert!(matches!(
            store_region(&copy, Some((small, old))).unwrap(),
            RegionWork::Patch { .. }
        ));
    }

    #[tokio::test]
    async fn a_damaged_snapshot_falls_back_but_a_newer_one_is_never_skipped() {
        let remote = tempfile::tempdir().unwrap();
        let store: SharedStore = Arc::new(LocalStore::new(remote.path()));
        let manifest = |seq: u64, format: u32| Manifest {
            format,
            generation: 1.into(),
            seq,
            by: "a".into(),
            at: None,
            files: BTreeMap::new(),
        };
        let put = |m: &Manifest| {
            let store = store.clone();
            let (path, bytes) = (manifest_path(m.id()), serde_json::to_vec(m).unwrap());
            async move { assert!(store.create_new(&path, bytes).await.unwrap()) }
        };
        put(&manifest(1, 1)).await;
        store
            .create_new(&manifest_path(manifest(2, 1).id()), b"{damaged".to_vec())
            .await
            .unwrap();
        assert_eq!(latest(&store).await.unwrap().unwrap().seq, 1);

        put(&manifest(3, FORMAT + 1)).await;
        assert!(latest(&store).await.is_err());
    }

    #[test]
    fn only_an_unreachable_store_is_worth_another_upload() {
        let offline: anyhow::Error = RemoteError::Unreachable(anyhow::anyhow!("offline")).into();
        assert!(UploadError::Failed(offline.context("could not upload")).worth_retrying());
        let denied: anyhow::Error = RemoteError::Denied(anyhow::anyhow!("removed")).into();
        assert!(!UploadError::Failed(denied).worth_retrying());
        assert!(!UploadError::Failed(anyhow::anyhow!("disk full")).worth_retrying());
        let by = LockInfo {
            generation: 2.into(),
            account: crate::ids::AccountId::new("b"),
            name: "B".into(),
            machine: "b".into(),
        };
        assert!(!UploadError::LockLost(by).worth_retrying());
    }
}
