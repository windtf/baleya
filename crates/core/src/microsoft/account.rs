//! Signing in with a Microsoft account, the one every Minecraft player has.
//! Realms live in OneDrive, so Baleya asks for access to the user's files.
//!
//! Two ways to sign in, both standard OAuth for desktop apps:
//! - **Browser:** open Microsoft's sign-in page; it sends the browser back to
//!   a one-off server on `localhost` with a code (with PKCE, so a stolen code
//!   is useless).
//! - **Device code:** show a short code that the user types at
//!   microsoft.com/link, for when no browser can reach `localhost`.
//!
//! Tokens are kept in `<root>/account.json`, readable only by the user.

use crate::paths::Dirs;
use crate::remote::RemoteError;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

/// Baleya's app registration. Public: a desktop app cannot keep a secret,
/// and this ID is not one.
pub const CLIENT_ID: &str = "9a065bc5-651e-4f42-9841-dc9b728ce555";
/// Personal Microsoft accounts, which is what Minecraft accounts are.
const AUTHORITY: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0";
/// `Files.ReadWrite.All` because a realm someone shared with you lives in
/// their OneDrive; the app-folder permission cannot reach it (tested).
pub const SCOPES: &str = "Files.ReadWrite.All User.Read offline_access";
const GRAPH_ME: &str = "https://graph.microsoft.com/v1.0/me";
/// Refresh this long before the access token runs out.
const REFRESH_MARGIN: u64 = 120;
const BROWSER_TIMEOUT: Duration = Duration::from_secs(300);

/// Who is signed in.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Profile {
    /// Microsoft's stable ID for the account.
    pub id: crate::ids::AccountId,
    pub name: String,
    pub email: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: String,
    /// Unix seconds.
    expires_at: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    profile: Profile,
    tokens: Tokens,
}

/// What the user types, and where, to finish a device-code sign-in.
#[derive(Clone, Debug)]
pub struct DeviceCode {
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: Duration,
}

/// A signed-in account. Hands out access tokens, refreshing them as needed.
pub struct Account {
    http: reqwest::Client,
    file: PathBuf,
    saved: Mutex<Saved>,
    profile: Profile,
}

impl Account {
    fn path(dirs: &Dirs) -> PathBuf {
        dirs.root().join("account.json")
    }

    /// The account signed in earlier, if any.
    pub fn load(dirs: &Dirs) -> Result<Option<Self>> {
        let file = Self::path(dirs);
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("could not read {}", file.display())),
        };
        let saved: Saved = serde_json::from_str(&text)
            .with_context(|| format!("{} is damaged; sign in again", file.display()))?;
        Ok(Some(Self::new(file, saved)))
    }

    fn new(file: PathBuf, saved: Saved) -> Self {
        Self {
            http: client(),
            file,
            profile: saved.profile.clone(),
            saved: Mutex::new(saved),
        }
    }

    pub fn profile(&self) -> &Profile {
        &self.profile
    }

    /// Forgets the account on this computer.
    pub fn sign_out(dirs: &Dirs) -> Result<()> {
        match std::fs::remove_file(Self::path(dirs)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// A valid access token for Microsoft Graph.
    pub async fn access_token(&self) -> Result<String, RemoteError> {
        let mut saved = self.saved.lock().await;
        if saved.tokens.expires_at > now() + REFRESH_MARGIN {
            return Ok(saved.tokens.access_token.clone());
        }
        let tokens = token_request(
            &self.http,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", &saved.tokens.refresh_token),
            ],
        )
        .await
        .map_err(|e| match e {
            TokenError::Refused(why) => RemoteError::Denied(anyhow!(
                "your Microsoft sign-in has expired or was revoked; sign in again ({why})"
            )),
            TokenError::Other(e) if e.chain().any(|c| c.is::<reqwest::Error>()) => {
                RemoteError::unreachable(e, "could not reach Microsoft to refresh your sign-in")
            }
            TokenError::Other(e) => RemoteError::Failed(e),
        })?;
        saved.tokens = tokens;
        save(&self.file, &saved)?;
        Ok(saved.tokens.access_token.clone())
    }

    /// Signs in with a device code. `show` gets the code to display; this
    /// returns once the user has entered it (or it expired).
    pub async fn sign_in_with_code(dirs: &Dirs, show: impl FnOnce(&DeviceCode)) -> Result<Self> {
        let http = client();
        #[derive(Deserialize)]
        struct Reply {
            device_code: String,
            user_code: String,
            verification_uri: String,
            expires_in: u64,
            #[serde(default = "five")]
            interval: u64,
        }
        fn five() -> u64 {
            5
        }
        let reply: Reply = http
            .post(format!("{AUTHORITY}/devicecode"))
            .form(&[("client_id", CLIENT_ID), ("scope", SCOPES)])
            .send()
            .await
            .context("could not reach Microsoft")?
            .error_for_status()
            .context("Microsoft refused to start a sign-in")?
            .json()
            .await?;
        show(&DeviceCode {
            user_code: reply.user_code,
            verification_uri: reply.verification_uri,
            expires_in: Duration::from_secs(reply.expires_in),
        });
        let deadline = now() + reply.expires_in;
        let mut interval = reply.interval;
        let tokens = loop {
            tokio::time::sleep(Duration::from_secs(interval)).await;
            if now() > deadline {
                bail!("the sign-in code expired before it was used");
            }
            match token_request(
                &http,
                &[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("device_code", &reply.device_code),
                ],
            )
            .await
            {
                Ok(tokens) => break tokens,
                Err(TokenError::Refused(code)) if code == "authorization_pending" => {}
                Err(TokenError::Refused(code)) if code == "slow_down" => interval += 5,
                Err(TokenError::Refused(code)) => bail!("sign-in did not finish: {code}"),
                Err(TokenError::Other(e)) => return Err(e),
            }
        };
        finish(dirs, http, tokens).await
    }

    /// Signs in through the browser. `open` gets the sign-in page's address
    /// to open (and to show, in case no browser opens).
    pub async fn sign_in_with_browser(dirs: &Dirs, open: impl FnOnce(&str)) -> Result<Self> {
        let http = client();
        // Microsoft ignores the port of a `localhost` redirect for desktop
        // apps, so any free port works. Browsers may try IPv6 first.
        let v4 = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("could not open a local port for sign-in")?;
        let port = v4.local_addr()?.port();
        let v6 = TcpListener::bind(("::1", port)).await.ok();
        let redirect = format!("http://localhost:{port}");

        let verifier = random_token(32);
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        let state = random_token(16);
        let mut url = url::Url::parse(&format!("{AUTHORITY}/authorize"))?;
        url.query_pairs_mut()
            .append_pair("client_id", CLIENT_ID)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", &redirect)
            .append_pair("response_mode", "query")
            .append_pair("scope", SCOPES)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("prompt", "select_account");
        open(url.as_str());

        let (code, mut browser) =
            tokio::time::timeout(BROWSER_TIMEOUT, wait_for_code(v4, v6, &state))
                .await
                .map_err(|_| anyhow!("sign-in took longer than five minutes; try again"))??;
        // Finish signing in before telling the browser it worked.
        let signed_in = async {
            let tokens = token_request(
                &http,
                &[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", &redirect),
                    ("code_verifier", &verifier),
                ],
            )
            .await
            .map_err(|e| match e {
                TokenError::Refused(why) => anyhow!("Microsoft refused the sign-in: {why}"),
                TokenError::Other(e) => e,
            })?;
            finish(dirs, http.clone(), tokens).await
        }
        .await;
        let page = match &signed_in {
            Ok(account) => Page::SignedIn(account.profile().name.clone()),
            Err(_) => Page::Failed,
        };
        answer(&mut browser, "200 OK", &page.html()).await;
        signed_in
    }
}

/// Reads who signed in and saves the account.
async fn finish(dirs: &Dirs, http: reqwest::Client, tokens: Tokens) -> Result<Account> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Me {
        id: String,
        display_name: Option<String>,
        mail: Option<String>,
        user_principal_name: Option<String>,
    }
    let me: Me = http
        .get(GRAPH_ME)
        .bearer_auth(&tokens.access_token)
        .send()
        .await?
        .error_for_status()
        .context("could not read your Microsoft profile")?
        .json()
        .await?;
    let email = me.mail.or(me.user_principal_name);
    let saved = Saved {
        profile: Profile {
            name: me
                .display_name
                .filter(|n| !n.trim().is_empty())
                .or_else(|| email.clone())
                .unwrap_or_else(|| "Player".into()),
            id: crate::ids::AccountId::new(&me.id),
            email,
        },
        tokens,
    };
    let file = Account::path(dirs);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    save(&file, &saved)?;
    Ok(Account::new(file, saved))
}

/// What Baleya's page in the browser says.
enum Page {
    SignedIn(String),
    Failed,
    WrongLink,
}

impl Page {
    fn html(&self) -> String {
        let (title, text, mark) = match self {
            Page::SignedIn(name) => (
                format!("Signed in as {}", escape(name)),
                "You can close this tab and go back to Baleya.",
                "#16a34a",
            ),
            Page::Failed => (
                "Sign-in did not finish".to_string(),
                "Go back to Baleya to see why, and try again.",
                "#dc2626",
            ),
            Page::WrongLink => (
                "This link is out of date".to_string(),
                "It belongs to an earlier sign-in. Start again from Baleya.",
                "#d97706",
            ),
        };
        format!(
            "<!doctype html><html lang=en><meta charset=utf-8>\
             <meta name=viewport content=\"width=device-width\"><title>Baleya</title>\
             <body style=\"margin:0;background:#f4f4f5;font-family:Inter,system-ui,sans-serif;\
             color:#111827;display:flex;align-items:center;justify-content:center;min-height:100vh\">\
             <main style=\"background:#fff;border:1px solid #e4e4e7;border-radius:14px;\
             padding:36px 40px;max-width:380px;text-align:center\">\
             <div style=\"width:44px;height:44px;margin:0 auto 18px;border-radius:50%;background:{mark}\"></div>\
             <h1 style=\"margin:0 0 8px;font-size:22px\">{title}</h1>\
             <p style=\"margin:0;color:#4b5563;line-height:1.5\">{text}</p>\
             <p style=\"margin:22px 0 0;font-size:13px;color:#71717a\">Baleya</p></main>"
        )
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

async fn answer(stream: &mut tokio::net::TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Waits for the browser to come back with the code. Returns the code and
/// the browser's connection, still open: the page it gets says whether
/// signing in worked, which is only known once the code is traded for
/// tokens.
async fn wait_for_code(
    v4: TcpListener,
    v6: Option<TcpListener>,
    state: &str,
) -> Result<(String, tokio::net::TcpStream)> {
    loop {
        let (mut stream, _) = match &v6 {
            Some(v6) => tokio::select! {
                accepted = v4.accept() => accepted?,
                accepted = v6.accept() => accepted?,
            },
            None => v4.accept().await?,
        };
        let mut buf = vec![0u8; 8192];
        let n = match tokio::time::timeout(Duration::from_secs(10), stream.read(&mut buf)).await {
            Ok(Ok(n)) => n,
            _ => continue,
        };
        let request = String::from_utf8_lossy(&buf[..n]);
        let target = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/");
        let url = url::Url::parse(&format!("http://localhost{target}"))?;
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();

        if let Some(code) = query.get("code") {
            if query.get("state").map(String::as_str) == Some(state) {
                return Ok((code.clone(), stream));
            }
            answer(&mut stream, "200 OK", &Page::WrongLink.html()).await;
        } else if let Some(error) = query.get("error") {
            answer(&mut stream, "200 OK", &Page::Failed.html()).await;
            let why = query.get("error_description").unwrap_or(error);
            bail!("sign-in was cancelled or refused: {why}");
        } else {
            // The browser asking for a favicon, or a stray visit.
            answer(&mut stream, "404 Not Found", "").await;
        }
    }
}

enum TokenError {
    /// Microsoft answered with an OAuth error code, such as
    /// `authorization_pending` or `invalid_grant`.
    Refused(String),
    Other(anyhow::Error),
}

async fn token_request(
    http: &reqwest::Client,
    grant: &[(&str, &str)],
) -> std::result::Result<Tokens, TokenError> {
    #[derive(Deserialize)]
    struct Reply {
        access_token: Option<String>,
        refresh_token: Option<String>,
        expires_in: Option<u64>,
        error: Option<String>,
        error_description: Option<String>,
    }
    let mut form = vec![("client_id", CLIENT_ID), ("scope", SCOPES)];
    form.extend_from_slice(grant);
    let reply: Reply = http
        .post(format!("{AUTHORITY}/token"))
        .form(&form)
        .send()
        .await
        .map_err(|e| TokenError::Other(anyhow::Error::new(e).context("could not reach Microsoft")))?
        .json()
        .await
        .map_err(|e| {
            TokenError::Other(anyhow::Error::new(e).context("unexpected answer from Microsoft"))
        })?;
    match (reply.access_token, reply.refresh_token, reply.error) {
        (Some(access_token), Some(refresh_token), None) => Ok(Tokens {
            access_token,
            refresh_token,
            expires_at: now() + reply.expires_in.unwrap_or(3600),
        }),
        (_, _, Some(error)) => {
            tracing::debug!(
                "token request refused: {error}: {:?}",
                reply.error_description
            );
            Err(TokenError::Refused(error))
        }
        _ => Err(TokenError::Other(anyhow!("Microsoft sent no tokens"))),
    }
}

/// Writes the account file so only this user can read it.
fn save(file: &Path, saved: &Saved) -> Result<()> {
    let text = serde_json::to_string_pretty(saved)?;
    let tmp = file.with_extension("json.tmp");
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut f = options
            .open(&tmp)
            .with_context(|| format!("could not write {}", tmp.display()))?;
        std::io::Write::write_all(&mut f, text.as_bytes())?;
    }
    std::fs::rename(&tmp, file).with_context(|| format!("could not write {}", file.display()))?;
    Ok(())
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(format!(
            "{}/{}",
            crate::http::APP_NAME,
            env!("CARGO_PKG_VERSION")
        ))
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(60))
        .build()
        .expect("TLS backend available")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `bytes` random bytes, base64url: for PKCE verifiers and state values.
fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("the operating system's random source");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_random_and_url_safe() {
        let a = random_token(32);
        assert_ne!(a, random_token(32));
        assert_eq!(a.len(), 43);
        assert!(
            a.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
    }

    #[test]
    fn account_file_round_trips_and_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = Dirs::new(dir.path());
        let saved = Saved {
            profile: Profile {
                id: crate::ids::AccountId::new("1"),
                name: "Alex".into(),
                email: None,
            },
            tokens: Tokens {
                access_token: "a".into(),
                refresh_token: "r".into(),
                expires_at: now() + 3600,
            },
        };
        save(&Account::path(&dirs), &saved).unwrap();
        let account = Account::load(&dirs).unwrap().unwrap();
        assert_eq!(account.profile().name, "Alex");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(Account::path(&dirs))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        Account::sign_out(&dirs).unwrap();
        assert!(Account::load(&dirs).unwrap().is_none());
    }

    #[tokio::test]
    async fn browser_redirect_hands_over_the_code() {
        let v4 = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = v4.local_addr().unwrap().port();
        let waiting = tokio::spawn(async move {
            let (code, mut browser) = wait_for_code(v4, None, "s1").await.unwrap();
            answer(
                &mut browser,
                "200 OK",
                &Page::SignedIn("Alex <3".into()).html(),
            )
            .await;
            code
        });
        let get = |path: &'static str| async move {
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            s.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).await.unwrap();
            out
        };
        assert!(get("/favicon.ico").await.starts_with("HTTP/1.1 404"));
        assert!(get("/?code=abc&state=wrong").await.contains("out of date"));
        let page = get("/?code=c%2Fd&state=s1").await;
        assert!(page.contains("Signed in as Alex &lt;3"), "{page}");
        assert_eq!(waiting.await.unwrap(), "c/d");
    }

    #[test]
    #[ignore = "writes the browser pages to $BALEYA_PAGES for a look"]
    fn write_pages() {
        let dir = std::path::PathBuf::from(std::env::var("BALEYA_PAGES").unwrap());
        for (name, page) in [
            ("signed-in", Page::SignedIn("Sam".into())),
            ("failed", Page::Failed),
            ("wrong-link", Page::WrongLink),
        ] {
            std::fs::write(dir.join(format!("{name}.html")), page.html()).unwrap();
        }
    }
}
