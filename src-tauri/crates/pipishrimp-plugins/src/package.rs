//! Package file tree: bounded scan, deterministic checksum, safe copy.

use anyhow::{anyhow, bail, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

use crate::{MAX_PACKAGE_BYTES, MAX_PACKAGE_FILES};

/// Directory names never packaged (VCS metadata).
const SKIP_DIRS: &[&str] = &[".git"];
/// Files the desktop drops into any folder it shows. Not copied by new installs, and their
/// appearing afterwards is not tampering. `__pycache__` is deliberately not here: Python would
/// load bytecode from it that no checksum covers.
const JUNK_FILES: &[&str] = &[".DS_Store"];

#[derive(Debug, Clone)]
pub struct PackageScan {
    /// Relative paths (with `/`), sorted.
    pub files: Vec<String>,
    pub total_bytes: u64,
}

/// Walk `root` without following symlinks. Symlinks, special files, more than
/// [`MAX_PACKAGE_FILES`] files or more than [`MAX_PACKAGE_BYTES`] bytes are errors.
pub fn scan(root: &Path) -> Result<PackageScan> {
    let mut out = PackageScan {
        files: vec![],
        total_bytes: 0,
    };
    walk(root, "", false, &mut out)?;
    out.files.sort();
    Ok(out)
}

/// [`scan`] without [`JUNK_FILES`].
fn scan_without_junk(root: &Path) -> Result<PackageScan> {
    let mut out = PackageScan {
        files: vec![],
        total_bytes: 0,
    };
    walk(root, "", true, &mut out)?;
    out.files.sort();
    Ok(out)
}

fn walk(dir: &Path, prefix: &str, skip_junk: bool, out: &mut PackageScan) -> Result<()> {
    let rd = fs::read_dir(dir).map_err(|e| anyhow!("cannot read {}: {e}", dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| anyhow!("cannot read {}: {e}", dir.display()))?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| anyhow!("non-UTF-8 file name in package: {:?}", entry.file_name()))?
            .to_string();
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            bail!("'{rel}' is a symlink; symlinks are not allowed in packages");
        } else if ft.is_dir() {
            if prefix.is_empty() && SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            walk(&entry.path(), &rel, skip_junk, out)?;
        } else if ft.is_file() {
            if skip_junk && JUNK_FILES.contains(&name.as_str()) {
                continue;
            }
            if out.files.len() >= MAX_PACKAGE_FILES {
                bail!("package has more than {MAX_PACKAGE_FILES} files");
            }
            out.total_bytes += entry.metadata()?.len();
            if out.total_bytes > MAX_PACKAGE_BYTES {
                bail!(
                    "package is larger than {} MiB",
                    MAX_PACKAGE_BYTES / (1024 * 1024)
                );
            }
            out.files.push(rel);
        } else {
            bail!("'{rel}' is not a regular file or directory");
        }
    }
    Ok(())
}

/// sha256 over (relative path, length, bytes) of every packaged file in sorted order.
pub fn sha256_tree(root: &Path) -> Result<String> {
    hash_files(root, &scan(root)?)
}

/// [`sha256_tree`] leaving out [`JUNK_FILES`]: what a new install records.
pub fn sha256_tree_without_junk(root: &Path) -> Result<String> {
    hash_files(root, &scan_without_junk(root)?)
}

fn hash_files(root: &Path, s: &PackageScan) -> Result<String> {
    let mut h = Sha256::new();
    for rel in &s.files {
        let data = fs::read(root.join(rel)).map_err(|e| anyhow!("cannot read '{rel}': {e}"))?;
        h.update(rel.as_bytes());
        h.update([0u8]);
        h.update((data.len() as u64).to_le_bytes());
        h.update(&data);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Copy the files [`scan`] accepts, except [`JUNK_FILES`], into `dst` (created).
pub fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    let s = scan_without_junk(src)?;
    fs::create_dir_all(dst)?;
    for rel in &s.files {
        let to = dst.join(rel);
        if let Some(p) = to.parent() {
            fs::create_dir_all(p)?;
        }
        fs::copy(src.join(rel), &to).map_err(|e| anyhow!("cannot copy '{rel}': {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    #[test]
    fn hash_is_stable_and_detects_changes() {
        let t = tempfile::tempdir().unwrap();
        w(&t.path().join("a/b.txt"), "x");
        w(&t.path().join("c.txt"), "y");
        let h1 = sha256_tree(t.path()).unwrap();
        assert_eq!(h1, sha256_tree(t.path()).unwrap());
        assert_eq!(h1.len(), 64);
        w(&t.path().join("c.txt"), "z");
        assert_ne!(h1, sha256_tree(t.path()).unwrap());
    }

    #[test]
    fn copy_matches_hash_and_skips_git() {
        let t = tempfile::tempdir().unwrap();
        w(&t.path().join("src/a/b.txt"), "x");
        w(&t.path().join("src/.git/config"), "secret");
        copy_tree(&t.path().join("src"), &t.path().join("dst")).unwrap();
        assert!(!t.path().join("dst/.git").exists());
        assert_eq!(
            sha256_tree(&t.path().join("src")).unwrap(),
            sha256_tree(&t.path().join("dst")).unwrap()
        );
    }

    #[test]
    fn finder_files_are_not_copied_or_counted_by_the_filtered_hash() {
        let t = tempfile::tempdir().unwrap();
        w(&t.path().join("src/a/b.txt"), "x");
        let clean = sha256_tree(&t.path().join("src")).unwrap();
        w(&t.path().join("src/.DS_Store"), "finder");
        w(&t.path().join("src/a/.DS_Store"), "finder");
        assert_eq!(
            sha256_tree_without_junk(&t.path().join("src")).unwrap(),
            clean
        );
        assert_ne!(sha256_tree(&t.path().join("src")).unwrap(), clean);
        copy_tree(&t.path().join("src"), &t.path().join("dst")).unwrap();
        assert_eq!(sha256_tree(&t.path().join("dst")).unwrap(), clean);
    }

    #[test]
    fn caps() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..=MAX_PACKAGE_FILES {
            w(&t.path().join(format!("f{i}")), "x");
        }
        assert!(scan(t.path())
            .unwrap_err()
            .to_string()
            .contains("more than 200 files"));
        let t = tempfile::tempdir().unwrap();
        for i in 0..11 {
            w(&t.path().join(format!("big{i}")), &"x".repeat(1024 * 1024));
        }
        assert!(scan(t.path()).unwrap_err().to_string().contains("10 MiB"));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_rejected() {
        let t = tempfile::tempdir().unwrap();
        w(&t.path().join("a"), "x");
        std::os::unix::fs::symlink("/etc/hosts", t.path().join("l")).unwrap();
        assert!(scan(t.path()).unwrap_err().to_string().contains("symlink"));
    }
}
