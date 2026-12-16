//! One Baleya at a time per server folder.
//!
//! Two Baleyas working in one folder corrupt it: a second host of a realm
//! downloads over the world the first host's server is writing, and two
//! servers write the same world. This happens only by mistake (the app and
//! the command line both host a realm, or one server is started twice), so
//! the rule is per folder: hosting different realms at once, or running
//! different servers, stays allowed.
//!
//! The guard is an operating-system file lock. The operating system lets go
//! of it when the process ends, crash included, so a host that crashed can
//! take its realm straight back.

use anyhow::{Context, Result};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where, inside the folder, the lock and its holder are kept. Inside the
/// synced-state folder, which is never uploaded.
const LOCK_FILE: &str = "in-use.lock";
/// Who holds the lock, for the refusal. Apart from the lock file, since
/// Windows does not let other processes read a locked file.
const HOLDER_FILE: &str = "in-use";

/// A server folder this process holds. While held, no other Baleya can take
/// it; it is let go when the last clone is dropped.
#[derive(Clone)]
pub struct Folder(Arc<Held>);

struct Held {
    dir: PathBuf,
    _lock: File,
}

impl Folder {
    /// Takes `dir` for `doing` (such as "hosting Our World from the command
    /// line"), or says who is using it.
    pub fn take(dir: &Path, doing: &str) -> Result<Folder> {
        let state = dir.join(crate::realm::snapshot::LOCAL_DIR);
        std::fs::create_dir_all(&state)
            .with_context(|| format!("could not create {}", state.display()))?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(state.join(LOCK_FILE))
            .with_context(|| format!("could not open {}", state.join(LOCK_FILE).display()))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let holder = std::fs::read_to_string(state.join(HOLDER_FILE)).unwrap_or_default();
                let holder = holder.trim();
                anyhow::bail!(
                    "Another Baleya is already {}. Stop it first: two at once would \
                     damage the world.",
                    if holder.is_empty() {
                        "using this server"
                    } else {
                        holder
                    }
                );
            }
            Err(TryLockError::Error(error)) => {
                return Err(error).context("could not lock the server folder");
            }
        }
        // For the refusal only, so a failure here does not matter.
        let _ = std::fs::write(
            state.join(HOLDER_FILE),
            format!("{doing} (process {})", std::process::id()),
        );
        Ok(Folder(Arc::new(Held {
            dir: dir.to_path_buf(),
            _lock: lock,
        })))
    }

    pub fn dir(&self) -> &Path {
        &self.0.dir
    }
}

impl std::fmt::Debug for Folder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Folder").field(&self.0.dir).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_held_by_one_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let first = Folder::take(dir.path(), "hosting Our World").unwrap();
        let refused = Folder::take(dir.path(), "hosting it again").unwrap_err();
        assert!(refused.to_string().contains("already hosting Our World"));
        // A clone holds it too; the last one lets go.
        let clone = first.clone();
        drop(first);
        assert!(Folder::take(dir.path(), "hosting it again").is_err());
        drop(clone);
        Folder::take(dir.path(), "hosting it again").unwrap();
    }
}
