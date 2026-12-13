//! Picking up files the user downloaded by hand.
//!
//! Some files only download from a web page (see [`ManualDownload`]). Rather
//! than make the user move each one into the server, Baleya watches their
//! Downloads folder and moves each file into place once it appears. A file
//! counts if it has the expected name, or, when the pack gave its sha1, the
//! same contents under any name (browsers add " (1)" and the like).

use crate::instance::ManualDownload;
use crate::util::safe_join;
use anyhow::{Context, Result};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

/// Files older than this are not hashed when looking for a renamed file.
const RECENT: Duration = Duration::from_secs(24 * 60 * 60);

/// Browsers' names for downloads that are still in progress.
const PARTIAL: [&str; 4] = [".crdownload", ".part", ".download", ".partial"];

/// The user's Downloads folder, if the system has one. Linux systems without
/// a desktop do not name one, so `~/Downloads` is used if it exists.
pub fn downloads_dir() -> Option<PathBuf> {
    let dirs = directories::UserDirs::new()?;
    dirs.download_dir().map(Path::to_path_buf).or_else(|| {
        let fallback = dirs.home_dir().join("Downloads");
        fallback.is_dir().then_some(fallback)
    })
}

/// Moves every pending hand download it finds in `downloads` into
/// `server_dir`. Returns the titles of the files it moved. Blocking: it
/// reads and may hash files.
pub fn collect(
    server_dir: &Path,
    items: &[ManualDownload],
    downloads: &Path,
) -> Result<Vec<String>> {
    let pending: Vec<&ManualDownload> = items.iter().filter(|m| !m.is_done(server_dir)).collect();
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let files = list_files(downloads);
    let mut moved = Vec::new();
    for item in pending {
        let Some(found) = find(item, &files) else {
            continue;
        };
        let dest = safe_join(server_dir, &item.path)
            .with_context(|| format!("unsafe path {}", item.path))?;
        move_file(&found, &dest)
            .with_context(|| format!("could not move {} into the server", found.display()))?;
        tracing::info!("moved {} to {}", found.display(), dest.display());
        moved.push(item.title.clone());
    }
    Ok(moved)
}

struct Candidate {
    path: PathBuf,
    name: String,
    modified: SystemTime,
    len: u64,
}

fn list_files(dir: &Path) -> Vec<Candidate> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            let name = entry.file_name().to_string_lossy().to_string();
            let partial = PARTIAL.iter().any(|ext| name.ends_with(ext));
            (meta.is_file() && !partial).then(|| Candidate {
                path: entry.path(),
                name,
                modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                len: meta.len(),
            })
        })
        .collect()
}

fn find(item: &ManualDownload, files: &[Candidate]) -> Option<PathBuf> {
    let expected = item.sha1.as_deref().map(str::to_ascii_lowercase);
    let matches = |file: &Candidate| match &expected {
        Some(expected) => sha1_of(file).as_deref() == Some(expected.as_str()),
        None => true,
    };
    if let Some(file) = files.iter().find(|f| f.name == item.file_name) {
        if matches(file) {
            return Some(file.path.clone());
        }
        tracing::warn!(
            "{} in Downloads is not the file the pack expects",
            file.name
        );
    }
    // The same contents under another name.
    expected.as_ref()?;
    let extension = Path::new(&item.file_name).extension();
    let now = SystemTime::now();
    files
        .iter()
        .filter(|f| f.name != item.file_name)
        .filter(|f| Path::new(&f.name).extension() == extension)
        .filter(|f| now.duration_since(f.modified).unwrap_or_default() < RECENT)
        .find(|f| matches(f))
        .map(|f| f.path.clone())
}

/// Hashes are kept by path, size and time, so a file is only read once.
type HashKey = (PathBuf, u64, SystemTime);
static HASHES: LazyLock<Mutex<HashMap<HashKey, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn sha1_of(file: &Candidate) -> Option<String> {
    let key = (file.path.clone(), file.len, file.modified);
    if let Some(hash) = HASHES.lock().ok()?.get(&key) {
        return Some(hash.clone());
    }
    let mut reader = std::fs::File::open(&file.path).ok()?;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = reader.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let hash = hex::encode(hasher.finalize());
    HASHES.lock().ok()?.insert(key, hash.clone());
    Some(hash)
}

/// Moves a file, copying it when the two folders are on different drives.
fn move_file(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to)?;
    std::fs::remove_file(from)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, sha1: Option<&str>) -> ManualDownload {
        ManualDownload {
            title: name.into(),
            file_name: name.into(),
            page_url: "https://example.com".into(),
            path: format!("mods/{name}"),
            sha1: sha1.map(str::to_string),
        }
    }

    fn sha1_hex(bytes: &[u8]) -> String {
        hex::encode(Sha1::digest(bytes))
    }

    #[test]
    fn moves_by_name_and_by_hash() {
        let downloads = tempfile::tempdir().unwrap();
        let server = tempfile::tempdir().unwrap();
        std::fs::write(downloads.path().join("a.jar"), b"aaa").unwrap();
        // Saved twice, so the browser renamed it.
        std::fs::write(downloads.path().join("b (1).jar"), b"bbb").unwrap();
        // Same name, wrong contents: left alone.
        std::fs::write(downloads.path().join("c.jar"), b"not c").unwrap();
        // Still downloading.
        std::fs::write(downloads.path().join("d.jar.crdownload"), b"ddd").unwrap();
        let items = [
            item("a.jar", None),
            item("b.jar", Some(&sha1_hex(b"bbb"))),
            item("c.jar", Some(&sha1_hex(b"ccc"))),
            item("d.jar", None),
        ];
        let moved = collect(server.path(), &items, downloads.path()).unwrap();
        assert_eq!(moved, ["a.jar", "b.jar"]);
        assert_eq!(
            std::fs::read(server.path().join("mods/b.jar")).unwrap(),
            b"bbb"
        );
        assert!(server.path().join("mods/a.jar").exists());
        assert!(!server.path().join("mods/c.jar").exists());
        assert!(downloads.path().join("c.jar").exists());
        // Nothing left to do the second time.
        assert!(
            collect(server.path(), &items, downloads.path())
                .unwrap()
                .is_empty()
        );
    }
}
