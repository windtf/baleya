use std::cmp::Ordering;
use std::path::{Component, Path, PathBuf};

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

/// Joins a relative path from untrusted input (a modpack, an archive) onto
/// `base`, refusing absolute paths and `..` so nothing escapes `base`.
pub fn safe_join(base: &Path, relative: &str) -> Option<PathBuf> {
    let relative = Path::new(relative);
    let mut out = base.to_path_buf();
    let mut depth = 0;
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                out.push(part);
                depth += 1;
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    (depth > 0).then_some(out)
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
    fn safe_join_rejects_escapes() {
        let base = Path::new("/srv");
        assert_eq!(
            safe_join(base, "mods/a.jar"),
            Some(PathBuf::from("/srv/mods/a.jar"))
        );
        assert_eq!(safe_join(base, "../etc/passwd"), None);
        assert_eq!(safe_join(base, "/etc/passwd"), None);
        assert_eq!(safe_join(base, ""), None);
    }

    #[test]
    fn slugs() {
        assert_eq!(slugify("My Cool Server!"), "my-cool-server");
        assert_eq!(slugify("???"), "server");
    }
}
