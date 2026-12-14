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

#[cfg(test)]
impl From<u64> for Generation {
    fn from(n: u64) -> Self {
        Self(n)
    }
}
