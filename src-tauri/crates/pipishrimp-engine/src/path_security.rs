//! Path helpers shared by the file tools: containment checks against a bound
//! work directory. There is no path sandbox here (no system-directory
//! blocklists, no allowed roots): the `pipishrimp` core guards destructive
//! operations with an explicit per-call user confirmation instead.

use std::path::{Component, Path, PathBuf};

/// AUDIT-FIX [fix-1#1] — `is_within_dir(child, parent)` returns true only if
/// `child` is `parent` itself or a strict descendant of `parent`.
///
/// Replaces the previous `child.starts_with(parent)` pattern that allowed
/// sibling-directory prefix escape (e.g. `/Users/alice/project2` was treated
/// as inside `/Users/alice/project`).
///
/// The comparison is performed on canonicalized paths when possible. As a
/// fallback (when canonicalization fails because the path does not yet
/// exist) it normalizes both paths via `normalize_path` and ensures the
/// boundary is respected with a trailing separator or exact equality.
pub fn is_within_dir(child: &Path, parent: &Path) -> bool {
    if child == parent {
        return true;
    }
    // Canonicalize both sides if possible; fall back to the raw (lexical) form
    // for the parts of the tree that don't yet exist on disk.
    let child_canon = harmonize_macos_var_alias(canonical_or_normalize(child));
    let parent_canon = harmonize_macos_var_alias(canonical_or_normalize(parent));
    if child_canon == parent_canon {
        return true;
    }
    let child_s = child_canon.to_string_lossy();
    let parent_s = parent_canon.to_string_lossy();
    let parent_prefix = if parent_s.ends_with('/') {
        parent_s.to_string()
    } else {
        format!("{parent_s}/")
    };
    child_s.starts_with(parent_prefix.as_str())
}

/// On macOS, temp paths are often surfaced as `/var/...` while canonicalize
/// returns `/private/var/...`. Harmonize both aliases before containment checks.
fn harmonize_macos_var_alias(path: PathBuf) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        let lossy = path.to_string_lossy();
        if let Some(rest) = lossy.strip_prefix("/var/") {
            return PathBuf::from(format!("/private/var/{rest}"));
        }
    }
    path
}

/// Canonicalize when possible; otherwise resolve via the nearest existing
/// parent so macOS `/var` vs `/private/var` aliases do not break containment.
fn canonical_or_normalize(p: &Path) -> PathBuf {
    let canon = if let Ok(canon) = p.canonicalize() {
        canon
    } else if let Some(parent) = p.parent() {
        if let Ok(parent_canon) = parent.canonicalize() {
            if let Some(name) = p.file_name() {
                parent_canon.join(name)
            } else {
                normalize_path(p)
            }
        } else {
            normalize_path(p)
        }
    } else {
        normalize_path(p)
    };
    harmonize_macos_var_alias(canon)
}

/// Normalize a path lexically by collapsing `.` / `..` components without
/// touching the filesystem. Used as a fallback when canonicalize fails.
fn normalize_path(p: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in p.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                result.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !result.pop() {
                    // Already at the root, keep the `..` to preserve intent
                    result.push("..");
                }
            }
            Component::Normal(part) => result.push(part),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sibling_prefix_is_not_inside() {
        assert!(is_within_dir(Path::new("/a/proj/src"), Path::new("/a/proj")));
        assert!(is_within_dir(Path::new("/a/proj"), Path::new("/a/proj")));
        assert!(!is_within_dir(Path::new("/a/proj2"), Path::new("/a/proj")));
    }

    #[test]
    fn dotdot_cannot_escape() {
        assert!(!is_within_dir(
            Path::new("/a/proj/../secret"),
            Path::new("/a/proj")
        ));
    }
}
