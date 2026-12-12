//! Hardened `.tar.gz` extraction into a fresh directory.
//!
//! Refused: absolute paths, `..`, backslashes and drive prefixes, NUL, symlinks, hardlinks,
//! devices and fifos, duplicate entries (also differing only in case), more than 200 files, more
//! than 10 MiB expanded (the decompressed stream itself is capped, so a gzip bomb stops early).
//! Modes are normalised (0644, or 0755 when the owner-execute bit was set); setuid/setgid/sticky
//! never survive. A single top-level directory is stripped.

use anyhow::{anyhow, bail, Result};
use flate2::read::GzDecoder;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::{MAX_PACKAGE_BYTES, MAX_PACKAGE_FILES};

/// Headroom for tar headers/padding on top of the file bytes.
const STREAM_OVERHEAD: u64 = 2 * 1024 * 1024;

struct Capped<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n as u64 > self.left {
            return Err(io::Error::other(
                "archive expands to more than the allowed size",
            ));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

#[derive(Debug, Clone)]
pub struct Extracted {
    /// Directory holding `plugin.toml` (the temp dir itself or its single top-level directory).
    pub root: PathBuf,
    pub files: usize,
    pub bytes: u64,
}

/// Longest entry name and deepest nesting accepted (the checks per entry walk every prefix).
const MAX_ENTRY_PATH_BYTES: usize = 1024;
const MAX_ENTRY_DEPTH: usize = 32;

/// Normalise a tar path to `a/b/c`, rejecting anything unsafe.
pub fn clean_entry_path(raw: &[u8]) -> Result<String> {
    let s = std::str::from_utf8(raw).map_err(|_| anyhow!("archive entry with a non-UTF-8 name"))?;
    if s.is_empty() {
        bail!("archive entry with an empty name");
    }
    if s.len() > MAX_ENTRY_PATH_BYTES || s.matches('/').count() > MAX_ENTRY_DEPTH {
        bail!(
            "archive entry name is longer than {MAX_ENTRY_PATH_BYTES} bytes or nested deeper than {MAX_ENTRY_DEPTH} levels"
        );
    }
    if s.contains('\0') || s.contains('\\') {
        bail!(
            "archive entry '{}' has forbidden characters (NUL or backslash)",
            s.escape_debug()
        );
    }
    if s.starts_with('/') {
        bail!("archive entry '{s}' is an absolute path");
    }
    if s.as_bytes().get(1) == Some(&b':') && s.as_bytes()[0].is_ascii_alphabetic() {
        bail!("archive entry '{s}' has a drive prefix");
    }
    let mut parts = Vec::new();
    for c in s.split('/') {
        match c {
            "" | "." => {}
            ".." => bail!("archive entry '{s}' contains '..'"),
            c => parts.push(c),
        }
    }
    if parts.is_empty() {
        bail!("archive entry '{s}' has no name");
    }
    Ok(parts.join("/"))
}

/// Extract `archive` (gzip-compressed tar bytes) into `dest`, which must not exist yet.
/// On error the caller deletes `dest`.
pub fn extract_tar_gz(archive: &[u8], dest: &Path) -> Result<Extracted> {
    if dest.exists() {
        bail!("extraction target {} already exists", dest.display());
    }
    fs::create_dir_all(dest)?;
    let gz = Capped {
        inner: GzDecoder::new(archive),
        left: MAX_PACKAGE_BYTES + STREAM_OVERHEAD,
    };
    let mut tar = tar::Archive::new(gz);
    let mut files = HashSet::<String>::new();
    let mut dirs = HashSet::<String>::new();
    let mut seen_lower = HashSet::<String>::new();
    let mut total: u64 = 0;
    let entries = tar
        .entries()
        .map_err(|e| anyhow!("not a valid .tar.gz archive: {e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| anyhow!("corrupt archive: {e}"))?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue; // metadata only
        }
        let raw = entry.path_bytes().into_owned();
        let rel = clean_entry_path(&raw)?;
        let is_dir = kind.is_dir();
        if !(is_dir || kind.is_file()) {
            let what = if kind.is_symlink() {
                "a symlink"
            } else if kind.is_hard_link() {
                "a hardlink"
            } else {
                "not a regular file or directory (device, fifo or other special entry)"
            };
            bail!("archive entry '{rel}' is {what}; refusing the package");
        }
        if !seen_lower.insert(rel.to_lowercase()) {
            bail!("archive has a duplicate entry '{rel}'");
        }
        // a path may not be both a file and a directory
        let mut prefix = String::new();
        let parts: Vec<&str> = rel.split('/').collect();
        for (i, part) in parts.iter().enumerate() {
            if i + 1 == parts.len() {
                break;
            }
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if files.contains(&prefix) {
                bail!("archive entry '{rel}' lies inside the file '{prefix}'");
            }
            dirs.insert(prefix.clone());
        }
        let target = dest.join(&rel);
        if is_dir {
            if files.contains(&rel) {
                bail!("archive entry '{rel}' is both a file and a directory");
            }
            dirs.insert(rel.clone());
            fs::create_dir_all(&target)?;
            set_mode(&target, 0o755);
            continue;
        }
        if dirs.contains(&rel) {
            bail!("archive entry '{rel}' is both a file and a directory");
        }
        if files.len() >= MAX_PACKAGE_FILES {
            bail!("archive has more than {MAX_PACKAGE_FILES} files");
        }
        let declared = entry.header().size().unwrap_or(u64::MAX);
        if total.saturating_add(declared) > MAX_PACKAGE_BYTES {
            bail!(
                "archive expands to more than {} MiB",
                MAX_PACKAGE_BYTES / (1024 * 1024)
            );
        }
        let mode = entry.header().mode().unwrap_or(0o644);
        if let Some(p) = target.parent() {
            fs::create_dir_all(p)?;
        }
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|e| anyhow!("cannot create '{rel}': {e}"))?;
        // Copy at most what the header declared, plus one byte to detect lies.
        let n = io::copy(&mut (&mut entry).take(declared.saturating_add(1)), &mut out)
            .map_err(|e| anyhow!("cannot unpack '{rel}': {e}"))?;
        out.flush()?;
        total += n;
        if total > MAX_PACKAGE_BYTES {
            bail!(
                "archive expands to more than {} MiB",
                MAX_PACKAGE_BYTES / (1024 * 1024)
            );
        }
        set_mode(&target, if mode & 0o100 != 0 { 0o755 } else { 0o644 });
        files.insert(rel);
    }
    if files.is_empty() {
        bail!("the archive contains no files");
    }
    Ok(Extracted {
        root: package_root(dest)?,
        files: files.len(),
        bytes: total,
    })
}

#[cfg(unix)]
fn set_mode(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(p, fs::Permissions::from_mode(mode));
}
#[cfg(not(unix))]
fn set_mode(_p: &Path, _mode: u32) {}

/// The directory with `plugin.toml`: `dest` itself, or its only child directory.
fn package_root(dest: &Path) -> Result<PathBuf> {
    if dest.join("plugin.toml").is_file() {
        return Ok(dest.to_path_buf());
    }
    let mut kids = fs::read_dir(dest)?.collect::<io::Result<Vec<_>>>()?;
    if kids.len() == 1 && kids[0].file_type()?.is_dir() {
        let d = kids.remove(0).path();
        if d.join("plugin.toml").is_file() {
            return Ok(d);
        }
    }
    bail!(
        "the archive has no plugin.toml at its top level (or inside a single top-level directory)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;

    /// Build a tar by writing raw headers so hostile names and types are possible.
    pub(crate) struct Raw(Vec<u8>);

    impl Raw {
        pub(crate) fn new() -> Raw {
            Raw(Vec::new())
        }
        pub(crate) fn entry(
            mut self,
            name: &str,
            kind: u8,
            mode: u32,
            data: &[u8],
            link: &str,
        ) -> Raw {
            let mut h = tar::Header::new_ustar();
            {
                let b = h.as_mut_bytes();
                b[..100].fill(0);
                b[..name.len().min(100)].copy_from_slice(&name.as_bytes()[..name.len().min(100)]);
            }
            h.set_mode(mode);
            h.set_size(data.len() as u64);
            h.set_entry_type(tar::EntryType::new(kind));
            h.set_mtime(0);
            if !link.is_empty() {
                let b = h.as_mut_bytes();
                b[157..157 + link.len()].copy_from_slice(link.as_bytes());
            }
            h.set_cksum();
            self.0.extend_from_slice(h.as_bytes());
            self.0.extend_from_slice(data);
            let pad = (512 - data.len() % 512) % 512;
            self.0.extend(std::iter::repeat_n(0u8, pad));
            self
        }
        pub(crate) fn file(self, name: &str, data: &[u8]) -> Raw {
            self.entry(name, b'0', 0o644, data, "")
        }
        pub(crate) fn finish(mut self) -> Vec<u8> {
            self.0.extend(std::iter::repeat_n(0u8, 1024));
            let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
            gz.write_all(&self.0).unwrap();
            gz.finish().unwrap()
        }
    }

    const TOML: &str = "[plugin]\nname=\"p\"\nversion=\"1.0.0\"\n";

    fn run(archive: &[u8]) -> (tempfile::TempDir, Result<Extracted>) {
        let t = tempfile::tempdir().unwrap();
        let r = extract_tar_gz(archive, &t.path().join("out"));
        (t, r)
    }

    fn err(archive: &[u8]) -> String {
        let (t, r) = run(archive);
        let e = format!("{:#}", r.unwrap_err());
        // nothing escaped the extraction directory
        let names: Vec<_> = fs::read_dir(t.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["out"], "{names:?}");
        e
    }

    #[test]
    fn a_very_long_or_very_deep_entry_name_is_refused() {
        assert!(clean_entry_path("a/b/c.md".as_bytes()).is_ok());
        let long = format!("{}/x", "d".repeat(2000));
        assert!(clean_entry_path(long.as_bytes()).is_err());
        let deep = vec!["d"; 40].join("/");
        assert!(clean_entry_path(deep.as_bytes()).is_err());
    }

    #[test]
    fn happy_path_flat_and_nested() {
        let a = Raw::new()
            .file("plugin.toml", TOML.as_bytes())
            .file("commands/r.md", b"hi")
            .finish();
        let (_t, r) = run(&a);
        let x = r.unwrap();
        assert_eq!(x.files, 2);
        assert!(x.root.join("commands/r.md").is_file());
        // single top-level directory is stripped
        let a = Raw::new()
            .entry("p-1.0.0/", b'5', 0o755, b"", "")
            .file("p-1.0.0/plugin.toml", TOML.as_bytes())
            .file("p-1.0.0/commands/r.md", b"hi")
            .finish();
        let (t, r) = run(&a);
        let x = r.unwrap();
        assert_eq!(x.root, t.path().join("out/p-1.0.0"));
        assert!(x.root.join("plugin.toml").is_file());
        // "./" prefixes (git archive / tar -C . style) are fine
        let a = Raw::new().file("./plugin.toml", TOML.as_bytes()).finish();
        assert!(run(&a).1.is_ok());
    }

    #[test]
    fn rejects_traversal_and_absolute_paths() {
        for (name, want) in [
            ("../evil", "'..'"),
            ("a/../../evil", "'..'"),
            ("a/../b", "'..'"),
            ("/etc/passwd", "absolute"),
            ("C:/x", "drive prefix"),
            ("c:evil", "drive prefix"),
            ("a\\b", "forbidden"),
            ("..\\x", "forbidden"),
        ] {
            let a = Raw::new()
                .file("plugin.toml", TOML.as_bytes())
                .file(name, b"x")
                .finish();
            let e = err(&a);
            assert!(e.contains(want), "{name}: {e}");
        }
    }

    #[test]
    fn rejects_links_and_special_files() {
        for (kind, want) in [
            (b'2', "symlink"),
            (b'1', "hardlink"),
            (b'3', "special"),
            (b'4', "special"),
            (b'6', "special"),
        ] {
            let a = Raw::new()
                .file("plugin.toml", TOML.as_bytes())
                .entry("x", kind, 0o777, b"", "/etc/passwd")
                .finish();
            let e = err(&a);
            assert!(e.contains(want), "{}: {e}", kind as char);
        }
    }

    #[test]
    fn rejects_duplicates_and_file_dir_conflicts() {
        let a = Raw::new()
            .file("plugin.toml", TOML.as_bytes())
            .file("a", b"1")
            .file("a", b"2")
            .finish();
        assert!(err(&a).contains("duplicate"));
        let a = Raw::new()
            .file("plugin.toml", TOML.as_bytes())
            .file("a", b"1")
            .file("./a", b"2")
            .finish();
        assert!(err(&a).contains("duplicate"));
        let a = Raw::new()
            .file("plugin.toml", TOML.as_bytes())
            .file("A", b"1")
            .file("a", b"2")
            .finish();
        assert!(err(&a).contains("duplicate"), "case-insensitive duplicates");
        let a = Raw::new()
            .file("plugin.toml", TOML.as_bytes())
            .file("a", b"1")
            .file("a/b", b"2")
            .finish();
        assert!(err(&a).contains("inside the file"));
        let a = Raw::new()
            .file("plugin.toml", TOML.as_bytes())
            .file("a/b", b"1")
            .file("a", b"2")
            .finish();
        assert!(err(&a).contains("both a file and a directory"));
    }

    #[test]
    fn rejects_too_many_files_and_expansion_bombs() {
        let mut r = Raw::new().file("plugin.toml", TOML.as_bytes());
        for i in 0..200 {
            r = r.file(&format!("f{i}"), b"x");
        }
        assert!(err(&r.finish()).contains("more than 200 files"));
        // exactly 200 files is fine
        let mut r = Raw::new().file("plugin.toml", TOML.as_bytes());
        for i in 0..199 {
            r = r.file(&format!("f{i}"), b"x");
        }
        assert!(run(&r.finish()).1.is_ok());
        // declared and real size over 10 MiB, but tiny when compressed
        let big = vec![0u8; 11 * 1024 * 1024];
        let a = Raw::new()
            .file("plugin.toml", TOML.as_bytes())
            .file("big", &big)
            .finish();
        assert!(
            a.len() < 100 * 1024,
            "compressed bomb is small: {}",
            a.len()
        );
        let e = err(&a);
        assert!(e.contains("10 MiB") || e.contains("expands"), "{e}");
        // many files each under the cap but together over it
        let chunk = vec![0u8; 3 * 1024 * 1024];
        let mut r = Raw::new().file("plugin.toml", TOML.as_bytes());
        for i in 0..4 {
            r = r.file(&format!("c{i}"), &chunk);
        }
        assert!(err(&r.finish()).contains("10 MiB"));
        // a raw gzip stream of zeros (no valid tar) stops at the stream cap
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&vec![0u8; 20 * 1024 * 1024]).unwrap();
        let z = gz.finish().unwrap();
        let (_t, r) = run(&z);
        assert!(r.is_err());
    }

    #[test]
    fn rejects_garbage_and_missing_manifest() {
        assert!(err(b"this is not gzip at all").contains("archive"));
        let a = Raw::new().file("readme.md", b"x").finish();
        assert!(err(&a).contains("plugin.toml"));
        let a = Raw::new().finish();
        assert!(err(&a).contains("no files"));
        // two top-level dirs: no single root
        let a = Raw::new()
            .file("a/plugin.toml", TOML.as_bytes())
            .file("b/x", b"1")
            .finish();
        assert!(err(&a).contains("plugin.toml"));
    }

    #[cfg(unix)]
    #[test]
    fn modes_are_normalised_and_setuid_is_stripped() {
        use std::os::unix::fs::PermissionsExt;
        let a = Raw::new()
            .file("plugin.toml", TOML.as_bytes())
            .entry("suid", b'0', 0o4777, b"x", "")
            .entry("sgid", b'0', 0o2755, b"x", "")
            .entry("sticky", b'0', 0o1666, b"x", "")
            .entry("exec", b'0', 0o750, b"x", "")
            .entry("plain", b'0', 0o600, b"x", "")
            .entry("world", b'0', 0o666, b"x", "")
            .entry("d/", b'5', 0o4777, b"", "")
            .file("d/in", b"x")
            .finish();
        let (_t, r) = run(&a);
        let x = r.unwrap();
        let mode = |n: &str| fs::metadata(x.root.join(n)).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode("suid"), 0o755);
        assert_eq!(mode("sgid"), 0o755);
        assert_eq!(mode("sticky"), 0o644);
        assert_eq!(mode("exec"), 0o755);
        assert_eq!(mode("plain"), 0o644);
        assert_eq!(mode("world"), 0o644);
        assert_eq!(mode("d"), 0o755);
    }

    /// Archives with valid checksums but hostile contents (path tricks, every entry type, odd
    /// modes, link targets): extraction either fails or yields only plain files and directories
    /// inside the target, with no setuid/setgid/sticky bits, and nothing is written next to it.
    #[cfg(unix)]
    #[test]
    fn hostile_entries_never_escape_or_leave_links() {
        use std::os::unix::fs::PermissionsExt;
        const NAMES: &[&str] = &[
            "plugin.toml",
            "a.txt",
            "dir/",
            "dir/b.txt",
            "../evil.txt",
            "../../evil.txt",
            "/abs/evil.txt",
            "a/../../evil.txt",
            "a/./b/../c.txt",
            "C:\\win\\evil.txt",
            "..\\evil.txt",
            "a\\b.txt",
            "dir//x.txt",
            ".",
            "./",
            "..",
            "",
            "A.TXT",
            "a.txt ",
            "a.txt.",
            "é.txt",
            "中文/文件.txt",
            "name-with-\u{202e}-bidi.txt",
            "very/deep/path/that/keeps/going/and/going/file.txt",
            ".git/config",
            "~/evil",
            "a\0b.txt",
        ];
        const LINKS: &[&str] = &["", "../evil", "/etc/passwd", "a.txt", "dir", "../../x"];
        let mut seed: u64 = 0xabad_1dea_5eed_cafe;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut accepted = 0;
        for round in 0..1500 {
            let mut raw = Raw::new();
            for _ in 0..(1 + next() % 6) {
                let name = NAMES[(next() % NAMES.len() as u64) as usize];
                // plain file/dir most of the time, otherwise any type flag
                let kind = match next() % 10 {
                    0 => b'1',
                    1 => b'2',
                    2 => b'3',
                    3 => b'4',
                    4 => b'6',
                    5 => [b'x', b'g', b'L', b'K', b'S', b'7', 0, 255][(next() % 8) as usize],
                    6 => b'5',
                    _ => b'0',
                };
                let mode = [0o644, 0o755, 0o4755, 0o2755, 0o1777, 0o7777, 0o000, 0o777]
                    [(next() % 8) as usize];
                let data: &[u8] = if next() % 3 == 0 { b"" } else { b"payload" };
                let link = LINKS[(next() % LINKS.len() as u64) as usize];
                raw = raw.entry(name, kind, mode, data, link);
            }
            if next() % 2 == 0 {
                raw = raw.file("plugin.toml", TOML.as_bytes());
            }
            let archive = raw.finish();
            let t = tempfile::tempdir().unwrap();
            let out = t.path().join("out");
            let r = extract_tar_gz(&archive, &out);
            // nothing next to `out`
            let siblings: Vec<_> = fs::read_dir(t.path())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(siblings, ["out"], "round {round}: {siblings:?}");
            if r.is_ok() {
                accepted += 1;
            }
            // whatever was written (even by a failed extraction the caller will delete) is inert
            let mut stack = vec![out.clone()];
            while let Some(d) = stack.pop() {
                for e in fs::read_dir(&d).unwrap() {
                    let p = e.unwrap().path();
                    let md = fs::symlink_metadata(&p).unwrap();
                    assert!(p.starts_with(&out), "round {round}: {}", p.display());
                    assert!(
                        !md.file_type().is_symlink(),
                        "round {round}: link {}",
                        p.display()
                    );
                    if md.is_dir() {
                        stack.push(p);
                    } else {
                        assert!(md.is_file(), "round {round}: special file {}", p.display());
                        let mode = md.permissions().mode();
                        assert_eq!(mode & 0o7000, 0, "round {round}: special bits {mode:o}");
                    }
                }
            }
        }
        assert!(
            accepted > 0,
            "no hostile-ish archive was accepted: the fuzz is too destructive"
        );
    }

    #[test]
    fn refuses_existing_destination() {
        let t = tempfile::tempdir().unwrap();
        let a = Raw::new().file("plugin.toml", TOML.as_bytes()).finish();
        assert!(extract_tar_gz(&a, t.path()).is_err());
    }
}
