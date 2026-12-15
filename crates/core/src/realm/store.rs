//! Where a realm's files live, behind one small interface.
//!
//! Sync and the host lock talk to a [`Store`], never to OneDrive directly, so
//! a realm can later move to other storage (Cloudflare R2, say) by adding one
//! more implementation. Paths are relative to the realm's folder and use `/`,
//! such as `locks/000043.json`.
//!
//! Two implementations:
//! - [`OneDriveStore`]: a realm folder in someone's OneDrive.
//! - [`LocalStore`]: a folder on disk, for tests.

use crate::microsoft::onedrive::{Drive, ItemRef};
use crate::remote::RemoteError;
use anyhow::Context;
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Every store call says what kind of failure it met, so callers know
/// whether trying again could help; see [`RemoteError`].
pub type Result<T, E = RemoteError> = std::result::Result<T, E>;

/// A file or folder in a store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub size: u64,
    /// When it last changed, on the store's clock.
    pub modified: jiff::Timestamp,
    pub folder: bool,
    /// The account that created it, if the store records one. OneDrive
    /// does, and a client cannot fake it.
    pub author: Option<Author>,
}

/// An account, as the store knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Author {
    pub id: String,
    pub name: String,
}

fn author(item: &crate::microsoft::onedrive::Item) -> Option<Author> {
    let user = item.created_by.as_ref()?.user.as_ref()?;
    Some(Author {
        id: user.id.clone()?,
        name: user.display_name.clone().unwrap_or_default(),
    })
}

/// A realm's storage.
#[async_trait]
pub trait Store: Send + Sync {
    /// The time now, on the store's clock. Lock staleness is judged on this
    /// clock alone, so a wrong clock on a player's computer cannot break it.
    fn now(&self) -> jiff::Timestamp;

    /// What is in the folder `dir` ("" for the realm itself). A folder that
    /// does not exist is empty.
    async fn list(&self, dir: &str) -> Result<Vec<Entry>>;

    /// The file at `path`, if there is one.
    async fn stat(&self, path: &str) -> Result<Option<Entry>>;

    /// A small file's contents, if it exists.
    async fn read(&self, path: &str) -> Result<Option<Vec<u8>>>;

    /// Creates the file only if it does not exist yet; false means it
    /// already did. Atomic: of many writers racing to create one path,
    /// exactly one succeeds.
    async fn create_new(&self, path: &str, bytes: Vec<u8>) -> Result<bool>;

    /// Writes a small file, replacing it. Not safe against a second writer
    /// of the same path: only use it for files one computer owns.
    async fn put(&self, path: &str, bytes: Vec<u8>) -> Result<()>;

    /// Uploads a file of any size, only if `path` does not exist yet; false
    /// means it already did. Readers never see a half-written file.
    async fn upload_new(&self, path: &str, file: &Path) -> Result<bool>;

    /// Downloads a file of any size to `to`, replacing it.
    async fn download(&self, path: &str, to: &Path) -> Result<()>;

    /// Deletes a file. Already gone is fine.
    async fn delete(&self, path: &str) -> Result<()>;
}

pub type SharedStore = Arc<dyn Store>;

/// A realm folder in OneDrive.
#[derive(Clone)]
pub struct OneDriveStore {
    drive: Drive,
    root: ItemRef,
}

impl OneDriveStore {
    pub fn new(drive: Drive, root: ItemRef) -> Self {
        Self { drive, root }
    }

    pub fn drive(&self) -> &Drive {
        &self.drive
    }

    pub fn root(&self) -> &ItemRef {
        &self.root
    }
}

#[async_trait]
impl Store for OneDriveStore {
    fn now(&self) -> jiff::Timestamp {
        self.drive.server_now()
    }

    async fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        Ok(self
            .drive
            .list_path(&self.root, dir)
            .await?
            .into_iter()
            .map(|item| Entry {
                author: author(&item),
                folder: item.is_folder(),
                name: item.name,
                size: item.size,
                modified: item.last_modified_date_time,
            })
            .collect())
    }

    async fn stat(&self, path: &str) -> Result<Option<Entry>> {
        Ok(self
            .drive
            .at_path(&self.root, path)
            .await?
            .map(|item| Entry {
                author: author(&item),
                folder: item.is_folder(),
                name: item.name,
                size: item.size,
                modified: item.last_modified_date_time,
            }))
    }

    async fn read(&self, path: &str) -> Result<Option<Vec<u8>>> {
        match self.drive.at_path(&self.root, path).await? {
            Some(item) => Ok(Some(self.drive.download(&item).await?)),
            None => Ok(None),
        }
    }

    async fn create_new(&self, path: &str, bytes: Vec<u8>) -> Result<bool> {
        Ok(self
            .drive
            .create_new_at(&self.root, path, bytes)
            .await?
            .is_some())
    }

    async fn put(&self, path: &str, bytes: Vec<u8>) -> Result<()> {
        self.drive.put_at(&self.root, path, bytes).await?;
        Ok(())
    }

    async fn upload_new(&self, path: &str, file: &Path) -> Result<bool> {
        self.drive.upload_new_at(&self.root, path, file).await
    }

    async fn download(&self, path: &str, to: &Path) -> Result<()> {
        let item = self
            .drive
            .at_path(&self.root, path)
            .await?
            .with_context(|| format!("{path} is missing from the realm"))?;
        self.drive.download_to(&item, to).await
    }

    async fn delete(&self, path: &str) -> Result<()> {
        if let Some(item) = self.drive.at_path(&self.root, path).await?
            && let Some(at) = item.at()
        {
            self.drive.delete(&at).await?;
        }
        Ok(())
    }
}

/// A realm in a folder on disk. For tests, and for trying sync without an
/// account.
#[derive(Clone)]
pub struct LocalStore {
    root: PathBuf,
}

impl LocalStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn path(&self, path: &str) -> PathBuf {
        let mut full = self.root.clone();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            full.push(part);
        }
        full
    }
}

fn entry(name: String, meta: &std::fs::Metadata) -> Entry {
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| jiff::Timestamp::try_from(t).ok())
        .unwrap_or_else(jiff::Timestamp::now);
    Entry {
        name,
        size: if meta.is_dir() { 0 } else { meta.len() },
        modified,
        folder: meta.is_dir(),
        author: None,
    }
}

/// Writes through a temporary file, so readers never see half a file.
fn write_whole(to: &Path, write: impl FnOnce(&Path) -> std::io::Result<()>) -> Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = to.as_os_str().to_owned();
    tmp.push(format!(".part-{}", crate::util::random_hex(4)));
    let tmp = PathBuf::from(tmp);
    write(&tmp).with_context(|| format!("could not write {}", tmp.display()))?;
    std::fs::rename(&tmp, to).with_context(|| format!("could not write {}", to.display()))?;
    Ok(())
}

/// Creates `to` from a temporary file, failing if it exists. Hard links
/// make this atomic: linking to an existing name fails.
fn create_whole(to: &Path, write: impl FnOnce(&Path) -> std::io::Result<()>) -> Result<bool> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = to.as_os_str().to_owned();
    tmp.push(format!(".part-{}", crate::util::random_hex(4)));
    let tmp = PathBuf::from(tmp);
    write(&tmp).with_context(|| format!("could not write {}", tmp.display()))?;
    let linked = std::fs::hard_link(&tmp, to);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(anyhow::Error::new(e)
            .context(format!("could not write {}", to.display()))
            .into()),
    }
}

#[async_trait]
impl Store for LocalStore {
    fn now(&self) -> jiff::Timestamp {
        jiff::Timestamp::now()
    }

    async fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        let Ok(read) = std::fs::read_dir(self.path(dir)) else {
            return Ok(Vec::new());
        };
        let mut entries = Vec::new();
        for item in read.flatten() {
            let name = item.file_name().to_string_lossy().to_string();
            if name.contains(".part-") {
                continue;
            }
            if let Ok(meta) = item.metadata() {
                entries.push(entry(name, &meta));
            }
        }
        Ok(entries)
    }

    async fn stat(&self, path: &str) -> Result<Option<Entry>> {
        let full = self.path(path);
        Ok(std::fs::metadata(&full).ok().map(|meta| {
            let name = full
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            entry(name, &meta)
        }))
    }

    async fn read(&self, path: &str) -> Result<Option<Vec<u8>>> {
        match std::fs::read(self.path(path)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn create_new(&self, path: &str, bytes: Vec<u8>) -> Result<bool> {
        create_whole(&self.path(path), |tmp| std::fs::write(tmp, &bytes))
    }

    async fn put(&self, path: &str, bytes: Vec<u8>) -> Result<()> {
        write_whole(&self.path(path), |tmp| std::fs::write(tmp, &bytes))
    }

    async fn upload_new(&self, path: &str, file: &Path) -> Result<bool> {
        create_whole(&self.path(path), |tmp| std::fs::copy(file, tmp).map(|_| ()))
    }

    async fn download(&self, path: &str, to: &Path) -> Result<()> {
        let from = self.path(path);
        write_whole(to, |tmp| std::fs::copy(&from, tmp).map(|_| ()))
    }

    async fn delete(&self, path: &str) -> Result<()> {
        match std::fs::remove_file(self.path(path)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_store_creates_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::new(dir.path());
        assert!(store.list("locks").await.unwrap().is_empty());
        assert!(
            store
                .create_new("locks/1.json", b"a".to_vec())
                .await
                .unwrap()
        );
        assert!(
            !store
                .create_new("locks/1.json", b"b".to_vec())
                .await
                .unwrap()
        );
        assert_eq!(store.read("locks/1.json").await.unwrap().unwrap(), b"a");
        store.put("locks/1.json", b"c".to_vec()).await.unwrap();
        assert_eq!(store.read("locks/1.json").await.unwrap().unwrap(), b"c");
        let names: Vec<_> = store
            .list("locks")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, vec!["1.json"]);
        store.delete("locks/1.json").await.unwrap();
        store.delete("locks/1.json").await.unwrap();
        assert!(store.read("locks/1.json").await.unwrap().is_none());
    }
}
