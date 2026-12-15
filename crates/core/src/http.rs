use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use sha1::Digest as _;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

pub const APP_NAME: &str = "baleya";
pub const APP_CONTACT: &str = "github.com/windtf/baleya";

pub use crate::ids::Digest;

/// A way of hashing a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algorithm {
    Md5,
    Sha1,
    Sha256,
    Sha512,
}

impl Algorithm {
    fn hasher(self) -> Hasher {
        match self {
            Algorithm::Md5 => Hasher::Md5(md5::Md5::new()),
            Algorithm::Sha1 => Hasher::Sha1(sha1::Sha1::new()),
            Algorithm::Sha256 => Hasher::Sha256(sha2::Sha256::new()),
            Algorithm::Sha512 => Hasher::Sha512(sha2::Sha512::new()),
        }
    }
}

/// An expected file hash, used to verify downloads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hash {
    Md5(Digest),
    Sha1(Digest),
    Sha256(Digest),
    Sha512(Digest),
}

impl Hash {
    fn algorithm(&self) -> Algorithm {
        match self {
            Hash::Md5(_) => Algorithm::Md5,
            Hash::Sha1(_) => Algorithm::Sha1,
            Hash::Sha256(_) => Algorithm::Sha256,
            Hash::Sha512(_) => Algorithm::Sha512,
        }
    }

    fn expected(&self) -> &Digest {
        match self {
            Hash::Md5(h) | Hash::Sha1(h) | Hash::Sha256(h) | Hash::Sha512(h) => h,
        }
    }
}

enum Hasher {
    Md5(md5::Md5),
    Sha1(sha1::Sha1),
    Sha256(sha2::Sha256),
    Sha512(sha2::Sha512),
}

impl Hasher {
    fn update(&mut self, data: &[u8]) {
        match self {
            Hasher::Md5(h) => h.update(data),
            Hasher::Sha1(h) => h.update(data),
            Hasher::Sha256(h) => h.update(data),
            Hasher::Sha512(h) => h.update(data),
        }
    }

    fn finish(self) -> Digest {
        match self {
            Hasher::Md5(h) => Digest::of_bytes(&h.finalize()),
            Hasher::Sha1(h) => Digest::of_bytes(&h.finalize()),
            Hasher::Sha256(h) => Digest::of_bytes(&h.finalize()),
            Hasher::Sha512(h) => Digest::of_bytes(&h.finalize()),
        }
    }
}

/// Hashes a file on disk. Runs on a blocking thread.
pub async fn hash_file(path: &Path, algorithm: Algorithm) -> Result<Digest> {
    let path = path.to_path_buf();
    let mut hasher = algorithm.hasher();
    tokio::task::spawn_blocking(move || -> Result<Digest> {
        use std::io::Read;
        let mut file = std::fs::File::open(&path)?;
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hasher.finish())
    })
    .await?
}

/// True when `path` exists and matches `hash`.
pub async fn file_matches(path: &Path, hash: &Hash) -> bool {
    match hash_file(path, hash.algorithm()).await {
        Ok(actual) => &actual == hash.expected(),
        Err(_) => false,
    }
}

#[derive(Clone)]
pub struct Http {
    client: reqwest::Client,
}

impl Http {
    pub fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(format!(
                "{APP_NAME}/{} ({APP_CONTACT})",
                env!("CARGO_PKG_VERSION")
            ))
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self { client })
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub async fn json<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        let response = self.get(url).await?;
        response
            .json()
            .await
            .with_context(|| format!("unexpected response from {url}"))
    }

    pub async fn text(&self, url: &str) -> Result<String> {
        Ok(self.get(url).await?.text().await?)
    }

    async fn get(&self, url: &str) -> Result<reqwest::Response> {
        let response = self
            .client
            .get(url)
            .send()
            .await
            .with_context(|| format!("could not reach {url}"))?;
        let status = response.status();
        if !status.is_success() {
            bail!("{url} returned HTTP {status}");
        }
        Ok(response)
    }

    /// Downloads `url` to `dest`, verifying `hash` when given.
    ///
    /// Skips the download when `dest` already exists with the right hash.
    /// Writes to a `.part` file first, so a failed download never leaves a
    /// truncated file at `dest`. Retries network failures twice.
    pub async fn download(
        &self,
        url: &str,
        dest: &Path,
        hash: Option<&Hash>,
        on_progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> Result<()> {
        if let Some(hash) = hash
            && file_matches(dest, hash).await
        {
            return Ok(());
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut last_error = None;
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
            }
            match self.download_once(url, dest, hash, on_progress).await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    tracing::warn!(
                        "download of {url} failed (attempt {}): {error:#}",
                        attempt + 1
                    );
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap())
    }

    async fn download_once(
        &self,
        url: &str,
        dest: &Path,
        hash: Option<&Hash>,
        on_progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> Result<()> {
        let mut response = self.get(url).await?;
        let total = response.content_length();
        let part = part_path(dest);
        let mut file = tokio::fs::File::create(&part).await?;
        let mut hasher = hash.map(|h| h.algorithm().hasher());
        let mut done = 0u64;
        while let Some(chunk) = response.chunk().await? {
            file.write_all(&chunk).await?;
            if let Some(h) = hasher.as_mut() {
                h.update(&chunk);
            }
            done += chunk.len() as u64;
            on_progress(done, total);
        }
        file.flush().await?;
        drop(file);
        if let (Some(hash), Some(hasher)) = (hash, hasher) {
            let actual = hasher.finish();
            if &actual != hash.expected() {
                let _ = tokio::fs::remove_file(&part).await;
                bail!(
                    "{url} failed its hash check (expected {}, got {actual})",
                    hash.expected()
                );
            }
        }
        tokio::fs::rename(&part, dest).await?;
        Ok(())
    }
}

fn part_path(dest: &Path) -> std::path::PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    dest.with_file_name(name)
}
