//! The parts of OneDrive (through Microsoft Graph) that realms use.
//!
//! Folders are addressed by drive and item ID, which works the same for a
//! realm in your own OneDrive and one a friend shared with you.

use crate::microsoft::account::Account;
use crate::remote::RemoteError;
use crate::util::Retry;
use anyhow::{Context, anyhow};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Every OneDrive call says what kind of failure it met; see [`RemoteError`].
type Result<T, E = RemoteError> = std::result::Result<T, E>;

const GRAPH: &str = "https://graph.microsoft.com/v1.0";
/// Tries while OneDrive is busy or a transfer breaks: six in all, 1, 2, 4,
/// 8 and 16 seconds apart.
const BUSY: Retry = Retry::doubling(6, Duration::from_secs(1));

/// Characters left as they are in a path segment.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// A file or folder.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub size: u64,
    pub last_modified_date_time: jiff::Timestamp,
    pub parent_reference: Option<ParentRef>,
    pub folder: Option<serde_json::Value>,
    /// The account that created the item, as OneDrive recorded it.
    #[serde(default)]
    pub created_by: Option<IdentitySet>,
    /// Set on items in "Shared with me": where the item really lives.
    pub remote_item: Option<RemoteItem>,
    /// A short-lived, pre-signed link. Never send the token to it.
    #[serde(rename = "@microsoft.graph.downloadUrl")]
    pub download_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParentRef {
    pub drive_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteItem {
    pub id: String,
    pub parent_reference: Option<ParentRef>,
    pub folder: Option<serde_json::Value>,
    pub shared: Option<Shared>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Shared {
    pub owner: Option<IdentitySet>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct IdentitySet {
    pub user: Option<Identity>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub id: Option<String>,
    pub display_name: Option<String>,
    pub email: Option<String>,
}

/// Where an item lives: its drive and its ID in that drive.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ItemRef {
    pub drive: String,
    pub item: String,
}

impl Item {
    /// Where this item lives. For a "Shared with me" entry, the original.
    pub fn at(&self) -> Option<ItemRef> {
        if let Some(remote) = &self.remote_item {
            let drive = remote.parent_reference.as_ref()?.drive_id.clone()?;
            return Some(ItemRef {
                drive,
                item: remote.id.clone(),
            });
        }
        let drive = self.parent_reference.as_ref()?.drive_id.clone()?;
        Some(ItemRef {
            drive,
            item: self.id.clone(),
        })
    }

    /// Who created the item: for a realm folder, its owner.
    pub fn creator_name(&self) -> Option<String> {
        self.created_by
            .as_ref()?
            .user
            .as_ref()?
            .display_name
            .clone()
    }

    pub fn is_folder(&self) -> bool {
        self.folder.is_some()
            || self
                .remote_item
                .as_ref()
                .is_some_and(|r| r.folder.is_some())
    }
}

/// OneDrive, as the signed-in user.
#[derive(Clone)]
pub struct Drive {
    account: Arc<Account>,
    http: reqwest::Client,
    /// OneDrive's clock, from the last response's `Date` header, and when
    /// we read it. Lock staleness is judged on OneDrive's clock alone, so a
    /// wrong clock on a player's computer cannot break it.
    clock: Arc<Mutex<Option<(jiff::Timestamp, Instant)>>>,
}

impl Drive {
    pub fn new(account: Arc<Account>) -> Self {
        Self {
            account,
            http: reqwest::Client::builder()
                .user_agent(format!(
                    "{}/{}",
                    crate::http::APP_NAME,
                    env!("CARGO_PKG_VERSION")
                ))
                .connect_timeout(Duration::from_secs(20))
                .timeout(Duration::from_secs(120))
                .build()
                .expect("TLS backend available"),
            clock: Arc::default(),
        }
    }

    pub fn account(&self) -> &Account {
        &self.account
    }

    /// The time now on OneDrive's clock (this computer's, until OneDrive
    /// has answered once).
    pub fn server_now(&self) -> jiff::Timestamp {
        match *self.clock.lock().unwrap_or_else(|e| e.into_inner()) {
            Some((at, read)) => at
                .checked_add(jiff::SignedDuration::try_from(read.elapsed()).unwrap_or_default())
                .unwrap_or(at),
            None => jiff::Timestamp::now(),
        }
    }

    /// Sends a Graph request, retrying while OneDrive is busy or out of
    /// reach. Returns the response whatever its status.
    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<(&'static str, Vec<u8>)>,
    ) -> Result<reqwest::Response> {
        let url = if path.starts_with("https://") {
            path.to_string()
        } else {
            format!("{GRAPH}{path}")
        };
        let mut failed = 0;
        loop {
            let sent = self.send_once(&method, &url, &body).await;
            // OneDrive may say how long to wait.
            let asked = match &sent {
                Ok(response) if is_busy(response.status()) => response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .map(Duration::from_secs),
                Err(error) if error.worth_retrying() => None,
                _ => return sent,
            };
            failed += 1;
            let Some(wait) = BUSY.after(failed) else {
                return sent;
            };
            tokio::time::sleep(asked.unwrap_or(wait).min(Duration::from_secs(60))).await;
        }
    }

    async fn send_once(
        &self,
        method: &Method,
        url: &str,
        body: &Option<(&'static str, Vec<u8>)>,
    ) -> Result<reqwest::Response> {
        let token = self.account.access_token().await?;
        let mut request = self.http.request(method.clone(), url).bearer_auth(token);
        if let Some((content_type, bytes)) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, *content_type)
                .body(bytes.clone());
        }
        let response = request
            .send()
            .await
            .map_err(|e| RemoteError::unreachable(e, "could not reach OneDrive"))?;
        self.read_clock(&response);
        Ok(response)
    }

    fn read_clock(&self, response: &reqwest::Response) {
        let date = response
            .headers()
            .get(reqwest::header::DATE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| jiff::fmt::rfc2822::parse(v).ok());
        if let Some(date) = date {
            *self.clock.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((date.timestamp(), Instant::now()));
        }
    }

    async fn json<T: serde::de::DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<(&'static str, Vec<u8>)>,
    ) -> Result<T> {
        let response = self.send(method, path, body).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(graph_error(status, response).await);
        }
        Ok(response.json().await?)
    }

    /// Baleya's app folder in your OneDrive (`Apps/Baleya`), where your
    /// realms live. OneDrive creates it on first use.
    pub async fn app_folder(&self) -> Result<Item> {
        self.json(Method::GET, "/me/drive/special/approot", None)
            .await
    }

    /// The item at `at`.
    pub async fn item(&self, at: &ItemRef) -> Result<Item> {
        self.json(
            Method::GET,
            &format!("/drives/{}/items/{}", at.drive, at.item),
            None,
        )
        .await
    }

    /// The item at `at`, or `None` if it is gone or you may no longer see it.
    pub async fn item_if_reachable(&self, at: &ItemRef) -> Result<Option<Item>> {
        let response = self
            .send(
                Method::GET,
                &format!("/drives/{}/items/{}", at.drive, at.item),
                None,
            )
            .await?;
        match response.status() {
            StatusCode::NOT_FOUND | StatusCode::FORBIDDEN => Ok(None),
            s if s.is_success() => Ok(Some(response.json().await?)),
            s => Err(graph_error(s, response).await),
        }
    }

    /// The child `name` of `folder`, if there is one.
    pub async fn child(&self, folder: &ItemRef, name: &str) -> Result<Option<Item>> {
        let response = self
            .send(Method::GET, &child_path(folder, name, ""), None)
            .await?;
        match response.status() {
            StatusCode::NOT_FOUND => Ok(None),
            s if s.is_success() => Ok(Some(response.json().await?)),
            s => Err(graph_error(s, response).await),
        }
    }

    /// Everything in `folder`.
    pub async fn list(&self, folder: &ItemRef) -> Result<Vec<Item>> {
        self.list_url(&format!(
            "/drives/{}/items/{}/children?$top=1000",
            folder.drive, folder.item
        ))
        .await
    }

    async fn list_url(&self, first: &str) -> Result<Vec<Item>> {
        #[derive(Deserialize)]
        struct Page {
            value: Vec<Item>,
            #[serde(rename = "@odata.nextLink")]
            next: Option<String>,
        }
        let mut items = Vec::new();
        let mut next = Some(first.to_string());
        while let Some(url) = next {
            let page: Page = self.json(Method::GET, &url, None).await?;
            items.extend(page.value);
            next = page.next;
        }
        Ok(items)
    }

    /// The folder `name` in `parent`, created if missing. Never replaces an
    /// existing folder (replacing would delete its contents).
    pub async fn folder(&self, parent: &ItemRef, name: &str) -> Result<Item> {
        if let Some(found) = self.child(parent, name).await? {
            return Ok(found);
        }
        let body = serde_json::json!({
            "name": name, "folder": {}, "@microsoft.graph.conflictBehavior": "fail"
        });
        let response = self
            .send(
                Method::POST,
                &format!("/drives/{}/items/{}/children", parent.drive, parent.item),
                Some(("application/json", serde_json::to_vec(&body)?)),
            )
            .await?;
        match response.status() {
            s if s.is_success() => Ok(response.json().await?),
            // Someone made it a moment ago.
            StatusCode::CONFLICT => self.child(parent, name).await?.ok_or_else(|| {
                RemoteError::Failed(anyhow!("OneDrive says {name} exists but cannot find it"))
            }),
            s => Err(graph_error(s, response).await),
        }
    }

    /// Creates the file `name` in `folder` only if it does not exist yet.
    /// `None` means it already existed. This is atomic: of many computers
    /// racing to create one name, exactly one succeeds (tested).
    pub async fn create_new(
        &self,
        folder: &ItemRef,
        name: &str,
        bytes: Vec<u8>,
    ) -> Result<Option<Item>> {
        let path = child_path(
            folder,
            name,
            ":/content?@microsoft.graph.conflictBehavior=fail",
        );
        let response = self
            .send(
                Method::PUT,
                &path,
                Some(("application/octet-stream", bytes)),
            )
            .await?;
        match response.status() {
            s if s.is_success() => Ok(Some(response.json().await?)),
            StatusCode::CONFLICT => Ok(None),
            s => Err(graph_error(s, response).await),
        }
    }

    /// Writes the file `name` in `folder`, replacing it. Small files only
    /// (up to 4 MB); not safe against another writer of the same file.
    pub async fn put(&self, folder: &ItemRef, name: &str, bytes: Vec<u8>) -> Result<Item> {
        let path = child_path(
            folder,
            name,
            ":/content?@microsoft.graph.conflictBehavior=replace",
        );
        self.json(
            Method::PUT,
            &path,
            Some(("application/octet-stream", bytes)),
        )
        .await
    }

    /// The contents of a file.
    pub async fn download(&self, file: &Item) -> Result<Vec<u8>> {
        let url = match &file.download_url {
            Some(url) => url.clone(),
            None => {
                let at = file.at().context("the file has no address")?;
                self.item(&at)
                    .await?
                    .download_url
                    .context("OneDrive gave no download link")?
            }
        };
        // Pre-signed: no token, which would make it fail.
        let response = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| RemoteError::unreachable(e, "could not reach OneDrive"))?;
        if !response.status().is_success() {
            let status = response.status();
            return Err(RemoteError::from_status(
                status,
                format!("could not download {}: {status}", file.name),
            ));
        }
        Ok(response.bytes().await?.to_vec())
    }

    /// Deletes an item. Already gone is fine.
    pub async fn delete(&self, at: &ItemRef) -> Result<()> {
        let response = self
            .send(
                Method::DELETE,
                &format!("/drives/{}/items/{}", at.drive, at.item),
                None,
            )
            .await?;
        match response.status() {
            s if s.is_success() || s == StatusCode::NOT_FOUND => Ok(()),
            s => Err(graph_error(s, response).await),
        }
    }

    // Paths under a folder, such as `locks/000001.json`: what realm storage
    // uses. OneDrive makes missing parent folders when a file is written.

    /// The item at `path` under `root`, if there is one.
    pub async fn at_path(&self, root: &ItemRef, path: &str) -> Result<Option<Item>> {
        if path.is_empty() {
            return Ok(Some(self.item(root).await?));
        }
        let response = self
            .send(Method::GET, &child_path(root, path, ""), None)
            .await?;
        match response.status() {
            StatusCode::NOT_FOUND => Ok(None),
            s if s.is_success() => Ok(Some(response.json().await?)),
            s => Err(graph_error(s, response).await),
        }
    }

    /// Everything in the folder `path` under `root`; nothing if it is missing.
    pub async fn list_path(&self, root: &ItemRef, path: &str) -> Result<Vec<Item>> {
        if path.is_empty() {
            return self.list(root).await;
        }
        let first = format!(
            "{}:/children?$top=1000",
            child_path(root, path, "").trim_end_matches(':')
        );
        let response = self.send(Method::GET, &first, None).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        if !response.status().is_success() {
            let status = response.status();
            return Err(graph_error(status, response).await);
        }
        #[derive(Deserialize)]
        struct Page {
            value: Vec<Item>,
            #[serde(rename = "@odata.nextLink")]
            next: Option<String>,
        }
        let page: Page = response
            .json()
            .await
            .context("unexpected answer from OneDrive")?;
        let mut items = page.value;
        if let Some(next) = page.next {
            items.extend(self.list_url(&next).await?);
        }
        Ok(items)
    }

    /// [`Drive::create_new`] for a path under `root`.
    pub async fn create_new_at(
        &self,
        root: &ItemRef,
        path: &str,
        bytes: Vec<u8>,
    ) -> Result<Option<Item>> {
        let path = child_path(
            root,
            path,
            ":/content?@microsoft.graph.conflictBehavior=fail",
        );
        let response = self
            .send(
                Method::PUT,
                &path,
                Some(("application/octet-stream", bytes)),
            )
            .await?;
        match response.status() {
            s if s.is_success() => Ok(Some(response.json().await?)),
            StatusCode::CONFLICT => Ok(None),
            s => Err(graph_error(s, response).await),
        }
    }

    /// [`Drive::put`] for a path under `root`.
    pub async fn put_at(&self, root: &ItemRef, path: &str, bytes: Vec<u8>) -> Result<Item> {
        let path = child_path(
            root,
            path,
            ":/content?@microsoft.graph.conflictBehavior=replace",
        );
        self.json(
            Method::PUT,
            &path,
            Some(("application/octet-stream", bytes)),
        )
        .await
    }

    /// Uploads a file of any size to `path` under `root`, unless something
    /// is already there (then false). Large files go up in pieces through an
    /// upload session; OneDrive shows the file only once it is complete.
    pub async fn upload_new_at(
        &self,
        root: &ItemRef,
        path: &str,
        file: &std::path::Path,
    ) -> Result<bool> {
        let size = std::fs::metadata(file)
            .with_context(|| format!("could not read {}", file.display()))?
            .len();
        if size <= SIMPLE_UPLOAD_LIMIT {
            let bytes = std::fs::read(file)
                .with_context(|| format!("could not read {}", file.display()))?;
            return Ok(self.create_new_at(root, path, bytes).await?.is_some());
        }
        if self.at_path(root, path).await?.is_some() {
            return Ok(false);
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Session {
            upload_url: String,
        }
        let body = serde_json::json!({
            "item": { "@microsoft.graph.conflictBehavior": "fail" }
        });
        let response = self
            .send(
                Method::POST,
                &child_path(root, path, ":/createUploadSession"),
                Some(("application/json", serde_json::to_vec(&body)?)),
            )
            .await?;
        match response.status() {
            StatusCode::CONFLICT => return Ok(false),
            s if !s.is_success() => return Err(graph_error(s, response).await),
            _ => {}
        }
        let session: Session = response
            .json()
            .await
            .context("unexpected answer from OneDrive")?;
        use std::io::{Read, Seek, SeekFrom};
        let mut reader = std::fs::File::open(file)?;
        let mut offset = 0u64;
        while offset < size {
            let len = (size - offset).min(UPLOAD_CHUNK);
            let mut chunk = vec![0u8; len as usize];
            reader.seek(SeekFrom::Start(offset))?;
            reader.read_exact(&mut chunk)?;
            let mut attempt = 0;
            let response = loop {
                // The upload link is pre-signed: no token.
                let sent = self
                    .http
                    .put(&session.upload_url)
                    .header(
                        reqwest::header::CONTENT_RANGE,
                        format!("bytes {}-{}/{}", offset, offset + len - 1, size),
                    )
                    .body(chunk.clone())
                    .send()
                    .await;
                match sent {
                    Ok(r)
                        if !(r.status().is_server_error()
                            || r.status() == StatusCode::TOO_MANY_REQUESTS) =>
                    {
                        break r;
                    }
                    sent => {
                        attempt += 1;
                        match (BUSY.after(attempt), sent) {
                            (Some(wait), _) => tokio::time::sleep(wait).await,
                            (None, Ok(r)) => break r,
                            (None, Err(e)) => {
                                return Err(RemoteError::unreachable(
                                    e,
                                    "could not reach OneDrive",
                                ));
                            }
                        }
                    }
                }
            };
            match response.status() {
                StatusCode::CONFLICT => return Ok(false),
                s if !s.is_success() => {
                    return Err(RemoteError::from_status(
                        s,
                        format!("could not upload {path}: {s}"),
                    ));
                }
                _ => {}
            }
            offset += len;
        }
        Ok(true)
    }

    /// Downloads a file of any size to `to`, through a temporary file.
    pub async fn download_to(&self, file: &Item, to: &std::path::Path) -> Result<()> {
        use futures_util::StreamExt;
        use tokio::io::AsyncWriteExt;
        let url = match &file.download_url {
            Some(url) => url.clone(),
            None => {
                let at = file.at().context("the file has no address")?;
                self.item(&at)
                    .await?
                    .download_url
                    .context("OneDrive gave no download link")?
            }
        };
        if let Some(parent) = to.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut tmp = to.as_os_str().to_owned();
        tmp.push(".download");
        let tmp = std::path::PathBuf::from(tmp);
        let mut attempt = 0;
        loop {
            let result: Result<()> = async {
                let response = self
                    .http
                    .get(&url)
                    .send()
                    .await
                    .map_err(|e| RemoteError::unreachable(e, "could not reach OneDrive"))?;
                if !response.status().is_success() {
                    let status = response.status();
                    return Err(RemoteError::from_status(
                        status,
                        format!("could not download {}: {status}", file.name),
                    ));
                }
                let mut out = tokio::fs::File::create(&tmp).await?;
                let mut stream = response.bytes_stream();
                while let Some(chunk) = stream.next().await {
                    out.write_all(
                        &chunk
                            .map_err(|e| RemoteError::unreachable(e, "the download was cut off"))?,
                    )
                    .await?;
                }
                out.flush().await?;
                Ok(())
            }
            .await;
            match result {
                Ok(()) => break,
                Err(e) => {
                    attempt += 1;
                    // A missing file or a full disk will not fix itself.
                    match BUSY.after(attempt).filter(|_| e.worth_retrying()) {
                        Some(wait) => tokio::time::sleep(wait).await,
                        None => {
                            let _ = tokio::fs::remove_file(&tmp).await;
                            return Err(e);
                        }
                    }
                }
            }
        }
        tokio::fs::rename(&tmp, to)
            .await
            .with_context(|| format!("could not write {}", to.display()))?;
        Ok(())
    }
}

/// A sharing permission on a file or folder.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Permission {
    pub id: String,
    #[serde(default)]
    pub roles: Vec<String>,
    pub link: Option<serde_json::Value>,
    pub invitation: Option<serde_json::Value>,
    pub granted_to_v2: Option<serde_json::Value>,
    #[serde(default)]
    pub granted_to_identities_v2: Vec<serde_json::Value>,
    pub inherited_from: Option<serde_json::Value>,
}

impl Permission {
    /// The owner's own access, which is never removed.
    pub fn is_owner(&self) -> bool {
        self.roles.iter().any(|r| r == "owner")
    }

    /// Whoever it was given to, as far as OneDrive says.
    pub fn who(&self) -> Option<String> {
        let pick = |v: &serde_json::Value| -> Option<String> {
            let user = v.get("user").or_else(|| v.get("siteUser"))?;
            user.get("email")
                .or_else(|| user.get("displayName"))
                .and_then(|x| x.as_str())
                .map(str::to_string)
        };
        self.invitation
            .as_ref()
            .and_then(|i| i.get("email"))
            .and_then(|e| e.as_str())
            .map(str::to_string)
            .or_else(|| self.granted_to_v2.as_ref().and_then(pick))
            .or_else(|| self.granted_to_identities_v2.iter().find_map(pick))
    }
}

impl Drive {
    /// Invites `email` to edit the item, and OneDrive emails them. Returns
    /// the permissions it made.
    pub async fn invite(
        &self,
        at: &ItemRef,
        email: &str,
        message: &str,
    ) -> Result<Vec<Permission>> {
        #[derive(Deserialize)]
        struct Answer {
            value: Vec<Permission>,
        }
        let body = serde_json::json!({
            "recipients": [{ "email": email }],
            "message": message,
            "requireSignIn": true,
            "sendInvitation": true,
            "roles": ["write"],
        });
        let answer: Answer = self
            .json(
                Method::POST,
                &format!("/drives/{}/items/{}/invite", at.drive, at.item),
                Some(("application/json", serde_json::to_vec(&body)?)),
            )
            .await?;
        Ok(answer.value)
    }

    /// Everyone the item is shared with, and its sharing links.
    pub async fn permissions(&self, at: &ItemRef) -> Result<Vec<Permission>> {
        #[derive(Deserialize)]
        struct Answer {
            value: Vec<Permission>,
        }
        let answer: Answer = self
            .json(
                Method::GET,
                &format!("/drives/{}/items/{}/permissions", at.drive, at.item),
                None,
            )
            .await?;
        Ok(answer.value)
    }

    /// Takes a permission away. Already gone is fine.
    pub async fn delete_permission(&self, at: &ItemRef, id: &str) -> Result<()> {
        let response = self
            .send(
                Method::DELETE,
                &format!("/drives/{}/items/{}/permissions/{}", at.drive, at.item, id),
                None,
            )
            .await?;
        match response.status() {
            s if s.is_success() || s == StatusCode::NOT_FOUND => Ok(()),
            s => Err(graph_error(s, response).await),
        }
    }
}

/// Files up to this size go up in one request.
const SIMPLE_UPLOAD_LIMIT: u64 = 4 * 1024 * 1024;
/// Upload session pieces must be multiples of 320 KiB.
const UPLOAD_CHUNK: u64 = 320 * 1024 * 32;

fn child_path(folder: &ItemRef, name: &str, rest: &str) -> String {
    format!(
        "/drives/{}/items/{}:/{}:{}",
        folder.drive,
        folder.item,
        name.split('/')
            .map(|part| utf8_percent_encode(part, SEGMENT).to_string())
            .collect::<Vec<_>>()
            .join("/"),
        rest.strip_prefix(':').unwrap_or(rest)
    )
}

/// Whether OneDrive asks us to slow down or is briefly down.
fn is_busy(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::SERVICE_UNAVAILABLE
        || status == StatusCode::BAD_GATEWAY
        || status == StatusCode::GATEWAY_TIMEOUT
}

/// A failed Graph answer, sorted by its status.
async fn graph_error(status: StatusCode, response: reqwest::Response) -> RemoteError {
    RemoteError::from_status(status, graph_message(status, response).await)
}

async fn graph_message(status: StatusCode, response: reqwest::Response) -> String {
    #[derive(Deserialize)]
    struct Wrapper {
        error: Inner,
    }
    #[derive(Deserialize)]
    struct Inner {
        code: String,
        message: String,
    }
    let text = response.text().await.unwrap_or_default();
    match serde_json::from_str::<Wrapper>(&text) {
        Ok(w) if status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED => format!(
            "OneDrive refused access ({}: {}). You may have been removed from this realm, or need to sign in again",
            w.error.code, w.error.message
        ),
        Ok(w) => format!(
            "OneDrive error {status}: {} ({})",
            w.error.message, w.error.code
        ),
        Err(_) => format!("OneDrive error {status}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_encode_names() {
        let at = ItemRef {
            drive: "d1".into(),
            item: "i1".into(),
        };
        assert_eq!(
            child_path(&at, "My realm/x?.json", ""),
            "/drives/d1/items/i1:/My%20realm/x%3F.json:"
        );
        assert_eq!(
            child_path(&at, "000001.json", ":/content?a=b"),
            "/drives/d1/items/i1:/000001.json:/content?a=b"
        );
    }

    #[test]
    fn shared_items_point_to_the_original() {
        let shared: Item = serde_json::from_value(serde_json::json!({
            "id": "local", "name": "Realm", "lastModifiedDateTime": "2026-12-14T03:21:08Z",
            "parentReference": {"driveId": "mine"},
            "remoteItem": {"id": "theirs-item", "parentReference": {"driveId": "theirs"}, "folder": {}}
        }))
        .unwrap();
        assert!(shared.is_folder());
        assert_eq!(
            shared.at(),
            Some(ItemRef {
                drive: "theirs".into(),
                item: "theirs-item".into()
            })
        );
    }

    #[test]
    fn reads_http_dates() {
        let date = jiff::fmt::rfc2822::parse("Mon, 14 Dec 2026 03:21:08 GMT").unwrap();
        assert_eq!(date.timestamp().to_string(), "2026-12-14T03:21:08Z");
    }
}
