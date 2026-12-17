//! `plugin.toml`: strict parsing and validation.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::{MAX_MANIFEST_BYTES, MAX_PROMPT_FILE_BYTES};

/// Core protocol version a plugin may declare in `[compat] protocol`.
pub const PROTOCOL_VERSION: u32 = 1;
pub const MANIFEST_FILE: &str = "plugin.toml";

const KNOWN_TABLES: &[&str] = &[
    "plugin",
    "compat",
    "skills",
    "commands",
    "mcp_servers",
    "tool_providers",
    "permissions",
];

/// The keys of [`PluginMeta`], for the hint when one is written at the top level.
const PLUGIN_KEYS: &[&str] = &[
    "name",
    "version",
    "description",
    "authors",
    "license",
    "homepage",
];

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PluginMeta {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub authors: Vec<String>,
    pub license: Option<String>,
    pub homepage: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Compat {
    /// Semver range for the CLI version, e.g. `">=0.2"`.
    pub pipishrimp: Option<String>,
    pub protocol: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SkillDecl {
    pub path: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CommandDecl {
    pub name: String,
    pub file: String,
}

/// Declared, shown at install time, not enforced in v1.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    #[serde(default)]
    pub fs_read: Vec<String>,
    #[serde(default)]
    pub fs_write: Vec<String>,
    #[serde(default)]
    pub network: Vec<String>,
    #[serde(default)]
    pub exec: bool,
    #[serde(default)]
    pub env: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub plugin: PluginMeta,
    #[serde(default)]
    pub compat: Compat,
    #[serde(default)]
    pub skills: Vec<SkillDecl>,
    #[serde(default)]
    pub commands: Vec<CommandDecl>,
    #[serde(default)]
    pub mcp_servers: Vec<crate::mcp::McpServerDecl>,
    #[serde(default)]
    pub tool_providers: Vec<crate::tool_provider::ToolProviderDecl>,
    #[serde(default)]
    pub permissions: Permissions,
}

/// `^[a-z0-9][a-z0-9-]{0,63}$`
pub fn valid_plugin_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// `^[a-z][a-z0-9-]{0,31}$`
pub fn valid_command_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// `^[a-z0-9][a-z0-9_-]{0,63}$` (desktop skills may use underscores).
pub fn valid_skill_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-' || *c == b'_')
}

/// A path inside the package: relative, no `..`, no backslash, no drive prefix.
pub fn validate_rel_path(p: &str) -> Result<()> {
    if p.is_empty() {
        bail!("empty path");
    }
    if p.contains('\0') || p.contains('\\') {
        bail!("path '{p}' contains forbidden characters");
    }
    if p.starts_with('/') || p.as_bytes().get(1) == Some(&b':') {
        bail!("path '{p}' must be relative to the package (absolute paths are not allowed)");
    }
    for c in Path::new(p).components() {
        match c {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir => bail!("path '{p}' must not contain '..'"),
            _ => bail!("path '{p}' must be relative to the package"),
        }
    }
    Ok(())
}

impl Manifest {
    /// Parse and validate the text of a `plugin.toml` (no filesystem access).
    pub fn parse(text: &str) -> Result<Manifest> {
        if text.len() as u64 > MAX_MANIFEST_BYTES {
            bail!("manifest is larger than {} KiB", MAX_MANIFEST_BYTES / 1024);
        }
        let value: toml::Value = toml::from_str(text).context("invalid plugin.toml")?;
        let table = value
            .as_table()
            .ok_or_else(|| anyhow!("plugin.toml must be a table"))?;
        for key in table.keys() {
            if !KNOWN_TABLES.contains(&key.as_str()) {
                if PLUGIN_KEYS.contains(&key.as_str()) {
                    bail!("`{key}` belongs under a `[plugin]` table in plugin.toml: put a `[plugin]` line above it");
                }
                bail!("unknown key `{key}` in plugin.toml");
            }
        }
        let m: Manifest = value
            .try_into()
            .map_err(|e| anyhow!("invalid plugin.toml: {e}"))?;
        m.validate()?;
        Ok(m)
    }

    fn validate(&self) -> Result<()> {
        let p = &self.plugin;
        if !valid_plugin_name(&p.name) {
            bail!("invalid plugin name '{}': use lowercase letters, digits and '-' (max 64, not starting with '-')", p.name);
        }
        semver::Version::parse(&p.version)
            .map_err(|e| anyhow!("invalid plugin version '{}': {e}", p.version))?;
        if let Some(range) = &self.compat.pipishrimp {
            semver::VersionReq::parse(range)
                .map_err(|e| anyhow!("invalid [compat] pipishrimp range '{range}': {e}"))?;
        }
        if self.skills.is_empty()
            && self.commands.is_empty()
            && self.mcp_servers.is_empty()
            && self.tool_providers.is_empty()
        {
            bail!("plugin provides nothing: declare at least one [[skills]], [[commands]], [[mcp_servers]] or [[tool_providers]] entry");
        }
        crate::mcp::validate_decls(&self.mcp_servers)?;
        crate::tool_provider::validate_decls(&p.name, &self.tool_providers)?;
        for tp in &self.tool_providers {
            if self.mcp_servers.iter().any(|m| m.name == tp.name) {
                bail!(
                    "tool provider '{}' has the same name as an MCP server of this plugin (they share log files and status)",
                    tp.name
                );
            }
        }
        let mut seen_paths = Vec::new();
        for s in &self.skills {
            validate_rel_path(&s.path).with_context(|| "in [[skills]]".to_string())?;
            let norm = s.path.trim_end_matches('/').to_string();
            if seen_paths.contains(&norm) {
                bail!("skill path '{}' declared twice", s.path);
            }
            seen_paths.push(norm);
        }
        let mut seen_names: Vec<&str> = Vec::new();
        for c in &self.commands {
            if !valid_command_name(&c.name) {
                bail!("invalid command name '{}': use lowercase letters, digits and '-' (max 32, starting with a letter)", c.name);
            }
            validate_rel_path(&c.file).with_context(|| format!("in command '{}'", c.name))?;
            if seen_names.contains(&c.name.as_str()) {
                bail!("command '{}' declared twice", c.name);
            }
            seen_names.push(&c.name);
        }
        Ok(())
    }

    /// Read `<root>/plugin.toml` (size-capped, must not be a symlink) and parse it.
    pub fn load(root: &Path) -> Result<Manifest> {
        let path = root.join(MANIFEST_FILE);
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| anyhow!("cannot read {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            bail!("{MANIFEST_FILE} must not be a symlink");
        }
        if !meta.is_file() {
            bail!("{MANIFEST_FILE} is not a regular file");
        }
        if meta.len() > MAX_MANIFEST_BYTES {
            bail!("manifest is larger than {} KiB", MAX_MANIFEST_BYTES / 1024);
        }
        let text = fs::read_to_string(&path)
            .map_err(|e| anyhow!("cannot read {}: {e}", path.display()))?;
        Manifest::parse(&text)
    }

    /// Check `[compat]` against the running CLI version and core protocol.
    pub fn check_compat(&self, cli_version: &str) -> Result<()> {
        check_compat_parts(
            self.compat.pipishrimp.as_deref(),
            self.compat.protocol,
            cli_version,
        )
    }

    /// Verify that every declared file exists inside `root` with sane type and size.
    /// Symlink components are refused outright.
    pub fn validate_files(&self, root: &Path) -> Result<()> {
        let canon_root = fs::canonicalize(root)
            .map_err(|e| anyhow!("cannot resolve {}: {e}", root.display()))?;
        for s in &self.skills {
            let dir = inside(root, &canon_root, &s.path)?;
            if !dir.is_dir() {
                bail!("skill path '{}' is not a directory", s.path);
            }
            let md = inside(
                root,
                &canon_root,
                &format!("{}/SKILL.md", s.path.trim_end_matches('/')),
            )
            .with_context(|| format!("skill '{}' needs a SKILL.md", s.path))?;
            check_prompt_file(&md, &format!("{}/SKILL.md", s.path))?;
        }
        for c in &self.commands {
            let f = inside(root, &canon_root, &c.file)
                .with_context(|| format!("command '{}'", c.name))?;
            if f.extension().and_then(|e| e.to_str()) != Some("md") {
                bail!("command '{}': file '{}' must be a .md file", c.name, c.file);
            }
            check_prompt_file(&f, &c.file)?;
        }
        crate::mcp::check_files(&self.mcp_servers, root)?;
        crate::tool_provider::check_files(&self.tool_providers, root)?;
        Ok(())
    }

    /// Short "3 skills, 1 command" text.
    pub fn provides(&self) -> String {
        let n = |k: usize, w: &str| format!("{k} {w}{}", if k == 1 { "" } else { "s" });
        let mut parts = Vec::new();
        if !self.skills.is_empty() {
            parts.push(n(self.skills.len(), "skill"));
        }
        if !self.commands.is_empty() {
            parts.push(n(self.commands.len(), "command"));
        }
        if !self.mcp_servers.is_empty() {
            parts.push(n(self.mcp_servers.len(), "MCP server"));
        }
        if !self.tool_providers.is_empty() {
            parts.push(n(self.tool_providers.len(), "tool provider"));
        }
        parts.join(", ")
    }
}

fn check_prompt_file(path: &Path, shown: &str) -> Result<()> {
    let meta = fs::metadata(path).map_err(|e| anyhow!("{shown}: {e}"))?;
    if !meta.is_file() {
        bail!("{shown} is not a regular file");
    }
    if meta.len() > MAX_PROMPT_FILE_BYTES {
        bail!(
            "{shown} is larger than {} KiB",
            MAX_PROMPT_FILE_BYTES / 1024
        );
    }
    Ok(())
}

/// Compatibility of a `(pipishrimp range, protocol)` pair with the running CLI. Shared by
/// manifests and registry index entries.
pub fn check_compat_parts(
    range: Option<&str>,
    protocol: Option<u32>,
    cli_version: &str,
) -> Result<()> {
    if let Some(p) = protocol {
        if p != PROTOCOL_VERSION {
            bail!("needs core protocol {p}, this pipishrimp speaks protocol {PROTOCOL_VERSION}");
        }
    }
    if let Some(range) = range {
        let req = semver::VersionReq::parse(range)
            .map_err(|e| anyhow!("invalid [compat] pipishrimp range '{range}': {e}"))?;
        let v = semver::Version::parse(cli_version)
            .map_err(|e| anyhow!("cannot parse running version '{cli_version}': {e}"))?;
        // A pre-release build of a matching version (0.3.0-rc.1 vs >=0.3) still counts.
        let release = semver::Version::new(v.major, v.minor, v.patch);
        if !req.matches(&v) && !req.matches(&release) {
            bail!("needs pipishrimp {range}, this is {cli_version}");
        }
    }
    Ok(())
}

/// Resolve `rel` under `root`, refusing symlink components and anything whose
/// canonical form leaves the package.
pub fn inside(root: &Path, canon_root: &Path, rel: &str) -> Result<PathBuf> {
    validate_rel_path(rel)?;
    let mut cur = root.to_path_buf();
    for c in Path::new(rel).components() {
        if let Component::Normal(part) = c {
            cur.push(part);
            let m = fs::symlink_metadata(&cur)
                .map_err(|_| anyhow!("'{rel}' does not exist in the package"))?;
            if m.file_type().is_symlink() {
                bail!("'{rel}' goes through a symlink; symlinks are not allowed in packages");
            }
        }
    }
    let canon =
        fs::canonicalize(&cur).map_err(|_| anyhow!("'{rel}' does not exist in the package"))?;
    if !canon.starts_with(canon_root) {
        bail!("'{rel}' resolves outside the package");
    }
    Ok(cur)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
[plugin]
name = "docs-skills"
version = "1.2.0"
description = "d"

[compat]
pipishrimp = ">=0.2"
protocol = 1

[[skills]]
path = "skills/a"

[[commands]]
name = "review"
file = "commands/review.md"

[permissions]
fs_read = ["{workdir}"]
"#;

    fn err(t: &str) -> String {
        format!("{:#}", Manifest::parse(t).unwrap_err())
    }

    #[test]
    fn valid_manifest() {
        let m = Manifest::parse(GOOD).unwrap();
        assert_eq!(m.plugin.name, "docs-skills");
        assert_eq!(m.provides(), "1 skill, 1 command");
        assert_eq!(m.permissions.fs_read, vec!["{workdir}"]);
        m.check_compat("0.5.1").unwrap();
        assert!(m
            .check_compat("0.1.0")
            .unwrap_err()
            .to_string()
            .contains(">=0.2"));
        m.check_compat("0.2.0-rc.1").unwrap();
    }

    #[test]
    fn names() {
        for bad in ["", "Bad", "-x", "a_b", "a b", &"a".repeat(65)] {
            assert!(!valid_plugin_name(bad), "{bad}");
        }
        assert!(
            valid_plugin_name("a")
                && valid_plugin_name("0a-b")
                && valid_plugin_name(&"a".repeat(64))
        );
        for bad in ["", "1a", "A", "a_b", &"a".repeat(33)] {
            assert!(!valid_command_name(bad), "{bad}");
        }
        assert!(valid_command_name("review-2"));
        let t = GOOD.replace("docs-skills", "Docs_Skills");
        assert!(err(&t).contains("invalid plugin name"));
        let t = GOOD.replace("name = \"review\"", "name = \"Review\"");
        assert!(err(&t).contains("invalid command name"));
    }

    #[test]
    fn bad_semver_and_range() {
        assert!(err(&GOOD.replace("1.2.0", "1.2")).contains("invalid plugin version"));
        assert!(err(&GOOD.replace(">=0.2", "banana")).contains("range"));
    }

    #[test]
    fn path_rules() {
        for bad in ["../x", "a/../../x", "/etc/passwd", "C:/x", "a\\b", ""] {
            assert!(validate_rel_path(bad).is_err(), "{bad}");
        }
        validate_rel_path("skills/a").unwrap();
        validate_rel_path("./skills/a").unwrap();
        assert!(err(&GOOD.replace("skills/a", "../outside")).contains("'..'"));
        assert!(err(&GOOD.replace("commands/review.md", "/abs/review.md")).contains("absolute"));
    }

    #[test]
    fn unsupported_and_unknown_tables() {
        let t = format!("{GOOD}\n[hooks]\nx = 1\n");
        assert!(err(&t).contains("unknown key `hooks`"));
        let t = GOOD.replace("[compat]", "[compat]\nfoo = 1");
        assert!(err(&t).contains("foo"));
    }

    #[test]
    fn plugin_keys_at_the_top_level_point_to_the_plugin_table() {
        for key in PLUGIN_KEYS {
            let e = err(&format!("{key} = \"x\"\n"));
            assert!(e.contains("belongs under a `[plugin]` table"), "{e}");
        }
        assert!(err("nmae = \"x\"\n").contains("unknown key `nmae`"));
    }

    #[test]
    fn rejects_empty_duplicates_and_oversize() {
        assert!(err("[plugin]\nname=\"a\"\nversion=\"1.0.0\"\n").contains("provides nothing"));
        let t = format!("{GOOD}\n[[commands]]\nname = \"review\"\nfile = \"commands/x.md\"\n");
        assert!(err(&t).contains("declared twice"));
        let big = format!("{GOOD}\n# {}", "x".repeat(70_000));
        assert!(err(&big).contains("larger than 64 KiB"));
    }

    #[test]
    fn compat_protocol_mismatch() {
        let m = Manifest::parse(&GOOD.replace("protocol = 1", "protocol = 2")).unwrap();
        assert!(m
            .check_compat("0.5.0")
            .unwrap_err()
            .to_string()
            .contains("protocol"));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        std::fs::write(out.path().join("SKILL.md"), "x").unwrap();
        std::fs::create_dir_all(t.path().join("skills")).unwrap();
        std::os::unix::fs::symlink(out.path(), t.path().join("skills/a")).unwrap();
        std::fs::create_dir_all(t.path().join("commands")).unwrap();
        std::fs::write(t.path().join("commands/review.md"), "r").unwrap();
        let m = Manifest::parse(GOOD).unwrap();
        let e = format!("{:#}", m.validate_files(t.path()).unwrap_err());
        assert!(e.contains("symlink"), "{e}");
    }

    #[test]
    fn oversize_and_missing_files() {
        let t = tempfile::tempdir().unwrap();
        let m = Manifest::parse(GOOD).unwrap();
        assert!(m.validate_files(t.path()).is_err());
        std::fs::create_dir_all(t.path().join("skills/a")).unwrap();
        std::fs::write(t.path().join("skills/a/SKILL.md"), vec![b'x'; 300 * 1024]).unwrap();
        std::fs::create_dir_all(t.path().join("commands")).unwrap();
        std::fs::write(t.path().join("commands/review.md"), "r").unwrap();
        let e = format!("{:#}", m.validate_files(t.path()).unwrap_err());
        assert!(e.contains("larger than 256 KiB"), "{e}");
        std::fs::write(t.path().join("skills/a/SKILL.md"), "ok").unwrap();
        m.validate_files(t.path()).unwrap();
    }
}
