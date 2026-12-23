//! `[[mcp_servers]]` in `plugin.toml` (phase 3): declarations, validation,
//! command resolution and placeholder substitution. Nothing here starts a process.

use anyhow::{anyhow, bail, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use crate::manifest::{inside, validate_rel_path};

pub const MAX_SERVERS_PER_PLUGIN: usize = 8;
pub const MAX_ARGS: usize = 32;
pub const MAX_ARG_LEN: usize = 1024;
pub const MAX_ENV: usize = 32;
pub const MAX_ENV_VALUE_LEN: usize = 1024;
pub const MAX_DECLARED_TOOLS: usize = 128;
pub const MAX_TOOL_NAME_LEN: usize = 128;
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;
pub const MAX_TIMEOUT_SECS: u64 = 300;

/// Risk claimed by a manifest for one tool. A claim only: the runtime clamps it.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum ToolRisk {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct McpToolDecl {
    /// The tool's name as the MCP server reports it.
    pub name: String,
    pub read_only: Option<bool>,
    pub risk: Option<ToolRisk>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct McpServerDecl {
    /// `^[a-z0-9][a-z0-9-]{0,31}$`, unique inside the plugin.
    pub name: String,
    /// A bare executable name (looked up on PATH) or a path inside the package
    /// (`./server.py`, `bin/server`).
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Literal environment passed on top of the scrubbed base environment.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub tools: Vec<McpToolDecl>,
    pub timeout_secs: Option<u64>,
}

/// How `command` is to be found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandRef<'a> {
    /// Relative to the package root (contains a `/`).
    Package(&'a str),
    /// Looked up on PATH.
    Path(&'a str),
}

pub fn command_ref_of(command: &str) -> CommandRef<'_> {
    if command.contains('/') {
        CommandRef::Package(command)
    } else {
        CommandRef::Path(command)
    }
}

/// `command arg arg` for consent / info / doctor.
pub fn command_line_of(command: &str, args: &[String]) -> String {
    let plain = |x: &str| {
        !x.is_empty() && !x.contains(char::is_whitespace) && !x.chars().any(char::is_control)
    };
    let mut s = if command.chars().any(char::is_control) {
        format!("{command:?}")
    } else {
        command.to_string()
    };
    for a in args {
        s.push(' ');
        // quoted (Debug-escaped) when empty, spaced or holding a control character: an ESC or CSI in
        // a manifest must not reach the terminal that shows the consent
        if !plain(a) {
            s.push_str(&format!("{a:?}"));
        } else {
            s.push_str(a);
        }
    }
    s
}

#[cfg(test)]
mod control_char_tests {
    use super::command_line_of;

    #[test]
    fn control_characters_in_a_manifest_command_are_shown_escaped() {
        let line = command_line_of(
            "node",
            &["server.js".into(), "\u{1b}[2J".into(), "ok".into()],
        );
        assert!(!line.contains('\u{1b}'), "{line:?}");
        assert!(line.contains("\\u{1b}"), "{line}");
        assert_eq!(
            command_line_of("npx", &["-y".into(), "pkg".into()]),
            "npx -y pkg"
        );
        assert!(!command_line_of("a\u{7}b", &[]).contains('\u{7}'));
    }
}

impl McpServerDecl {
    pub fn command_ref(&self) -> CommandRef<'_> {
        command_ref_of(&self.command)
    }

    pub fn timeout_secs(&self) -> u64 {
        self.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS)
    }

    /// `command arg arg` for consent / info / doctor.
    pub fn command_line(&self) -> String {
        command_line_of(&self.command, &self.args)
    }
}

/// `^[a-z0-9][a-z0-9-]{0,31}$`
pub fn valid_server_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn valid_env_key(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

fn valid_bare_command(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s != "."
        && s != ".."
        && !s.starts_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'+' | b'-'))
}

/// The fields every plugin-started process declaration shares (`[[mcp_servers]]` and
/// `[[tool_providers]]`), borrowed for validation and command resolution.
pub struct ProcessFields<'a> {
    pub name: &'a str,
    pub command: &'a str,
    pub args: &'a [String],
    pub env: &'a BTreeMap<String, String>,
    pub timeout_secs: Option<u64>,
    pub tools: &'a [McpToolDecl],
}

/// Manifest-level validation of one declaration (no filesystem access). `table` is the
/// manifest table (`[[mcp_servers]]`), `what` the noun used in messages (`MCP server`).
pub fn validate_process_fields(table: &str, what: &str, s: &ProcessFields<'_>) -> Result<()> {
    let ctx = |e: String| anyhow!("in {table} '{}': {e}", s.name);
    if !valid_server_name(s.name) {
        bail!("invalid {what} name '{}': use lowercase letters, digits and '-' (max 32, not starting with '-')", s.name);
    }
    match command_ref_of(s.command) {
        CommandRef::Package(rel) => {
            validate_rel_path(rel).map_err(|e| ctx(format!("command: {e}")))?;
            if rel.ends_with('/') {
                return Err(ctx("command must name a file".into()));
            }
        }
        CommandRef::Path(name) => {
            if !valid_bare_command(name) {
                return Err(ctx(format!(
                    "command '{name}' is neither a plain executable name nor a path inside the package (use ./file for a packaged file)"
                )));
            }
        }
    }
    if s.args.len() > MAX_ARGS {
        return Err(ctx(format!("more than {MAX_ARGS} args")));
    }
    for a in s.args {
        if a.chars().count() > MAX_ARG_LEN {
            return Err(ctx(format!(
                "an arg is longer than {MAX_ARG_LEN} characters"
            )));
        }
        if a.contains('\0') {
            return Err(ctx("args must not contain NUL".into()));
        }
    }
    if s.env.len() > MAX_ENV {
        return Err(ctx(format!("more than {MAX_ENV} env entries")));
    }
    for (k, v) in s.env {
        if !valid_env_key(k) {
            return Err(ctx(format!("invalid env variable name '{k}'")));
        }
        if v.chars().count() > MAX_ENV_VALUE_LEN || v.contains('\0') {
            return Err(ctx(format!(
                "env value of '{k}' is too long or contains NUL"
            )));
        }
    }
    if let Some(t) = s.timeout_secs {
        if !(1..=MAX_TIMEOUT_SECS).contains(&t) {
            return Err(ctx(format!(
                "timeout_secs must be between 1 and {MAX_TIMEOUT_SECS}"
            )));
        }
    }
    if s.tools.len() > MAX_DECLARED_TOOLS {
        return Err(ctx(format!("more than {MAX_DECLARED_TOOLS} tools entries")));
    }
    let mut tool_names: Vec<&str> = Vec::new();
    for t in s.tools {
        if t.name.is_empty() || t.name.len() > MAX_TOOL_NAME_LEN || t.name.contains('\0') {
            return Err(ctx(format!("invalid tool name '{}'", t.name)));
        }
        if tool_names.contains(&t.name.as_str()) {
            return Err(ctx(format!("tool '{}' declared twice", t.name)));
        }
        tool_names.push(&t.name);
    }
    Ok(())
}

/// Manifest-level validation (no filesystem access).
pub fn validate_decls(servers: &[McpServerDecl]) -> Result<()> {
    if servers.len() > MAX_SERVERS_PER_PLUGIN {
        bail!("more than {MAX_SERVERS_PER_PLUGIN} [[mcp_servers]] entries");
    }
    let mut seen: Vec<&str> = Vec::new();
    for s in servers {
        validate_process_fields(
            "[[mcp_servers]]",
            "MCP server",
            &ProcessFields {
                name: &s.name,
                command: &s.command,
                args: &s.args,
                env: &s.env,
                timeout_secs: s.timeout_secs,
                tools: &s.tools,
            },
        )?;
        if seen.contains(&s.name.as_str()) {
            bail!("MCP server '{}' declared twice", s.name);
        }
        seen.push(&s.name);
    }
    Ok(())
}

/// Values of the placeholders allowed in `args` and `env`.
#[derive(Debug, Clone, Copy)]
pub struct Placeholders<'a> {
    /// `{workdir}`: the session's working directory.
    pub workdir: &'a str,
    /// `{plugin_dir}`: the installed package (read-only by convention).
    pub plugin_dir: &'a str,
    /// `{data_dir}`: `<data dir>/plugins/<plugin>/data`, the plugin's own writable directory.
    /// It survives updates and is deleted with the plugin.
    pub data_dir: &'a str,
}

/// Replace `{workdir}`, `{plugin_dir}` and `{data_dir}` in one pass (substituted text is never
/// re-expanded). Any other `{...}` stays literal.
pub fn substitute(s: &str, ph: &Placeholders<'_>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    'outer: while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        for (key, value) in [
            ("{workdir}", ph.workdir),
            ("{plugin_dir}", ph.plugin_dir),
            ("{data_dir}", ph.data_dir),
        ] {
            if let Some(t) = tail.strip_prefix(key) {
                out.push_str(value);
                rest = t;
                continue 'outer;
            }
        }
        out.push('{');
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

impl McpServerDecl {
    /// Args with placeholders expanded.
    pub fn resolved_args(&self, ph: &Placeholders<'_>) -> Vec<String> {
        self.args.iter().map(|a| substitute(a, ph)).collect()
    }

    /// Env table with placeholders expanded.
    pub fn resolved_env(&self, ph: &Placeholders<'_>) -> BTreeMap<String, String> {
        self.env
            .iter()
            .map(|(k, v)| (k.clone(), substitute(v, ph)))
            .collect()
    }
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}
#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

/// Find `name` in a PATH-style list. `None` when absent or not executable.
///
/// On Windows a bare name is looked up the way a terminal does (`npx` finds `npx.cmd`), see
/// [`windows_names`].
pub fn find_on_path(name: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    let names = if cfg!(windows) {
        windows_names(name)
    } else {
        vec![name.to_string()]
    };
    std::env::split_paths(path_var)
        .filter(|d| !d.as_os_str().is_empty() && d.is_absolute())
        .flat_map(|d| names.iter().map(move |n| d.join(n)))
        .find(|c| is_executable(c))
}

/// The files Windows can start for a command name, in the order a terminal tries them in each
/// directory: `npx` -> `npx.com`, `npx.exe`, `npx.bat`, `npx.cmd`. Never the bare name: the
/// extensionless `npx` that Node.js installs next to `npx.cmd` is a script for Git Bash, which
/// Windows cannot start. A `.bat` / `.cmd` runs through `cmd.exe`, with the arguments escaped by
/// the standard library.
fn windows_names(name: &str) -> Vec<String> {
    const RUNNABLE: [&str; 4] = [".com", ".exe", ".bat", ".cmd"];
    let lower = name.to_ascii_lowercase();
    if RUNNABLE.iter().any(|e| lower.ends_with(e)) {
        return vec![name.to_string()];
    }
    RUNNABLE.iter().map(|e| format!("{name}{e}")).collect()
}

/// Resolve the executable of a server: a packaged file (must exist, be a regular
/// file inside the package after canonicalisation, no symlinks, executable) or a
/// bare name on `path_var`.
pub fn resolve_command(
    decl: &McpServerDecl,
    plugin_root: &Path,
    path_var: Option<&OsStr>,
) -> Result<PathBuf> {
    resolve_command_str(&decl.command, plugin_root, path_var)
}

/// [`resolve_command`] for an already expanded command string.
pub fn resolve_command_str(
    command: &str,
    plugin_root: &Path,
    path_var: Option<&OsStr>,
) -> Result<PathBuf> {
    match command_ref_of(command) {
        CommandRef::Package(rel) => {
            let canon_root = fs::canonicalize(plugin_root)
                .map_err(|e| anyhow!("cannot resolve {}: {e}", plugin_root.display()))?;
            let p = inside(plugin_root, &canon_root, rel)?;
            let meta = fs::metadata(&p).map_err(|e| anyhow!("'{rel}': {e}"))?;
            if !meta.is_file() {
                bail!("'{rel}' is not a regular file");
            }
            if !is_executable(&p) {
                bail!("'{rel}' is not executable (chmod +x it before packaging)");
            }
            Ok(fs::canonicalize(&p)?)
        }
        CommandRef::Path(name) => find_on_path(name, path_var).ok_or_else(|| match install_hint(name) {
            Some(hint) => anyhow!("command '{name}' was not found on PATH: {hint}"),
            None => anyhow!("command '{name}' was not found on PATH (install it, or ship the server inside the package)"),
        }),
    }
}

/// What to install for a launcher that plugin servers commonly use (`npx` -> Node.js).
fn install_hint(name: &str) -> Option<&'static str> {
    Some(match name {
        "npx" | "node" | "npm" => "install Node.js 20 or newer (it provides npx), then restart",
        "uvx" | "uv" => "install uv (https://docs.astral.sh/uv/), then restart",
        "python3" | "python" => "install Python 3, then restart",
        "docker" => "install Docker, then restart",
        "bunx" | "bun" => "install Bun, then restart",
        "deno" => "install Deno, then restart",
        _ => return None,
    })
}

/// File checks used by `Manifest::validate_files` (install and every load): packaged
/// commands must exist and be executable. Bare commands are only checked by `doctor`.
pub fn check_files(servers: &[McpServerDecl], root: &Path) -> Result<()> {
    for s in servers {
        if let CommandRef::Package(_) = s.command_ref() {
            resolve_command(s, root, None).map_err(|e| anyhow!("MCP server '{}': {e}", s.name))?;
        }
    }
    Ok(())
}

/// Consent / info lines for the declared servers.
pub fn summary_lines(servers: &[McpServerDecl]) -> Vec<String> {
    let mut out = Vec::new();
    for s in servers {
        out.push(format!("{}: {}", s.name, s.command_line()));
        if !s.env.is_empty() {
            let keys: Vec<&str> = s.env.keys().map(String::as_str).collect();
            out.push(format!("  env set by the plugin: {}", keys.join(", ")));
        }
        if !s.tools.is_empty() {
            let desc: Vec<String> = s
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

/// Names that look like credentials (never passed to a plugin process unless the
/// manifest lists them in `permissions.env`).
pub fn is_secret_name(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    const PREFIXES: &[&str] = &[
        "AWS_",
        "ANTHROPIC_",
        "OPENAI_",
        "AZURE_",
        "GOOGLE_",
        "GCP_",
        "GEMINI_",
        "MISTRAL_",
        "DEEPSEEK_",
        "GITHUB_",
        "GH_",
        "NPM_",
        "SSH_",
    ];
    const SUFFIXES: &[&str] = &[
        "_API_KEY",
        "_APIKEY",
        "_KEY",
        "_TOKEN",
        "_SECRET",
        "_PASSWD",
        "_CREDENTIALS",
    ];
    const CONTAINS: &[&str] = &["PASSWORD", "SECRET", "TOKEN", "API_KEY", "PRIVATE_KEY"];
    PREFIXES.iter().any(|p| n.starts_with(p))
        || SUFFIXES.iter().any(|s| n.ends_with(s))
        || CONTAINS.iter().any(|c| n.contains(c))
}

/// The MCP part of the install consent text (empty without servers).
pub fn consent_block(servers: &[McpServerDecl]) -> String {
    consent_block_lines(&summary_lines(servers))
}

/// Same block from already formatted server lines (a registry entry only knows the names before
/// the package is downloaded).
pub fn consent_block_lines(lines: &[String]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut s =
        String::from("    mcp servers (each starts a background process on your machine):\n");
    for line in lines {
        s.push_str(&format!("      {line}\n"));
    }
    s
}

/// One MCP server of an enabled, verified plugin (from [`crate::PluginRegistry`]).
#[derive(Debug, Clone, PartialEq)]
pub struct McpServerEntry {
    pub plugin: String,
    pub version: String,
    /// Installed package directory.
    pub root: PathBuf,
    /// The package checksum, so a reinstall of the same version with other files is not the
    /// same entry.
    pub sha256: String,
    pub decl: McpServerDecl,
    /// Parent environment variables the manifest asks to pass through (`permissions.env`).
    pub permissions_env: Vec<String>,
    /// The user's values for some of those (`pipishrimp plugin env`), used instead of the parent's.
    pub user_env: std::collections::BTreeMap<String, String>,
    /// The plugin ships skills: its tools are offered once one of them is loaded.
    pub has_skills: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Manifest;

    const BASE: &str = "[plugin]\nname = \"p\"\nversion = \"1.0.0\"\n";

    fn parse(extra: &str) -> Result<Manifest> {
        Manifest::parse(&format!("{BASE}{extra}"))
    }
    fn err(extra: &str) -> String {
        format!("{:#}", parse(extra).unwrap_err())
    }

    #[test]
    fn accepts_a_full_server() {
        let m = parse(
            r#"
[[mcp_servers]]
name = "files"
command = "npx"
args = ["-y", "server", "{workdir}"]
env = { LOG_LEVEL = "warn", DIR = "{plugin_dir}/data" }
timeout_secs = 30
tools = [
  { name = "read", read_only = true, risk = "low" },
  { name = "write", risk = "medium" },
]
[permissions]
env = ["HOME_OVERRIDE"]
"#,
        )
        .unwrap();
        let s = &m.mcp_servers[0];
        assert_eq!(s.command_ref(), CommandRef::Path("npx"));
        assert_eq!(s.timeout_secs(), 30);
        assert_eq!(s.tools[0].risk, Some(ToolRisk::Low));
        assert_eq!(s.resolved_args(&ph("/w", "/p")), vec!["-y", "server", "/w"]);
        assert_eq!(s.resolved_env(&ph("/w", "/p"))["DIR"], "/p/data");
        assert_eq!(m.provides(), "1 MCP server");
    }

    #[test]
    fn matrix_of_rejections() {
        let ok = "[[mcp_servers]]\nname = \"a\"\ncommand = \"npx\"\n";
        parse(ok).unwrap();
        let cases: &[(&str, &str)] = &[
            ("name = \"A\"\ncommand = \"npx\"", "invalid MCP server name"),
            (
                "name = \"a_b\"\ncommand = \"npx\"",
                "invalid MCP server name",
            ),
            ("name = \"a\"\ncommand = \"../x\"", "'..'"),
            ("name = \"a\"\ncommand = \"/bin/sh\"", "absolute"),
            ("name = \"a\"\ncommand = \"bin/../../x\"", "'..'"),
            (
                "name = \"a\"\ncommand = \"-rf\"",
                "neither a plain executable",
            ),
            (
                "name = \"a\"\ncommand = \"a b\"",
                "neither a plain executable",
            ),
            ("name = \"a\"\ncommand = \"\"", "neither a plain executable"),
            ("name = \"a\"\ncommand = \"bin/\"", "command"),
            (
                "name = \"a\"\ncommand = \"npx\"\ntimeout_secs = 0",
                "timeout_secs",
            ),
            (
                "name = \"a\"\ncommand = \"npx\"\ntimeout_secs = 301",
                "timeout_secs",
            ),
            (
                "name = \"a\"\ncommand = \"npx\"\nenv = { \"BAD KEY\" = \"x\" }",
                "invalid env variable name",
            ),
            ("name = \"a\"\ncommand = \"npx\"\nwat = 1", "wat"),
            (
                "name = \"a\"\ncommand = \"npx\"\ntools = [{ name = \"t\", risk = \"extreme\" }]",
                "extreme",
            ),
            (
                "name = \"a\"\ncommand = \"npx\"\ntools = [{ name = \"t\" }, { name = \"t\" }]",
                "declared twice",
            ),
            (
                "name = \"a\"\ncommand = \"npx\"\ntools = [{ name = \"t\", color = 1 }]",
                "color",
            ),
        ];
        for (body, want) in cases {
            let e = err(&format!("[[mcp_servers]]\n{body}\n"));
            assert!(e.contains(want), "{body}: {e}");
        }
        let dup = format!("{ok}{ok}");
        assert!(err(&dup).contains("declared twice"));
        let many_args = format!(
            "[[mcp_servers]]\nname = \"a\"\ncommand = \"npx\"\nargs = [{}]\n",
            vec!["\"x\""; MAX_ARGS + 1].join(",")
        );
        assert!(err(&many_args).contains("more than 32 args"));
        let long_arg = format!(
            "[[mcp_servers]]\nname = \"a\"\ncommand = \"npx\"\nargs = [\"{}\"]\n",
            "x".repeat(MAX_ARG_LEN + 1)
        );
        assert!(err(&long_arg).contains("longer than"));
        let env: Vec<String> = (0..=MAX_ENV).map(|i| format!("K{i} = \"v\"")).collect();
        let many_env = format!(
            "[[mcp_servers]]\nname = \"a\"\ncommand = \"npx\"\nenv = {{ {} }}\n",
            env.join(", ")
        );
        assert!(err(&many_env).contains("more than 32 env"));
        let servers: String = (0..=MAX_SERVERS_PER_PLUGIN)
            .map(|i| format!("[[mcp_servers]]\nname = \"s{i}\"\ncommand = \"npx\"\n"))
            .collect();
        assert!(err(&servers).contains("more than 8"));
    }

    fn ph<'a>(w: &'a str, p: &'a str) -> Placeholders<'a> {
        Placeholders {
            workdir: w,
            plugin_dir: p,
            data_dir: "/d",
        }
    }

    #[test]
    fn placeholders_are_single_pass_and_only_three() {
        assert_eq!(substitute("{workdir}/x", &ph("/w", "/p")), "/w/x");
        assert_eq!(
            substitute("{plugin_dir}:{workdir}:{data_dir}", &ph("/w", "/p")),
            "/p:/w:/d"
        );
        // the substituted text is never expanded again
        assert_eq!(
            substitute("{workdir}", &ph("/a/{plugin_dir}", "/p")),
            "/a/{plugin_dir}"
        );
        assert_eq!(substitute("{other} {", &ph("/w", "/p")), "{other} {");
        assert_eq!(substitute("{{workdir}}", &ph("/w", "/p")), "{/w}");
    }

    #[cfg(unix)]
    #[test]
    fn command_resolution() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("pkg");
        fs::create_dir_all(root.join("bin")).unwrap();
        let exe = root.join("bin/server");
        fs::write(&exe, "#!/bin/sh\n").unwrap();
        let decl = |cmd: &str| McpServerDecl {
            name: "a".into(),
            command: cmd.into(),
            args: vec![],
            env: BTreeMap::new(),
            tools: vec![],
            timeout_secs: None,
        };
        // not executable yet
        let e = resolve_command(&decl("bin/server"), &root, None).unwrap_err();
        assert!(e.to_string().contains("not executable"), "{e}");
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        let p = resolve_command(&decl("./bin/server"), &root, None).unwrap();
        assert!(p.ends_with("bin/server"));
        assert!(resolve_command(&decl("bin/missing"), &root, None).is_err());
        // a symlink to something outside the package is refused
        let outside = t.path().join("outside");
        fs::write(&outside, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("bin/evil")).unwrap();
        let e = resolve_command(&decl("bin/evil"), &root, None).unwrap_err();
        assert!(e.to_string().contains("symlink"), "{e}");
        // bare names resolve on the given PATH only
        let path = std::env::join_paths([root.join("bin")]).unwrap();
        assert!(resolve_command(&decl("server"), &root, Some(&path)).is_ok());
        let e = resolve_command(&decl("server"), &root, None).unwrap_err();
        assert!(e.to_string().contains("not found on PATH"), "{e}");
        // launchers people install themselves say what to install
        let e = resolve_command(&decl("npx"), &root, Some(&path)).unwrap_err();
        assert_eq!(
            e.to_string(),
            "command 'npx' was not found on PATH: install Node.js 20 or newer (it provides npx), then restart"
        );
        assert!(check_files(&[decl("bin/server")], &root).is_ok());
        assert!(check_files(&[decl("bin/missing")], &root).is_err());
        assert!(check_files(&[decl("npx")], &root).is_ok());
    }

    #[test]
    fn windows_looks_for_what_it_can_start() {
        assert_eq!(
            windows_names("npx"),
            ["npx.com", "npx.exe", "npx.bat", "npx.cmd"]
        );
        assert_eq!(windows_names("npx.cmd"), ["npx.cmd"]);
        assert_eq!(windows_names("Server.EXE"), ["Server.EXE"]);
        assert_eq!(windows_names("server.js")[3], "server.js.cmd");
    }
}
