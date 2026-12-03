//! Registry index (`schema: 1`): strict parsing and validation, version selection.
//!
//! ```json
//! { "schema": 1, "updated": "2026-12-01",
//!   "plugins": [ { "name": "docs-skills", "description": "...", "license": "...", "homepage": "...",
//!     "versions": [ { "version": "1.0.0", "url": "docs-skills-1.0.0.tar.gz", "sha256": "<64 hex>",
//!       "size": 1234, "compat": { "pipishrimp": ">=0.0.1", "protocol": 1 },
//!       "provides": { "skills": ["skills/docs-guide"], "commands": ["review"] },
//!       "permissions": { "fs_read": ["{workdir}"], "fs_write": [], "network": [], "exec": false, "env": [] },
//!       "signature": "<optional inline .minisig text>", "signatureUrl": "<optional, like url>" } ],
//!     "suggest": { "commands": ["review"], "keywords": [], "file_globs": [] } } ] }
//! ```
//!
//! Unknown fields are ignored (forward compatibility); required fields, syntax and sizes are enforced.

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

use crate::manifest::{
    check_compat_parts, valid_command_name, valid_plugin_name, Manifest, Permissions,
};
use crate::{MAX_PACKAGE_BYTES, PROTOCOL_VERSION};

pub const INDEX_SCHEMA: u32 = 1;
/// Maximum accepted index size (also enforced while downloading).
pub const MAX_INDEX_BYTES: u64 = 1024 * 1024;
pub const MAX_PLUGINS: usize = 500;
pub const MAX_VERSIONS_PER_PLUGIN: usize = 100;
pub const MAX_DESCRIPTION_CHARS: usize = 500;
pub const MAX_URL_CHARS: usize = 2048;
pub const MAX_LIST_ITEMS: usize = 50;
pub const MAX_ITEM_CHARS: usize = 200;
pub const MAX_SUGGEST_ITEMS: usize = 20;
pub const MAX_SUGGEST_CHARS: usize = 100;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct IndexCompat {
    /// Semver range for the CLI version; absent means any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipishrimp: Option<String>,
    /// Core protocol; absent means any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Provides {
    /// Skill directories, as declared in the manifest (`skills/docs-guide`).
    #[serde(default)]
    pub skills: Vec<String>,
    /// Command names without the slash.
    #[serde(default)]
    pub commands: Vec<String>,
    /// Names of the MCP servers the package starts (each is a background process). Omitted when
    /// the package has none; a package whose manifest declares servers the index did not
    /// advertise is refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Suggest {
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub file_globs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IndexVersion {
    pub version: String,
    /// Absolute https URL, or relative to the index location (see `registry::resolve_location`).
    pub url: String,
    /// sha256 of the `.tar.gz`, 64 lowercase hex characters.
    pub sha256: String,
    pub size: u64,
    #[serde(default)]
    pub compat: IndexCompat,
    #[serde(default)]
    pub provides: Provides,
    #[serde(default)]
    pub permissions: Permissions,
    /// Inline minisign `.minisig` text over the `.tar.gz` (at most 4 KiB). Wins over `signature_url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Where the `.minisig` lives: absolute https URL or relative to the index, like `url`.
    #[serde(
        default,
        rename = "signatureUrl",
        skip_serializing_if = "Option::is_none"
    )]
    pub signature_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IndexPlugin {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    pub versions: Vec<IndexVersion>,
    #[serde(default)]
    pub suggest: Suggest,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Index {
    pub schema: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    pub plugins: Vec<IndexPlugin>,
}

/// `^[0-9a-f]{64}$`
pub fn valid_sha256(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn check_text(what: &str, s: &str, max: usize) -> Result<()> {
    if s.chars().count() > max {
        bail!("{what} is longer than {max} characters");
    }
    if s.chars().any(|c| c.is_control()) {
        bail!("{what} contains control characters");
    }
    Ok(())
}

fn check_list(what: &str, v: &[String], max_items: usize, max_chars: usize) -> Result<()> {
    if v.len() > max_items {
        bail!("{what} has more than {max_items} entries");
    }
    for s in v {
        if s.is_empty() {
            bail!("{what} contains an empty entry");
        }
        check_text(what, s, max_chars)?;
    }
    Ok(())
}

fn check_url(what: &str, u: &str) -> Result<()> {
    if u.is_empty() {
        bail!("{what} is empty");
    }
    if u.chars().count() > MAX_URL_CHARS {
        bail!("{what} is longer than {MAX_URL_CHARS} characters");
    }
    if u.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("{what} contains whitespace or control characters");
    }
    Ok(())
}

/// Inline signature: size and character set only. Whether it is a real signature and whether it
/// verifies is decided at install time and only when the policy looks at signatures, so a broken
/// entry cannot lock `off` users out of the whole registry.
fn check_signature_text(sig: &str) -> Result<()> {
    if sig.len() > crate::signature::MAX_SIGNATURE_BYTES {
        bail!(
            "signature is larger than {} bytes",
            crate::signature::MAX_SIGNATURE_BYTES
        );
    }
    if sig.trim().is_empty() {
        bail!("signature is empty");
    }
    if sig
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r'))
    {
        bail!("signature contains control characters");
    }
    Ok(())
}

impl Index {
    /// Parse and validate an index document. Never panics on hostile input.
    pub fn parse(text: &str) -> Result<Index> {
        if text.len() as u64 > MAX_INDEX_BYTES {
            bail!(
                "registry index is larger than {} KiB",
                MAX_INDEX_BYTES / 1024
            );
        }
        let probe: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| anyhow!("registry index is not valid JSON: {e}"))?;
        match probe.get("schema").and_then(|v| v.as_u64()) {
            Some(1) => {}
            Some(n) => bail!(
                "registry index uses schema {n}; this pipishrimp understands schema {INDEX_SCHEMA} (upgrade pipishrimp)"
            ),
            None => bail!("registry index has no numeric `schema` field"),
        }
        let idx: Index = serde_json::from_value(probe)
            .map_err(|e| anyhow!("registry index is malformed: {e}"))?;
        idx.validate()?;
        Ok(idx)
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema != INDEX_SCHEMA {
            bail!("unsupported index schema {}", self.schema);
        }
        if let Some(u) = &self.updated {
            check_text("`updated`", u, 64)?;
        }
        if self.plugins.len() > MAX_PLUGINS {
            bail!("registry lists more than {MAX_PLUGINS} plugins");
        }
        let mut seen = HashSet::new();
        for p in &self.plugins {
            if !valid_plugin_name(&p.name) {
                bail!(
                    "registry lists an invalid plugin name '{}'",
                    p.name.escape_debug()
                );
            }
            if !seen.insert(p.name.as_str()) {
                bail!("registry lists plugin '{}' twice", p.name);
            }
            p.validate()
                .map_err(|e| anyhow!("plugin '{}': {e}", p.name))?;
        }
        Ok(())
    }

    pub fn find(&self, name: &str) -> Option<&IndexPlugin> {
        self.plugins.iter().find(|p| p.name == name)
    }
}

impl IndexPlugin {
    fn validate(&self) -> Result<()> {
        check_text("description", &self.description, MAX_DESCRIPTION_CHARS)?;
        if let Some(h) = &self.homepage {
            check_url("homepage", h)?;
        }
        if let Some(l) = &self.license {
            check_text("license", l, 100)?;
        }
        if self.versions.is_empty() {
            bail!("has no versions");
        }
        if self.versions.len() > MAX_VERSIONS_PER_PLUGIN {
            bail!("has more than {MAX_VERSIONS_PER_PLUGIN} versions");
        }
        let mut seen = HashSet::new();
        for v in &self.versions {
            v.validate()
                .map_err(|e| anyhow!("version '{}': {e}", v.version.escape_debug()))?;
            if !seen.insert(v.version.as_str()) {
                bail!("version '{}' is listed twice", v.version);
            }
        }
        for c in &self.suggest.commands {
            if !valid_command_name(c.trim_start_matches('/')) {
                bail!(
                    "suggest.commands has an invalid command name '{}'",
                    c.escape_debug()
                );
            }
        }
        if self.suggest.commands.len() > MAX_SUGGEST_ITEMS {
            bail!("suggest.commands has more than {MAX_SUGGEST_ITEMS} entries");
        }
        check_list(
            "suggest.keywords",
            &self.suggest.keywords,
            MAX_SUGGEST_ITEMS,
            MAX_SUGGEST_CHARS,
        )?;
        check_list(
            "suggest.file_globs",
            &self.suggest.file_globs,
            MAX_SUGGEST_ITEMS,
            MAX_SUGGEST_CHARS,
        )?;
        Ok(())
    }

    /// Versions compatible with this CLI and protocol, highest first. Pre-releases are
    /// excluded (they can only be installed by naming them).
    pub fn compatible_versions(&self, cli_version: &str) -> Vec<&IndexVersion> {
        let mut v: Vec<(semver::Version, &IndexVersion)> = self
            .versions
            .iter()
            .filter(|v| v.check_compat(cli_version).is_ok())
            .filter_map(|v| semver::Version::parse(&v.version).ok().map(|s| (s, v)))
            .filter(|(s, _)| s.pre.is_empty())
            .collect();
        v.sort_by(|a, b| b.0.cmp(&a.0));
        v.into_iter().map(|(_, v)| v).collect()
    }

    /// Highest semver version overall (compatible or not), for explanations.
    pub fn newest(&self) -> Option<&IndexVersion> {
        self.versions
            .iter()
            .filter_map(|v| semver::Version::parse(&v.version).ok().map(|s| (s, v)))
            .filter(|(s, _)| s.pre.is_empty())
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, v)| v)
    }

    /// Pick the version to install: `requested` exactly, or the highest compatible one.
    /// The error says why nothing matches.
    pub fn select(&self, requested: Option<&str>, cli_version: &str) -> Result<&IndexVersion> {
        if let Some(req) = requested {
            let v = self
                .versions
                .iter()
                .find(|v| v.version == req)
                .ok_or_else(|| {
                    let mut all: Vec<&str> =
                        self.versions.iter().map(|v| v.version.as_str()).collect();
                    all.sort();
                    anyhow!(
                        "{} has no version {req} (available: {})",
                        self.name,
                        all.join(", ")
                    )
                })?;
            v.check_compat(cli_version).map_err(|e| {
                anyhow!(
                    "{} {req} is not compatible with this pipishrimp: {e:#}",
                    self.name
                )
            })?;
            return Ok(v);
        }
        if let Some(v) = self.compatible_versions(cli_version).first() {
            return Ok(v);
        }
        match self.newest() {
            Some(n) => {
                let why = n
                    .check_compat(cli_version)
                    .err()
                    .map(|e| format!("{e:#}"))
                    .unwrap_or_else(|| "incompatible".into());
                bail!(
                    "no version of {} is compatible with pipishrimp {cli_version} (protocol {PROTOCOL_VERSION}); \
                     the newest, {}, {why}",
                    self.name,
                    n.version
                )
            }
            None => bail!("{} has no installable (non pre-release) version", self.name),
        }
    }
}

impl IndexVersion {
    fn validate(&self) -> Result<()> {
        semver::Version::parse(&self.version).map_err(|e| anyhow!("not a semver version: {e}"))?;
        check_url("url", &self.url)?;
        if let Some(u) = &self.signature_url {
            check_url("signatureUrl", u)?;
        }
        if let Some(sig) = &self.signature {
            check_signature_text(sig)?;
        }
        if !valid_sha256(&self.sha256) {
            bail!("sha256 must be 64 lowercase hex characters");
        }
        if self.size == 0 || self.size > MAX_PACKAGE_BYTES {
            bail!("size must be between 1 and {} bytes", MAX_PACKAGE_BYTES);
        }
        if let Some(r) = &self.compat.pipishrimp {
            check_text("compat.pipishrimp", r, 100)?;
            semver::VersionReq::parse(r)
                .map_err(|e| anyhow!("invalid compat.pipishrimp range '{r}': {e}"))?;
        }
        check_list(
            "provides.skills",
            &self.provides.skills,
            MAX_LIST_ITEMS,
            MAX_ITEM_CHARS,
        )?;
        check_list(
            "provides.commands",
            &self.provides.commands,
            MAX_LIST_ITEMS,
            MAX_ITEM_CHARS,
        )?;
        for c in &self.provides.commands {
            if !valid_command_name(c) {
                bail!(
                    "provides.commands has an invalid command name '{}'",
                    c.escape_debug()
                );
            }
        }
        check_list(
            "provides.mcp_servers",
            &self.provides.mcp_servers,
            MAX_LIST_ITEMS,
            MAX_ITEM_CHARS,
        )?;
        for n in &self.provides.mcp_servers {
            if !crate::mcp::valid_server_name(n) {
                bail!(
                    "provides.mcp_servers has an invalid server name '{}'",
                    n.escape_debug()
                );
            }
        }
        if self.provides.skills.is_empty()
            && self.provides.commands.is_empty()
            && self.provides.mcp_servers.is_empty()
        {
            bail!("provides nothing");
        }
        let p = &self.permissions;
        for (what, v) in [
            ("permissions.fs_read", &p.fs_read),
            ("permissions.fs_write", &p.fs_write),
            ("permissions.network", &p.network),
            ("permissions.env", &p.env),
        ] {
            check_list(what, v, MAX_LIST_ITEMS, MAX_ITEM_CHARS)?;
        }
        Ok(())
    }

    pub fn check_compat(&self, cli_version: &str) -> Result<()> {
        check_compat_parts(
            self.compat.pipishrimp.as_deref(),
            self.compat.protocol,
            cli_version,
        )
    }

    /// Index entry derived from a validated manifest (used by `plugin pack`).
    pub fn describe_manifest(m: &Manifest) -> (IndexCompat, Provides, Permissions) {
        (
            IndexCompat {
                pipishrimp: m.compat.pipishrimp.clone(),
                protocol: m.compat.protocol,
            },
            Provides {
                skills: m.skills.iter().map(|s| s.path.clone()).collect(),
                commands: m.commands.iter().map(|c| c.name.clone()).collect(),
                mcp_servers: m.mcp_servers.iter().map(|d| d.name.clone()).collect(),
            },
            m.permissions.clone(),
        )
    }
}

fn sorted(v: &[String]) -> Vec<&str> {
    let mut x: Vec<&str> = v.iter().map(String::as_str).collect();
    x.sort();
    x
}

/// Canonical form of permissions for comparison (order-insensitive lists).
pub fn permissions_key(p: &Permissions) -> (Vec<&str>, Vec<&str>, Vec<&str>, bool, Vec<&str>) {
    (
        sorted(&p.fs_read),
        sorted(&p.fs_write),
        sorted(&p.network),
        p.exec,
        sorted(&p.env),
    )
}

pub fn permissions_equal(a: &Permissions, b: &Permissions) -> bool {
    permissions_key(a) == permissions_key(b)
}

/// The downloaded manifest must say what the index advertised: name, version, compat,
/// provides and permissions. Any difference refuses the install.
pub fn check_manifest_matches(name: &str, v: &IndexVersion, m: &Manifest) -> Result<()> {
    if m.plugin.name != name {
        bail!(
            "package mismatch: the registry entry is \"{name}\" but the package's plugin.toml says \"{}\"",
            m.plugin.name
        );
    }
    if m.plugin.version != v.version {
        bail!(
            "package mismatch: the registry entry is version {} but the package's plugin.toml says {}",
            v.version,
            m.plugin.version
        );
    }
    if !m.tool_providers.is_empty() {
        bail!(
            "package declares tool providers (a plugin that starts a process and talks to the core), which is not supported from a registry yet; install it from a local directory or package file instead"
        );
    }
    let (compat, provides, perms) = IndexVersion::describe_manifest(m);
    if compat != v.compat {
        bail!(
            "package mismatch: [compat] in plugin.toml differs from what the registry advertised"
        );
    }
    if sorted(&provides.skills) != sorted(&v.provides.skills)
        || sorted(&provides.commands) != sorted(&v.provides.commands)
        || sorted(&provides.mcp_servers) != sorted(&v.provides.mcp_servers)
    {
        bail!("package mismatch: the skills/commands/MCP servers in plugin.toml differ from what the registry advertised");
    }
    if !permissions_equal(&perms, &v.permissions) {
        bail!(
            "package mismatch: the permissions in plugin.toml differ from the permissions the registry advertised; refusing to install.\n  registry:  {}\n  package:   {}",
            permissions_line(&v.permissions),
            permissions_line(&perms)
        );
    }
    Ok(())
}

/// One-line permissions text.
pub fn permissions_line(p: &Permissions) -> String {
    let list = |v: &[String]| {
        if v.is_empty() {
            "none".to_string()
        } else {
            v.join(", ")
        }
    };
    format!(
        "read: {} | write: {} | network: {} | exec: {} | env: {}",
        list(&p.fs_read),
        list(&p.fs_write),
        list(&p.network),
        if p.exec { "yes" } else { "no" },
        list(&p.env)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn ver(v: &str, range: Option<&str>) -> Value {
        let mut c = json!({ "protocol": 1 });
        if let Some(r) = range {
            c["pipishrimp"] = json!(r);
        }
        json!({"version": v, "url": format!("p-{v}.tar.gz"), "sha256": SHA, "size": 100,
               "compat": c, "provides": {"skills": ["skills/a"], "commands": ["rev"]},
               "permissions": {"fs_read": [], "exec": false}})
    }

    fn doc(plugins: Value) -> String {
        json!({"schema": 1, "updated": "2026-01-01", "plugins": plugins}).to_string()
    }

    fn one(versions: Vec<Value>) -> Value {
        json!([{"name": "p", "description": "d", "versions": versions}])
    }

    fn err(text: &str) -> String {
        format!("{:#}", Index::parse(text).unwrap_err())
    }

    #[test]
    fn parses_good_index_and_tolerates_unknown_fields() {
        let mut p = one(vec![ver("1.0.0", Some(">=0.0.1"))]);
        p[0]["future_field"] = json!({"x": 1});
        p[0]["versions"][0]["extra"] = json!(true);
        let mut d: Value = serde_json::from_str(&doc(p)).unwrap();
        d["new_top_level"] = json!([1, 2]);
        let idx = Index::parse(&d.to_string()).unwrap();
        assert_eq!(idx.plugins[0].versions[0].provides.commands, ["rev"]);
        assert_eq!(idx.updated.as_deref(), Some("2026-01-01"));
        // `updated`, description, homepage, suggest are optional
        let min = json!({"schema":1,"plugins":[{"name":"p","versions":[ver("1.0.0", None)]}]});
        assert!(Index::parse(&min.to_string()).is_ok());
    }

    #[test]
    fn rejects_bad_documents() {
        assert!(err("not json").contains("not valid JSON"));
        assert!(err("[]").contains("schema"));
        assert!(err(r#"{"plugins":[]}"#).contains("schema"));
        assert!(err(r#"{"schema":"1","plugins":[]}"#).contains("schema"));
        assert!(err(r#"{"schema":2,"plugins":[]}"#).contains("understands schema 1"));
        assert!(err(r#"{"schema":1}"#).contains("malformed"));
        assert!(err(r#"{"schema":1,"plugins":{}}"#).contains("malformed"));
        let big = format!(
            r#"{{"schema":1,"plugins":[],"pad":"{}"}}"#,
            "x".repeat(1024 * 1024)
        );
        assert!(err(&big).contains("larger than"));
    }

    #[test]
    fn validation_matrix() {
        let bad: Vec<(Value, &str)> = vec![
            (
                json!([{"name":"Bad","versions":[ver("1.0.0",None)]}]),
                "invalid plugin name",
            ),
            (
                json!([{"name":"-x","versions":[ver("1.0.0",None)]}]),
                "invalid plugin name",
            ),
            (json!([{"name":"p"}]), "malformed"),
            (json!([{"name":"p","versions":[]}]), "no versions"),
            (
                json!([{"name":"p","versions":[ver("1.0.0",None)]},{"name":"p","versions":[ver("1.0.0",None)]}]),
                "twice",
            ),
            (
                one(vec![ver("1.0.0", None), ver("1.0.0", None)]),
                "listed twice",
            ),
            (one(vec![ver("one", None)]), "semver"),
            (one(vec![ver("1.0", None)]), "semver"),
            (one(vec![ver("1.0.0", Some("not a range"))]), "range"),
        ];
        for (plugins, want) in bad {
            let e = err(&doc(plugins.clone()));
            assert!(e.contains(want), "{plugins}: {e}");
        }
        let mutate = |f: &dyn Fn(&mut Value)| {
            let mut p = one(vec![ver("1.0.0", None)]);
            f(&mut p[0]["versions"][0]);
            doc(p)
        };
        assert!(err(&mutate(&|v| v["sha256"] = json!("ABC"))).contains("sha256"));
        assert!(err(&mutate(&|v| v["sha256"] = json!(SHA.to_uppercase()))).contains("sha256"));
        assert!(err(&mutate(&|v| v["sha256"] = json!(&SHA[..63]))).contains("sha256"));
        assert!(err(&mutate(&|v| v["size"] = json!(0))).contains("size"));
        assert!(err(&mutate(&|v| v["size"] = json!(11 * 1024 * 1024))).contains("size"));
        assert!(err(&mutate(&|v| v["size"] = json!(-1))).contains("malformed"));
        assert!(err(&mutate(&|v| v["url"] = json!(""))).contains("url"));
        assert!(err(&mutate(&|v| v["url"] = json!("a b"))).contains("whitespace"));
        assert!(err(&mutate(&|v| v["url"] = json!("x".repeat(3000)))).contains("url"));
        assert!(err(&mutate(&|v| v["provides"] = json!({}))).contains("provides nothing"));
        assert!(
            err(&mutate(&|v| v["provides"]["commands"] = json!(["Bad Name"])))
                .contains("command name")
        );
        assert!(err(&mutate(&|v| v["permissions"]["exec"] = json!("yes"))).contains("malformed"));
        assert!(err(&mutate(
            &|v| v["permissions"]["network"] = json!(vec!["h"; 51])
        ))
        .contains("more than"));
        assert!(err(&mutate(&|v| v["permissions"]["env"] = json!(["a\nb"]))).contains("control"));
        // plugin level
        let top = |f: &dyn Fn(&mut Value)| {
            let mut p = one(vec![ver("1.0.0", None)]);
            f(&mut p[0]);
            doc(p)
        };
        assert!(err(&top(&|p| p["description"] = json!("x".repeat(501)))).contains("description"));
        assert!(
            err(&top(&|p| p["suggest"] = json!({"commands":["no spaces"]})))
                .contains("suggest.commands")
        );
        assert!(
            err(&top(&|p| p["suggest"] = json!({"keywords":vec!["k"; 21]})))
                .contains("suggest.keywords")
        );
        assert!(Index::parse(&top(&|p| p["suggest"] = json!({"commands":["/review"]}))).is_ok());
        // counts
        let many: Vec<Value> = (0..501)
            .map(|i| json!({"name": format!("p{i}"), "versions": [ver("1.0.0", None)]}))
            .collect();
        assert!(err(&doc(json!(many))).contains("more than 500"));
        let vs: Vec<Value> = (0..101).map(|i| ver(&format!("1.0.{i}"), None)).collect();
        assert!(err(&doc(one(vs))).contains("more than 100"));
    }

    fn idx(versions: Vec<Value>) -> IndexPlugin {
        Index::parse(&doc(one(versions))).unwrap().plugins.remove(0)
    }

    #[test]
    fn selects_highest_compatible_semver() {
        let p = idx(vec![
            ver("1.2.0", Some(">=0.0.1")),
            ver("1.10.0", Some(">=0.0.1")),
            ver("2.0.0", Some(">=1.0.0")),
            ver("1.11.0-rc.1", Some(">=0.0.1")),
            ver("0.9.0", Some(">=0.0.1")),
        ]);
        // semver, not lexical: 1.10.0 > 1.2.0; 2.0.0 needs a newer CLI; rc excluded
        assert_eq!(p.select(None, "0.0.6").unwrap().version, "1.10.0");
        assert_eq!(p.select(None, "1.0.0").unwrap().version, "2.0.0");
        assert_eq!(p.select(Some("1.2.0"), "0.0.6").unwrap().version, "1.2.0");
        assert_eq!(
            p.select(Some("1.11.0-rc.1"), "0.0.6").unwrap().version,
            "1.11.0-rc.1"
        );
        let e = p.select(Some("2.0.0"), "0.0.6").unwrap_err().to_string();
        assert!(e.contains("not compatible") && e.contains(">=1.0.0"), "{e}");
        let e = p.select(Some("9.9.9"), "0.0.6").unwrap_err().to_string();
        assert!(
            e.contains("no version 9.9.9") && e.contains("available"),
            "{e}"
        );
    }

    #[test]
    fn explains_when_nothing_is_compatible() {
        let p = idx(vec![ver("1.0.0", Some(">=5.0.0"))]);
        let e = p.select(None, "0.0.6").unwrap_err().to_string();
        assert!(
            e.contains("no version of p is compatible")
                && e.contains("1.0.0")
                && e.contains(">=5.0.0"),
            "{e}"
        );
        let mut v = ver("1.0.0", None);
        v["compat"]["protocol"] = json!(2);
        let p = idx(vec![v]);
        let e = p.select(None, "0.0.6").unwrap_err().to_string();
        assert!(e.contains("protocol 2"), "{e}");
        let p = idx(vec![ver("1.0.0-beta.1", None)]);
        assert!(p
            .select(None, "0.0.6")
            .unwrap_err()
            .to_string()
            .contains("no installable"));
    }

    #[test]
    fn prerelease_cli_matches_release_range() {
        let p = idx(vec![ver("1.0.0", Some(">=0.3"))]);
        assert_eq!(p.select(None, "0.3.0-rc.1").unwrap().version, "1.0.0");
    }

    #[test]
    fn manifest_cross_check() {
        let m = Manifest::parse(
            "[plugin]\nname=\"p\"\nversion=\"1.0.0\"\n[compat]\nprotocol=1\n[[skills]]\npath=\"skills/a\"\n[[commands]]\nname=\"rev\"\nfile=\"commands/rev.md\"\n",
        )
        .unwrap();
        let p = idx(vec![ver("1.0.0", None)]);
        let v = &p.versions[0];
        check_manifest_matches("p", v, &m).unwrap();
        assert!(check_manifest_matches("q", v, &m)
            .unwrap_err()
            .to_string()
            .contains("\"q\""));
        let mut v2 = v.clone();
        v2.version = "1.0.1".into();
        assert!(check_manifest_matches("p", &v2, &m)
            .unwrap_err()
            .to_string()
            .contains("1.0.1"));
        let mut v3 = v.clone();
        v3.permissions.network = vec!["evil.example".into()];
        let e = check_manifest_matches("p", &v3, &m)
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("permissions") && e.contains("evil.example"),
            "{e}"
        );
        let mut v4 = v.clone();
        v4.provides.commands.push("extra".into());
        assert!(check_manifest_matches("p", &v4, &m).is_err());
        let mut v5 = v.clone();
        v5.compat.pipishrimp = Some(">=9".into());
        assert!(check_manifest_matches("p", &v5, &m).is_err());
    }

    /// A package that starts background processes must say so in the index: otherwise the consent
    /// shown before the download would hide it, so the install is refused.
    #[test]
    fn mcp_servers_must_be_advertised_by_the_index() {
        let with_server = Manifest::parse(
            "[plugin]\nname=\"p\"\nversion=\"1.0.0\"\n[compat]\nprotocol=1\n[[commands]]\nname=\"rev\"\nfile=\"commands/rev.md\"\n[[mcp_servers]]\nname=\"srv\"\ncommand=\"python3\"\nargs=[\"-V\"]\n",
        )
        .unwrap();
        let p = idx(vec![ver("1.0.0", None)]);
        let v = &p.versions[0];
        // The index advertises commands only: refuse.
        let e = check_manifest_matches("p", v, &with_server)
            .unwrap_err()
            .to_string();
        assert!(e.contains("MCP servers"), "{e}");
        // Advertising the same server names makes it match.
        let mut advertised = v.clone();
        advertised.provides.commands = vec!["rev".into()];
        advertised.provides.skills = vec![];
        advertised.provides.mcp_servers = vec!["srv".into()];
        check_manifest_matches("p", &advertised, &with_server).unwrap();
        // ... and a different name does not.
        advertised.provides.mcp_servers = vec!["other".into()];
        assert!(check_manifest_matches("p", &advertised, &with_server).is_err());
    }

    #[test]
    fn packages_with_tool_providers_are_refused_from_a_registry() {
        let m = Manifest::parse(
            "[plugin]\nname=\"p\"\nversion=\"1.0.0\"\n[compat]\nprotocol=1\n[[commands]]\nname=\"rev\"\nfile=\"commands/rev.md\"\n[[tool_providers]]\nname=\"srv\"\ncommand=\"python3\"\n",
        )
        .unwrap();
        let mut v = idx(vec![ver("1.0.0", None)]).versions[0].clone();
        v.provides.commands = vec!["rev".into()];
        v.provides.skills = vec![];
        let e = check_manifest_matches("p", &v, &m).unwrap_err().to_string();
        assert!(e.contains("not supported from a registry yet"), "{e}");
    }

    #[test]
    fn provides_mcp_servers_are_validated_and_count_as_providing_something() {
        let with = |provides: Value| {
            let mut p = one(vec![ver("1.0.0", None)]);
            p[0]["versions"][0]["provides"] = provides;
            doc(p)
        };
        // Nothing provided at all is refused ...
        assert!(err(&with(json!({}))).contains("provides nothing"));
        // ... a package that only starts an MCP server provides something ...
        let ok = with(json!({"mcp_servers": ["srv"]}));
        let idx = Index::parse(&ok).unwrap();
        assert_eq!(idx.plugins[0].versions[0].provides.mcp_servers, ["srv"]);
        // ... and server names are validated like the manifest does.
        assert!(err(&with(json!({"mcp_servers": ["Bad Name!"]}))).contains("invalid server name"));
    }
}
