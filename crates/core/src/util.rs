use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// Compares version strings piece by piece, numbers as numbers.
/// `1.21.10` sorts after `1.21.9`; `21.1.100` after `21.1.99`.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let split =
        |s: &str| -> Vec<String> { s.split(['.', '-', '+', '_']).map(str::to_string).collect() };
    let (a, b) = (split(a), split(b));
    for (x, y) in a.iter().zip(b.iter()) {
        let ord = match (x.parse::<u64>(), y.parse::<u64>()) {
            (Ok(x), Ok(y)) => x.cmp(&y),
            (Ok(_), Err(_)) => Ordering::Greater,
            (Err(_), Ok(_)) => Ordering::Less,
            (Err(_), Err(_)) => x.cmp(y),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    // "1.0" vs "1.0.1": the longer one is newer, unless what follows is a
    // pre-release tag ("1.0" vs "1.0-beta"), which is older.
    let (shorter, longer, flip) = if a.len() < b.len() {
        (&a, &b, false)
    } else {
        (&b, &a, true)
    };
    let ord = match longer.get(shorter.len()) {
        None => Ordering::Equal,
        Some(next) if next.parse::<u64>().is_ok() => Ordering::Less,
        Some(_) => Ordering::Greater,
    };
    if flip { ord.reverse() } else { ord }
}

/// A path inside a folder, from input Baleya does not trust (a modpack, an
/// archive, a realm someone else saved). It is relative, not empty, and has
/// no `..`, drive letter or other way out, on any system; so a `RelPath`
/// joined onto a folder always stays inside it. Kept with `/` separators.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(transparent)]
pub struct RelPath(String);

impl RelPath {
    /// Checks `path`. `\` counts as a separator too, since Windows reads
    /// it as one.
    pub fn new(path: &str) -> Option<Self> {
        let mut parts = Vec::new();
        for part in path.split(['/', '\\']) {
            match part {
                "" | "." => {}
                ".." => return None,
                _ if part.contains(':') => return None,
                _ => parts.push(part),
            }
        }
        if parts.is_empty() || path.starts_with(['/', '\\']) {
            return None;
        }
        Some(Self(parts.join("/")))
    }

    /// Like [`RelPath::new`], with an error that names the path.
    pub fn parse(path: &str) -> anyhow::Result<Self> {
        Self::new(path).ok_or_else(|| anyhow::anyhow!("unsafe path: {path}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// This path inside `base`.
    pub fn under(&self, base: &Path) -> PathBuf {
        let mut out = base.to_path_buf();
        out.extend(self.0.split('/'));
        out
    }
}

impl<'de> serde::Deserialize<'de> for RelPath {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let path = String::deserialize(deserializer)?;
        Self::parse(&path).map_err(serde::de::Error::custom)
    }
}

impl std::fmt::Display for RelPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Turns a display name into a folder name: lowercase ASCII, digits and dashes.
pub fn slugify(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-').to_string();
    if slug.is_empty() {
        "server".to_string()
    } else {
        slug
    }
}

/// `bytes` random bytes as hex.
pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("the operating system's random source");
    hex::encode(buf)
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert_eq!(compare_versions("1.21.10", "1.21.9"), Ordering::Greater);
        assert_eq!(compare_versions("21.1.100", "21.1.99"), Ordering::Greater);
        assert_eq!(
            compare_versions("26.4.0.25-beta", "26.4.0.3-beta"),
            Ordering::Greater
        );
        assert_eq!(compare_versions("1.0", "1.0.1"), Ordering::Less);
        assert_eq!(compare_versions("0.20.0-beta.9", "0.20.0"), Ordering::Less);
        assert_eq!(
            compare_versions("0.20.0", "0.20.0-beta.9"),
            Ordering::Greater
        );
        assert_eq!(
            compare_versions("0.29.2", "0.20.0-beta.9"),
            Ordering::Greater
        );
    }

    #[test]
    fn a_rel_path_cannot_leave_its_folder() {
        let inside = |p: &str| RelPath::new(p).map(|r| r.as_str().to_string());
        assert_eq!(inside("mods/a.jar").as_deref(), Some("mods/a.jar"));
        assert_eq!(inside("./mods//a.jar").as_deref(), Some("mods/a.jar"));
        assert_eq!(inside("config\\x.toml").as_deref(), Some("config/x.toml"));
        for escape in [
            "../etc/passwd",
            "mods/../../x",
            "..\\x",
            "/etc/passwd",
            "\\x",
            "C:x",
            "C:\\x",
            "",
            ".",
        ] {
            assert_eq!(inside(escape), None, "{escape}");
        }
    }

    #[test]
    fn slugs() {
        assert_eq!(slugify("My Cool Server!"), "my-cool-server");
        assert_eq!(slugify("???"), "server");
    }
}
