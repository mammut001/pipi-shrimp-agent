//! `plugin pack`: validate a plugin directory and write a deterministic `.tar.gz` plus the
//! registry index entry maintainers publish.
//!
//! Deterministic means: entries sorted by path, mtime 0, uid/gid 0, no user/group names, modes
//! 0644/0755, gzip header without name or mtime. The same sources always give the same bytes.

use anyhow::{anyhow, bail, Result};
use flate2::{Compression, GzBuilder};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

use crate::index::{Index, IndexPlugin, IndexVersion, INDEX_SCHEMA};
use crate::manifest::Manifest;
use crate::package::scan;
use crate::state::atomic_write;
use crate::MAX_PACKAGE_BYTES;

#[derive(Debug, Clone)]
pub struct Packed {
    pub file: PathBuf,
    pub sha256: String,
    pub size: u64,
    /// The plugin entry with this one version (what a maintainer merges into the index).
    pub entry: IndexPlugin,
}

/// `base_url`: prefix for the entry's `url` (`https://host/dir/`); without it the url is the
/// bare file name, resolved relative to the index at install time.
pub fn pack(
    dir: &Path,
    out_dir: &Path,
    base_url: Option<&str>,
    reserved_commands: &[String],
) -> Result<Packed> {
    let root = fs::canonicalize(dir)
        .map_err(|e| anyhow!("cannot read plugin directory {}: {e}", dir.display()))?;
    if !root.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    let m = Manifest::load(&root)?;
    for c in &m.commands {
        if reserved_commands.iter().any(|r| r == &c.name) {
            bail!(
                "command /{} is a built-in command and cannot be provided by a plugin",
                c.name
            );
        }
    }
    let files = scan(&root)?;
    m.validate_files(&root)?;
    check_entry_names(&files.files)?;

    let mut tar = tar::Builder::new(Vec::new());
    for rel in &files.files {
        let path = root.join(rel);
        let data = fs::read(&path).map_err(|e| anyhow!("cannot read '{rel}': {e}"))?;
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(if is_executable(&path) { 0o755 } else { 0o644 });
        h.set_mtime(0);
        h.set_uid(0);
        h.set_gid(0);
        h.set_entry_type(tar::EntryType::Regular);
        tar.append_data(&mut h, rel, data.as_slice())
            .map_err(|e| anyhow!("cannot add '{rel}': {e}"))?;
    }
    let tar_bytes = tar.into_inner()?;
    let mut gz = GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), Compression::best());
    std::io::Write::write_all(&mut gz, &tar_bytes)?;
    let bytes = gz.finish()?;
    if bytes.len() as u64 > MAX_PACKAGE_BYTES {
        bail!(
            "the package is {} bytes, larger than the {} MiB limit",
            bytes.len(),
            MAX_PACKAGE_BYTES / (1024 * 1024)
        );
    }
    let sha256: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let file_name = format!("{}-{}.tar.gz", m.plugin.name, m.plugin.version);
    fs::create_dir_all(out_dir)?;
    let file = out_dir.join(&file_name);
    fs::write(&file, &bytes).map_err(|e| anyhow!("cannot write {}: {e}", file.display()))?;

    let (compat, provides, permissions) = IndexVersion::describe_manifest(&m);
    let url = match base_url {
        Some(b) if b.ends_with('/') => format!("{b}{file_name}"),
        Some(b) => format!("{b}/{file_name}"),
        None => file_name,
    };
    let entry = IndexPlugin {
        name: m.plugin.name.clone(),
        description: m.plugin.description.clone(),
        homepage: m.plugin.homepage.clone(),
        license: m.plugin.license.clone(),
        versions: vec![IndexVersion {
            version: m.plugin.version.clone(),
            url,
            sha256: sha256.clone(),
            size: bytes.len() as u64,
            compat,
            provides,
            permissions,
            signature: None,
            signature_url: None,
        }],
        suggest: Default::default(),
    };
    // The entry must itself be a valid registry document.
    let doc = Index {
        schema: INDEX_SCHEMA,
        updated: None,
        plugins: vec![entry.clone()],
    };
    Index::parse(&serde_json::to_string(&doc)?)
        .map_err(|e| anyhow!("the generated registry entry is not valid: {e:#}"))?;
    Ok(Packed {
        file,
        sha256,
        size: bytes.len() as u64,
        entry,
    })
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o100 != 0)
}
#[cfg(not(unix))]
fn is_executable(_p: &Path) -> bool {
    false
}

/// Read a `.minisig` file for `plugin pack --signature`: at most 4 KiB, UTF-8, well-formed
/// (nothing is verified here; that needs a key). Returns the text with a trailing newline.
pub fn read_signature_file(path: &Path) -> Result<String> {
    let bytes = crate::fetch::read_local(path, crate::signature::MAX_SIGNATURE_BYTES as u64)
        .map_err(|e| anyhow!("{e}"))?;
    let text =
        String::from_utf8(bytes).map_err(|_| anyhow!("{} is not a text file", path.display()))?;
    crate::signature::validate_signature_text(&text)
        .map_err(|e| anyhow!("{} is not a valid minisign signature: {e}", path.display()))?;
    Ok(text)
}

/// Embed `signature` (inline) in the single version of a packed entry.
pub fn attach_signature(entry: &mut IndexPlugin, signature: &str) {
    for v in &mut entry.versions {
        v.signature = Some(signature.to_string());
        v.signature_url = None;
    }
}

/// Merge `entry` into the index file at `path` (created when missing): the version is added or
/// replaced, `suggest` of an existing plugin is kept, plugins sort by name and versions by
/// semver. Writes atomically and returns the resulting document.
pub fn merge_into_index(path: &Path, entry: &IndexPlugin, updated: &str) -> Result<Index> {
    let mut idx = match fs::read_to_string(path) {
        Ok(t) => Index::parse(&t)
            .map_err(|e| anyhow!("existing index {} is invalid: {e:#}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Index {
            schema: INDEX_SCHEMA,
            updated: None,
            plugins: vec![],
        },
        Err(e) => bail!("cannot read {}: {e}", path.display()),
    };
    match idx.plugins.iter_mut().find(|p| p.name == entry.name) {
        Some(p) => {
            p.description = entry.description.clone();
            p.homepage = entry.homepage.clone();
            p.license = entry.license.clone();
            for v in &entry.versions {
                let mut v = v.clone();
                // Same bytes re-packed without a signature: the published signature still
                // applies, keep it.
                if let Some(old) = p.versions.iter().find(|o| o.version == v.version) {
                    if old.sha256 == v.sha256 && v.signature.is_none() && v.signature_url.is_none()
                    {
                        v.signature = old.signature.clone();
                        v.signature_url = old.signature_url.clone();
                    }
                }
                p.versions.retain(|o| o.version != v.version);
                p.versions.push(v);
            }
        }
        None => idx.plugins.push(entry.clone()),
    }
    for p in &mut idx.plugins {
        p.versions
            .sort_by_key(|v| semver::Version::parse(&v.version).ok());
    }
    idx.plugins.sort_by(|a, b| a.name.cmp(&b.name));
    idx.updated = Some(updated.to_string());
    idx.validate()?;
    let text = serde_json::to_string_pretty(&idx)? + "\n";
    atomic_write(path, &text)?;
    Ok(idx)
}

/// `YYYY-MM-DD` (UTC) for a Unix timestamp.
pub fn utc_date(unix_secs: u64) -> String {
    let days = (unix_secs / 86400) as i64;
    // Howard Hinnant's civil-from-days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::extract_tar_gz;

    fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/docs-skills")
    }

    #[test]
    fn packs_deterministically_and_extracts_back() {
        let t = tempfile::tempdir().unwrap();
        let a = pack(&fixture(), &t.path().join("a"), None, &[]).unwrap();
        let b = pack(&fixture(), &t.path().join("b"), None, &[]).unwrap();
        assert_eq!(a.sha256, b.sha256);
        assert_eq!(fs::read(&a.file).unwrap(), fs::read(&b.file).unwrap());
        assert_eq!(a.file.file_name().unwrap(), "docs-skills-1.0.0.tar.gz");
        assert_eq!(a.size, fs::metadata(&a.file).unwrap().len());
        let v = &a.entry.versions[0];
        assert_eq!(v.provides.commands, ["review"]);
        assert_eq!(v.url, "docs-skills-1.0.0.tar.gz");
        // the archive extracts with the hardened extractor and matches the source tree
        let x = extract_tar_gz(&fs::read(&a.file).unwrap(), &t.path().join("x")).unwrap();
        assert_eq!(
            crate::package::sha256_tree(&x.root).unwrap(),
            crate::package::sha256_tree(&fixture()).unwrap()
        );
        crate::index::check_manifest_matches("docs-skills", v, &Manifest::load(&x.root).unwrap())
            .unwrap();
    }

    #[test]
    fn base_url_and_reserved_commands() {
        let t = tempfile::tempdir().unwrap();
        let a = pack(&fixture(), t.path(), Some("https://h.example/dl/"), &[]).unwrap();
        assert_eq!(
            a.entry.versions[0].url,
            "https://h.example/dl/docs-skills-1.0.0.tar.gz"
        );
        let a = pack(&fixture(), t.path(), Some("https://h.example/dl"), &[]).unwrap();
        assert_eq!(
            a.entry.versions[0].url,
            "https://h.example/dl/docs-skills-1.0.0.tar.gz"
        );
        let e = pack(&fixture(), t.path(), None, &["review".to_string()]).unwrap_err();
        assert!(e.to_string().contains("built-in"), "{e}");
    }

    #[test]
    fn refuses_invalid_plugins() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("bad");
        fs::create_dir_all(&d).unwrap();
        assert!(pack(&d, t.path(), None, &[]).is_err()); // no manifest
        fs::write(
            d.join("plugin.toml"),
            "[plugin]\nname=\"x\"\nversion=\"1.0.0\"\n",
        )
        .unwrap();
        assert!(pack(&d, t.path(), None, &[])
            .unwrap_err()
            .to_string()
            .contains("provides nothing"));
        assert!(pack(&t.path().join("missing"), t.path(), None, &[]).is_err());
    }

    #[test]
    fn merge_creates_replaces_and_keeps_suggest() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("index.json");
        let p = pack(&fixture(), t.path(), None, &[]).unwrap();
        let idx = merge_into_index(&f, &p.entry, "2026-01-02").unwrap();
        assert_eq!(idx.plugins.len(), 1);
        assert_eq!(idx.updated.as_deref(), Some("2026-01-02"));
        // maintainer adds suggest by hand; a re-pack keeps it
        let mut doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&f).unwrap()).unwrap();
        doc["plugins"][0]["suggest"] = serde_json::json!({"commands": ["review"]});
        fs::write(&f, doc.to_string()).unwrap();
        let mut e2 = p.entry.clone();
        e2.versions[0].version = "1.0.1".into();
        let idx = merge_into_index(&f, &e2, "2026-01-03").unwrap();
        assert_eq!(idx.plugins[0].versions.len(), 2);
        assert_eq!(idx.plugins[0].suggest.commands, ["review"]);
        // same version again replaces, not duplicates
        let idx = merge_into_index(&f, &e2, "2026-01-03").unwrap();
        assert_eq!(idx.plugins[0].versions.len(), 2);
        // a corrupt existing index is an error, not overwritten
        fs::write(&f, "garbage").unwrap();
        assert!(merge_into_index(&f, &p.entry, "x").is_err());
        assert_eq!(fs::read_to_string(&f).unwrap(), "garbage");
    }

    #[test]
    fn dates() {
        assert_eq!(utc_date(0), "1970-01-01");
        assert_eq!(utc_date(951_782_400), "2000-02-29");
        assert_eq!(utc_date(1_798_848_000), "2027-01-02");
    }
}

/// The names the installer's extractor would refuse (a backslash, a drive prefix, `..`, two names
/// that differ only by case) fail here, before a package nobody can install is published.
fn check_entry_names(names: &[String]) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for rel in names {
        let clean = crate::extract::clean_entry_path(rel.as_bytes())
            .map_err(|e| anyhow!("'{rel}' cannot be packed: {e}"))?;
        if !seen.insert(clean.to_lowercase()) {
            bail!("'{rel}' differs only by case from another file; installers reject that");
        }
    }
    Ok(())
}

#[cfg(test)]
mod entry_name_tests {
    use super::check_entry_names;

    #[test]
    fn names_the_installer_would_refuse_are_refused_when_packing() {
        let ok = vec!["plugin.toml".to_string(), "skills/a/SKILL.md".to_string()];
        assert!(check_entry_names(&ok).is_ok());
        for bad in [
            vec!["a\\b.md".to_string()],
            vec!["c:notes.md".to_string()],
            vec!["README.md".to_string(), "readme.md".to_string()],
        ] {
            assert!(check_entry_names(&bad).is_err(), "{bad:?}");
        }
    }
}
