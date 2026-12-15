//! Failures of services Baleya talks to over the network (OneDrive, and the
//! realm store on top of it), sorted by what the caller should do next.
//!
//! The kind is decided once, where the failure starts: a refused
//! connection, an HTTP status, a sign-in that expired. Code that decides
//! whether to try again reads the kind instead of guessing from the text.
//! In between, the error may travel inside an `anyhow::Error`, which keeps
//! it intact; [`RemoteError::find`] gets it back.

use std::fmt;

#[derive(Debug)]
pub enum RemoteError {
    /// Could not reach the service, or it stayed busy. Worth trying again
    /// later.
    Unreachable(anyhow::Error),
    /// The service refused: signed out, or no longer allowed in (removed
    /// from a realm). Trying again will not help until the user acts.
    Denied(anyhow::Error),
    /// Anything else: a damaged answer, a file that cannot be written.
    /// Trying again will not help.
    Failed(anyhow::Error),
}

impl RemoteError {
    pub fn unreachable(error: impl Into<anyhow::Error>, what: &str) -> Self {
        Self::Unreachable(error.into().context(what.to_string()))
    }

    /// Whether trying again might work.
    pub fn worth_retrying(&self) -> bool {
        matches!(self, Self::Unreachable(_))
    }

    /// The remote failure inside an `anyhow` error, if there is one.
    pub fn find(error: &anyhow::Error) -> Option<&RemoteError> {
        error.chain().find_map(|e| e.downcast_ref::<RemoteError>())
    }

    /// Whether an `anyhow` error is a remote failure worth trying again.
    pub fn is_worth_retrying(error: &anyhow::Error) -> bool {
        Self::find(error).is_some_and(Self::worth_retrying)
    }

    /// Sorts a failed HTTP status.
    pub fn from_status(status: reqwest::StatusCode, message: String) -> Self {
        let error = anyhow::anyhow!(message);
        match status.as_u16() {
            401 | 403 => Self::Denied(error),
            408 | 429 | 500..=599 => Self::Unreachable(error),
            _ => Self::Failed(error),
        }
    }

    fn inner(&self) -> &anyhow::Error {
        match self {
            Self::Unreachable(e) | Self::Denied(e) | Self::Failed(e) => e,
        }
    }
}

impl fmt::Display for RemoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#}", self.inner())
    }
}

impl std::error::Error for RemoteError {}

/// Anything not sorted where it started is a plain failure: not retried.
impl From<anyhow::Error> for RemoteError {
    fn from(error: anyhow::Error) -> Self {
        // An error that already carries a kind keeps it.
        match error.downcast::<RemoteError>() {
            Ok(remote) => remote,
            Err(error) => Self::Failed(error),
        }
    }
}

impl From<std::io::Error> for RemoteError {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error.into())
    }
}

impl From<serde_json::Error> for RemoteError {
    fn from(error: serde_json::Error) -> Self {
        Self::Failed(error.into())
    }
}

/// A transport failure is "unreachable", unless the answer arrived and
/// could not be read.
impl From<reqwest::Error> for RemoteError {
    fn from(error: reqwest::Error) -> Self {
        if error.is_decode() {
            Self::Failed(anyhow::Error::new(error).context("unexpected answer"))
        } else {
            Self::unreachable(error, "could not reach the service")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_sort_by_what_to_do() {
        let kind = |code: u16| {
            RemoteError::from_status(reqwest::StatusCode::from_u16(code).unwrap(), String::new())
        };
        assert!(matches!(kind(401), RemoteError::Denied(_)));
        assert!(matches!(kind(403), RemoteError::Denied(_)));
        assert!(kind(429).worth_retrying());
        assert!(kind(503).worth_retrying());
        assert!(kind(408).worth_retrying());
        assert!(!kind(404).worth_retrying());
        assert!(!kind(400).worth_retrying());
    }

    #[test]
    fn the_kind_survives_a_trip_through_anyhow() {
        let error: anyhow::Error = RemoteError::Unreachable(anyhow::anyhow!("offline")).into();
        let error = error.context("could not save");
        assert!(RemoteError::is_worth_retrying(&error));
        assert!(RemoteError::from(error).worth_retrying());
        let plain = anyhow::anyhow!("disk full");
        assert!(!RemoteError::is_worth_retrying(&plain));
    }
}
