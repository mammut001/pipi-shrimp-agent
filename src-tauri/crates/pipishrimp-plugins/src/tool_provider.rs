//! `[[tool_providers]]` in `plugin.toml` (phase 4): a plugin ships an executable that the core
//! spawns through the phase-3 supervisor and talks to over that child's stdio with the core
//! protocol's restricted Plugin role. Declarations, validation, command resolution (shared with
//! `[[mcp_servers]]`), the `{platform}` placeholder and the consent text live here. Nothing here
//! starts a process.

use anyhow::{anyhow, bail, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::mcp::{
    command_line_of, command_ref_of, resolve_command_str, substitute, validate_process_fields,
    CommandRef, McpToolDecl, Placeholders, ProcessFields, DEFAULT_TIMEOUT_SECS,
};

/// One provider per plugin: the plugin name is the connection identity and the tool namespace
/// (`<plugin>__<tool>`), exactly as the core's Plugin role defines it.
pub const MAX_PROVIDERS_PER_PLUGIN: usize = 1;

/// Provider namespaces the core refuses (`pipishrimp_core::capability`); checked here so an
/// install fails early instead of the provider failing to attach at runtime. The runtime tests
/// compare this list with the core's.
pub const RESERVED_NAMESPACES: &[&str] = &[
    "browser", "mcp", "core", "builtin", "system", "tool", "tools", "agent",
];

/// Ceiling for the permission mode of sessions a provider starts. Order, most to least
/// permissive: `allow-all`, `ask`, `allow-read-only`, `deny`.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub enum PermissionCeiling {
    #[serde(rename = "deny")]
    Deny,
    #[serde(rename = "allow-read-only")]
    AllowReadOnly,
    #[serde(rename = "ask")]
    Ask,
    #[serde(rename = "allow-all")]
    AllowAll,
}

impl PermissionCeiling {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deny => "deny",
            Self::AllowReadOnly => "allow-read-only",
            Self::Ask => "ask",
            Self::AllowAll => "allow-all",
        }
    }
}

impl std::fmt::Display for PermissionCeiling {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToolProviderDecl {
    /// `^[a-z0-9][a-z0-9-]{0,31}$`; labels the process (logs, `plugin info`).
    pub name: String,
    /// A bare executable name (looked up on PATH) or a path inside the package. May contain
    /// `{platform}` (`<os>-<arch>`, e.g. `macos-aarch64`, `linux-x86_64`).
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Literal environment passed on top of the scrubbed base environment.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Per-call timeout (default 60 s for the process handshake; calls use the core's timeout).
    pub timeout_secs: Option<u64>,
    /// Tools are visible only in sessions the provider itself started.
    #[serde(default)]
    pub session_scoped: bool,
    /// May `session.create` (and drive turns of those sessions).
    #[serde(default)]
    pub may_create_sessions: bool,
    /// Ceiling for the permission mode of its sessions; `ask` when absent.
    pub max_permission_mode: Option<PermissionCeiling>,
    /// Risk claims per tool; the core clamps them (unlisted = not read-only, high risk).
    #[serde(default)]
    pub tools: Vec<McpToolDecl>,
}

/// `<os>-<arch>` of the running binary (`macos-aarch64`, `linux-x86_64`, ...).
pub fn current_platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

impl ToolProviderDecl {
    pub fn timeout_secs(&self) -> u64 {
        self.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS)
    }

    /// The permission ceiling the core scope gets.
    pub fn ceiling(&self) -> PermissionCeiling {
        self.max_permission_mode.unwrap_or(PermissionCeiling::Ask)
    }

    /// `command` with `{platform}` replaced (no other placeholder exists in a command).
    pub fn expanded_command(&self, platform: &str) -> String {
        self.command.replace("{platform}", platform)
    }

    pub fn command_ref(&self) -> CommandRef<'_> {
        command_ref_of(&self.command)
    }

    /// `command arg arg` for consent / info / doctor (as written, with `{platform}`).
    pub fn command_line(&self) -> String {
        command_line_of(&self.command, &self.args)
    }

    pub fn resolved_args(&self, ph: &Placeholders<'_>) -> Vec<String> {
        self.args.iter().map(|a| substitute(a, ph)).collect()
    }

    pub fn resolved_env(&self, ph: &Placeholders<'_>) -> BTreeMap<String, String> {
        self.env
            .iter()
            .map(|(k, v)| (k.clone(), substitute(v, ph)))
            .collect()
    }

    /// Resolve the executable for `platform`: a packaged file (exists, regular, inside the
    /// package, no symlinks, executable) or a bare name on `path_var`.
    pub fn resolve(
        &self,
        plugin_root: &Path,
        path_var: Option<&OsStr>,
        platform: &str,
    ) -> Result<PathBuf> {
        let cmd = self.expanded_command(platform);
        resolve_command_str(&cmd, plugin_root, path_var).map_err(|e| {
            if self.command.contains("{platform}") {
                anyhow!("no usable build for this platform ({platform}): {e:#}")
            } else {
                e
            }
        })
    }
}

/// Manifest-level validation (no filesystem access).
pub fn validate_decls(plugin_name: &str, providers: &[ToolProviderDecl]) -> Result<()> {
    if providers.is_empty() {
        return Ok(());
    }
    if providers.len() > MAX_PROVIDERS_PER_PLUGIN {
        bail!(
            "more than {MAX_PROVIDERS_PER_PLUGIN} [[tool_providers]] entry (the plugin name is the tool namespace, so a plugin has one provider)"
        );
    }
    if !crate::mcp::valid_server_name(plugin_name) {
        bail!(
            "a plugin with [[tool_providers]] must have a name of at most 32 lowercase letters, digits and '-' (it is the tool namespace); '{plugin_name}' does not qualify"
        );
    }
    if RESERVED_NAMESPACES.contains(&plugin_name) {
        bail!("plugin name '{plugin_name}' is reserved as a tool namespace; a plugin with [[tool_providers]] must use another name");
    }
    for p in providers {
        // `{platform}` is the only placeholder of a command; check the expansion for a sample.
        let sample = p.expanded_command("linux-x86_64");
        if sample.contains('{') || sample.contains('}') {
            bail!(
                "in [[tool_providers]] '{}': command '{}' has an unknown placeholder (only {{platform}} is supported)",
                p.name,
                p.command
            );
        }
        if p.command.contains("{platform}") && !p.command.contains('/') {
            bail!(
                "in [[tool_providers]] '{}': a {{platform}} command must be a path inside the package (for example bin/provider-{{platform}})",
                p.name
            );
        }
        validate_process_fields(
            "[[tool_providers]]",
            "tool provider",
            &ProcessFields {
                name: &p.name,
                command: &sample,
                args: &p.args,
                env: &p.env,
                timeout_secs: p.timeout_secs,
                tools: &p.tools,
            },
        )?;
        if p.session_scoped && !p.may_create_sessions {
            bail!(
                "in [[tool_providers]] '{}': session_scoped needs may_create_sessions = true (its tools would never be visible)",
                p.name
            );
        }
    }
    Ok(())
}

/// File checks used by `Manifest::validate_files` (install and every load): packaged
/// commands must exist for THIS platform and be executable. Bare commands are only checked
/// by `doctor`.
pub fn check_files(providers: &[ToolProviderDecl], root: &Path) -> Result<()> {
    check_files_for(providers, root, &current_platform())
}

pub fn check_files_for(providers: &[ToolProviderDecl], root: &Path, platform: &str) -> Result<()> {
    for p in providers {
        if let CommandRef::Package(_) = command_ref_of(&p.expanded_command(platform)) {
            p.resolve(root, None, platform)
                .map_err(|e| anyhow!("tool provider '{}': {e}", p.name))?;
        }
    }
    Ok(())
}

/// Consent / info lines for the declared providers.
pub fn summary_lines(providers: &[ToolProviderDecl]) -> Vec<String> {
    let mut out = Vec::new();
    for p in providers {
        out.push(format!("{}: {}", p.name, p.command_line()));
        if !p.env.is_empty() {
            let keys: Vec<&str> = p.env.keys().map(String::as_str).collect();
            out.push(format!("  env set by the plugin: {}", keys.join(", ")));
        }
        if p.may_create_sessions {
            out.push(format!(
                "  can start model sessions on your behalf (their tool calls still go through the permission gate; max permission mode: {})",
                p.ceiling()
            ));
        }
        if p.session_scoped {
            out.push("  its tools are visible only in the sessions it starts".to_string());
        }
        if !p.tools.is_empty() {
            let desc: Vec<String> = p
                .tools
                .iter()
                .map(|t| {
                    format!(
                        "{}{}",
                        t.name,
                        if t.read_only == Some(true) {
                            " (claims read-only)"
                        } else {
                            ""
                        }
                    )
                })
                .collect();
            out.push(format!("  declared tools: {}", desc.join(", ")));
        }
    }
    out
}

/// The tool-provider part of the install consent text (empty without providers).
pub fn consent_block(providers: &[ToolProviderDecl]) -> String {
    consent_block_lines(&summary_lines(providers))
}

pub fn consent_block_lines(lines: &[String]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut s = String::from(
        "    tool providers (each starts a background process on your machine and offers tools to the model):\n",
    );
    for line in lines {
        s.push_str(&format!("      {line}\n"));
    }
    s
}

/// One tool provider of an enabled, verified plugin (from [`crate::PluginRegistry`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolProviderEntry {
    pub plugin: String,
    pub version: String,
    /// Installed package directory.
    pub root: PathBuf,
    /// The package checksum, so a reinstall of the same version with other files is not the
    /// same entry.
    pub sha256: String,
    pub decl: ToolProviderDecl,
    /// Parent environment variables the manifest asks to pass through (`permissions.env`).
    pub permissions_env: Vec<String>,
    /// The user's values for some of those (`pipishrimp plugin env`), used instead of the parent's.
    pub user_env: std::collections::BTreeMap<String, String>,
}

#[cfg(test)]
mod tests {
    use crate::manifest::Manifest;
    use anyhow::Result;

    const BASE: &str = "[plugin]\nname = \"p\"\nversion = \"1.0.0\"\n";

    fn parse(extra: &str) -> Result<Manifest> {
        Manifest::parse(&format!("{BASE}{extra}"))
    }
    fn err(extra: &str) -> String {
        format!("{:#}", parse(extra).unwrap_err())
    }
    fn prov(extra: &str) -> String {
        format!("[[tool_providers]]\nname = \"main\"\n{extra}")
    }

    #[test]
    fn accepts_a_full_provider() {
        let m = parse(&prov(
            r#"command = "./bin/provider"
args = ["--workdir", "{workdir}", "--plugin-dir", "{plugin_dir}"]
env = { A = "b" }
timeout_secs = 20
session_scoped = true
may_create_sessions = true
max_permission_mode = "allow-read-only"
tools = [{ name = "echo", read_only = true, risk = "low" }, { name = "slow" }]
"#,
        ))
        .unwrap();
        let d = &m.tool_providers[0];
        assert_eq!(d.name, "main");
        assert!(d.session_scoped && d.may_create_sessions);
        assert_eq!(d.ceiling().as_str(), "allow-read-only");
        assert_eq!(d.timeout_secs(), 20);
        assert_eq!(d.tools.len(), 2);
        assert_eq!(m.provides(), "1 tool provider");
    }

    #[test]
    fn defaults_are_conservative() {
        let m = parse(&prov("command = \"python3\"\n")).unwrap();
        let d = &m.tool_providers[0];
        assert!(!d.session_scoped && !d.may_create_sessions);
        assert_eq!(d.ceiling().as_str(), "ask");
        assert_eq!(d.timeout_secs(), 60);
    }

    #[test]
    fn validation_matrix() {
        for (extra, needle) in [
            ("command = \"x\"\nbogus = 1\n", "unknown field"),
            ("", "command"),
            ("command = \"../evil\"\n", "'..'"),
            ("command = \"bin/../../evil\"\n", "'..'"),
            ("command = \"/bin/sh\"\n", "relative to the package"),
            ("command = \"-rf\"\n", "neither a plain executable"),
            ("command = \"a b\"\n", "neither a plain executable"),
            ("command = \"bin/\"\n", "must name a file"),
            ("command = \"bin/x-{platfrm}\"\n", "unknown placeholder"),
            ("command = \"{platform}\"\n", "path inside the package"),
            ("command = \"python3\"\ntimeout_secs = 0\n", "timeout_secs"),
            (
                "command = \"python3\"\ntimeout_secs = 301\n",
                "timeout_secs",
            ),
            (
                "command = \"python3\"\nmax_permission_mode = \"root\"\n",
                "unknown variant",
            ),
            (
                "command = \"python3\"\nsession_scoped = true\n",
                "needs may_create_sessions",
            ),
            (
                "command = \"python3\"\nenv = { \"bad name\" = \"x\" }\n",
                "invalid env",
            ),
            (
                "command = \"python3\"\ntools = [{ name = \"a\" }, { name = \"a\" }]\n",
                "declared twice",
            ),
            (
                "command = \"python3\"\ntools = [{ name = \"a\", risk = \"extreme\" }]\n",
                "unknown variant",
            ),
        ] {
            let e = err(&prov(extra));
            assert!(e.contains(needle), "{extra:?}: {e}");
        }
        let many = "[[tool_providers]]\nname=\"a\"\ncommand=\"python3\"\n[[tool_providers]]\nname=\"b\"\ncommand=\"python3\"\n";
        assert!(err(many).contains("one provider"), "{}", err(many));
        let bad_name = "[[tool_providers]]\nname=\"Bad Name\"\ncommand=\"python3\"\n";
        assert!(err(bad_name).contains("invalid tool provider name"));
    }

    #[test]
    fn plugin_name_must_be_a_valid_namespace() {
        let long = "a".repeat(40);
        let t = format!(
            "[plugin]\nname = \"{long}\"\nversion = \"1.0.0\"\n[[tool_providers]]\nname=\"m\"\ncommand=\"python3\"\n"
        );
        let e = format!("{:#}", Manifest::parse(&t).unwrap_err());
        assert!(e.contains("at most 32"), "{e}");
        let t = "[plugin]\nname = \"browser\"\nversion = \"1.0.0\"\n[[tool_providers]]\nname=\"m\"\ncommand=\"python3\"\n";
        let e = format!("{:#}", Manifest::parse(t).unwrap_err());
        assert!(e.contains("reserved"), "{e}");
        // a long name is fine without providers
        let t = format!(
            "[plugin]\nname = \"{long}\"\nversion = \"1.0.0\"\n[[mcp_servers]]\nname=\"m\"\ncommand=\"python3\"\n"
        );
        Manifest::parse(&t).unwrap();
    }

    #[test]
    fn platform_placeholder_expands_to_os_arch() {
        let m = parse(&prov("command = \"bin/prov-{platform}\"\n")).unwrap();
        let d = &m.tool_providers[0];
        assert_eq!(
            d.expanded_command("macos-aarch64"),
            "bin/prov-macos-aarch64"
        );
        assert_eq!(d.expanded_command("linux-x86_64"), "bin/prov-linux-x86_64");
        assert_eq!(d.command_line(), "bin/prov-{platform}");
        assert!(super::current_platform().contains('-'));
    }

    #[cfg(unix)]
    #[test]
    fn platform_command_resolves_per_platform_and_names_a_missing_build() {
        use std::os::unix::fs::PermissionsExt;
        let m = parse(&prov("command = \"bin/prov-{platform}\"\n")).unwrap();
        let d = &m.tool_providers[0];
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("bin")).unwrap();
        let f = t.path().join("bin/prov-linux-x86_64");
        std::fs::write(&f, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(d.resolve(t.path(), None, "linux-x86_64").is_ok());
        let e = format!(
            "{:#}",
            d.resolve(t.path(), None, "macos-aarch64").unwrap_err()
        );
        assert!(
            e.contains("no usable build for this platform (macos-aarch64)"),
            "{e}"
        );
        assert!(super::check_files_for(&m.tool_providers, t.path(), "linux-x86_64").is_ok());
        assert!(super::check_files_for(&m.tool_providers, t.path(), "macos-aarch64").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn packaged_commands_reject_symlinks_and_non_executables() {
        use std::os::unix::fs::PermissionsExt;
        let m = parse(&prov("command = \"bin/p\"\n")).unwrap();
        let d = &m.tool_providers[0];
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("bin")).unwrap();
        let f = t.path().join("bin/p");
        std::fs::write(&f, "x").unwrap();
        assert!(
            format!("{:#}", d.resolve(t.path(), None, "x").unwrap_err()).contains("not executable")
        );
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(d.resolve(t.path(), None, "x").is_ok());
        let other = t.path().join("real");
        std::fs::write(&other, "x").unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_file(&f).unwrap();
        std::os::unix::fs::symlink(&other, &f).unwrap();
        assert!(d.resolve(t.path(), None, "x").is_err(), "symlink accepted");
    }

    #[test]
    fn consent_lists_command_process_and_session_rights() {
        let m = parse(&prov(
            "command = \"./bin/p\"\nargs = [\"--x\", \"a b\"]\nmay_create_sessions = true\nmax_permission_mode = \"ask\"\ntools = [{ name = \"echo\", read_only = true }]\n",
        ))
        .unwrap();
        let block = super::consent_block(&m.tool_providers);
        assert!(block.contains("starts a background process on your machine"));
        assert!(block.contains("main: ./bin/p --x \"a b\""), "{block}");
        assert!(block.contains(
            "can start model sessions on your behalf (their tool calls still go through the permission gate; max permission mode: ask)"
        ));
        assert!(block.contains("echo (claims read-only)"));
        let plain = parse(&prov("command = \"./bin/p\"\n")).unwrap();
        assert!(!super::consent_block(&plain.tool_providers).contains("model sessions"));
    }
}
