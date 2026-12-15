use crate::remote::RemoteError;
use crate::util::Retry;
use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use sha1::Digest as _;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// Tries at a download: three, half a second and then a second apart.
const DOWNLOAD: Retry = Retry::doubling(3, Duration::from_millis(500));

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

    async fn get(&self, url: &str) -> Result<reqwest::Response, RemoteError> {
        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| RemoteError::unreachable(e, &format!("could not reach {url}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(RemoteError::from_status(
                status,
                format!("{url} returned HTTP {status}"),
            ));
        }
        Ok(response)
    }

    /// Downloads `url` to `dest`, verifying `hash` when given.
    ///
    /// Skips the download when `dest` already exists with the right hash.
    /// Writes to a `.part` file first, so a failed download never leaves a
    /// truncated file at `dest`. Tries up to three times, but only while
    /// the server is out of reach or the file arrives damaged: a missing
    /// file or a full disk is reported at once.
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
        let mut failed = 0;
        loop {
            let error = match self.download_once(url, dest, hash, on_progress).await {
                Ok(()) => return Ok(()),
                Err(error) => error,
            };
            failed += 1;
            match DOWNLOAD.after(failed).filter(|_| error.worth_retrying()) {
                Some(wait) => {
                    tracing::warn!("download of {url} failed (try {failed}): {error}");
                    tokio::time::sleep(wait).await;
                }
                None => return Err(error.into()),
            }
        }
    }

    async fn download_once(
        &self,
        url: &str,
        dest: &Path,
        hash: Option<&Hash>,
        on_progress: &(dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> Result<(), RemoteError> {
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
                // Most likely damaged on the way: worth another try.
                return Err(RemoteError::Unreachable(anyhow::anyhow!(
                    "{url} failed its hash check (expected {}, got {actual})",
                    hash.expected()
                )));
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncReadExt;

    /// A web server on this computer that answers every request with
    /// `status`, and counts the requests.
    async fn server(status: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file.jar", listener.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let counted = count.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                let mut request = [0u8; 1024];
                let _ = socket.read(&mut request).await;
                let reply =
                    format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        (url, count)
    }

    #[tokio::test]
    async fn downloads_retry_only_what_could_work_next_time() {
        // reqwest would send local requests through a configured proxy.
        let http = Http {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
        };
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("file.jar");

        let (missing, asked) = server("404 Not Found").await;
        assert!(
            http.download(&missing, &dest, None, &|_, _| {})
                .await
                .is_err()
        );
        assert_eq!(
            asked.load(Ordering::SeqCst),
            1,
            "a missing file is asked for once"
        );

        let (busy, asked) = server("503 Service Unavailable").await;
        let error = http
            .download(&busy, &dest, None, &|_, _| {})
            .await
            .unwrap_err();
        assert_eq!(
            asked.load(Ordering::SeqCst),
            3,
            "a busy server is tried three times"
        );
        assert!(RemoteError::is_worth_retrying(&error));
    }
}
