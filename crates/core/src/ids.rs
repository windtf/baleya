//! Small types for values that are easy to mix up or to compare wrongly.
//! Each is checked or normalized once, where it enters, so code that holds
//! one never needs to check it again.

use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

/// A Microsoft account's ID. OneDrive spells the same ID in upper case in
/// one place and lower case in another, so an `AccountId` is always kept in
/// lower case, and two IDs are equal exactly when they name one account.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct AccountId(String);

impl AccountId {
    pub fn new(id: &str) -> Self {
        Self(id.trim().to_ascii_lowercase())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for AccountId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::new(&String::deserialize(deserializer)?))
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The number of a host lock. Each host takes the next number, and the
/// highest one is the lock that counts. Files named after it
/// (`000043.json`) sort the same way the numbers do.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Generation(u64);

impl Generation {
    /// Before any lock was taken (also the default).
    pub const NONE: Self = Self(0);

    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }

    pub fn number(self) -> u64 {
        self.0
    }

    /// `000043.json`.
    pub fn file_name(self) -> String {
        format!("{:06}.json", self.0)
    }

    /// Reads `000043.json`; anything else is not a lock.
    pub fn from_file_name(name: &str) -> Option<Self> {
        Self::from_digits(name.strip_suffix(".json")?)
    }

    fn from_digits(digits: &str) -> Option<Self> {
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse().ok().map(Self)
    }
}

impl fmt::Display for Generation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Which snapshot of a realm: the host lock it was saved under, then its
/// number within that lock. Fields are in sort order, so the newest
/// snapshot is the greatest `ManifestId`, and a host that lost the lock can
/// never publish one that sorts after the new host's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ManifestId {
    pub generation: Generation,
    pub seq: u64,
}

impl ManifestId {
    /// `000043-00000007.json`.
    pub fn file_name(self) -> String {
        format!("{:06}-{:08}.json", self.generation.0, self.seq)
    }

    pub fn from_file_name(name: &str) -> Option<Self> {
        let (generation, seq) = name.strip_suffix(".json")?.split_once('-')?;
        let seq = Generation::from_digits(seq)?.0;
        Some(Self {
            generation: Generation::from_digits(generation)?,
            seq,
        })
    }
}

/// A file's hash as hex text. Sources spell hashes in upper or lower case;
/// a `Digest` is always lower case, so two digests of the same bytes are
/// equal.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct Digest(String);

impl Digest {
    pub fn new(hex: &str) -> Self {
        Self(hex.trim().to_ascii_lowercase())
    }

    /// `None` for an empty string, which some sources send for "unknown".
    pub fn parse(hex: &str) -> Option<Self> {
        let digest = Self::new(hex);
        (!digest.0.is_empty()).then_some(digest)
    }

    pub fn of_bytes(bytes: &[u8]) -> Self {
        Self(hex::encode(bytes))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::new(&String::deserialize(deserializer)?))
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An email address, as typed to invite someone. It has a name, an `@` and
/// a domain, and is kept in lower case: Microsoft accounts ignore case, so
/// `May@Example.com` and `may@example.com` are one person.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct Email(String);

impl Email {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for Email {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> anyhow::Result<Self> {
        let text = text.trim();
        match text.split_once('@') {
            Some((name, domain))
                if !name.is_empty() && domain.contains('.') && !domain.contains('@') =>
            {
                Ok(Self(text.to_lowercase()))
            }
            _ => anyhow::bail!("{text} is not an email address"),
        }
    }
}

impl<'de> Deserialize<'de> for Email {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for Email {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A server's folder name under `servers/`, and how Baleya refers to the
/// server. It is one plain folder name: no separators, no `..`, no drive
/// letter, so joining it onto the servers folder stays inside.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct ServerId(String);

impl ServerId {
    pub fn new(name: &str) -> Option<Self> {
        let plain = !name.is_empty()
            && name != "."
            && name != ".."
            && !name.contains(['/', '\\', ':'])
            && name.trim() == name;
        plain.then(|| Self(name.to_string()))
    }

    pub fn parse(name: &str) -> anyhow::Result<Self> {
        Self::new(name).ok_or_else(|| anyhow::anyhow!("{name} is not a server folder name"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::ops::Deref for ServerId {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for ServerId {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> anyhow::Result<Self> {
        Self::parse(name)
    }
}

/// Safe to join onto a folder: a `ServerId` is one plain folder name.
impl AsRef<std::path::Path> for ServerId {
    fn as_ref(&self) -> &std::path::Path {
        std::path::Path::new(&self.0)
    }
}

impl<'de> Deserialize<'de> for ServerId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for ServerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A lock number the host lock machine names.
impl From<u64> for Generation {
    fn from(n: u64) -> Self {
        Self(n)
    }
}

/// A Cloudflare quick tunnel's address, such as
/// `big-red-fox.trycloudflare.com`. It is always one plain name under
/// `trycloudflare.com`, so the join proxy never connects anywhere else, even
/// when a damaged lock or a share code names some other host.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TunnelHost(String);

impl TunnelHost {
    /// Where quick tunnels live.
    pub const SUFFIX: &str = ".trycloudflare.com";

    /// Reads a share code (`big-red-fox`), a whole host, or a pasted
    /// `https://big-red-fox.trycloudflare.com` link. `None` for anything
    /// else.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text
            .trim()
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_ascii_lowercase();
        let name = text.strip_suffix(Self::SUFFIX).unwrap_or(&text);
        let valid = !name.is_empty()
            && name.len() <= 63
            && !name.starts_with('-')
            && !name.ends_with('-')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        valid.then(|| Self(format!("{name}{}", Self::SUFFIX)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// What friends paste into Baleya: `big-red-fox`.
    pub fn share_code(&self) -> &str {
        self.0.strip_suffix(Self::SUFFIX).unwrap_or(&self.0)
    }
}

impl fmt::Display for TunnelHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
