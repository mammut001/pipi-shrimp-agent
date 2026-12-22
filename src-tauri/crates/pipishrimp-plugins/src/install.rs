//! Install / enable / disable / remove. No install scripts, ever: installing
//! copies files and records state; nothing from the package runs.

use anyhow::{anyhow, bail, Result};
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use crate::manifest::{valid_plugin_name, Manifest};
use crate::package::{copy_tree, scan, sha256_tree_without_junk};
use crate::state::{
    load_lock, load_state, lock_state, save_lock, save_state, LockEntry, Paths, PluginState,
};

/// How the install question is answered. Always asked, also in turbo mode.
pub enum Consent<'a> {
    /// `--yes`: the summary is still printed.
    Yes,
    /// Interactive: read one line from the reader.
    Prompt(&'a mut dyn BufRead),
    /// stdin is not a terminal and no `--yes`: refuse.
    NonInteractive,
}

/// Extra information for installs that do not come from a plain local directory.
#[derive(Debug, Clone, Default)]
pub struct InstallExtra {
    /// Recorded as the lock `source` and shown in the summary instead of the directory
    /// (`registry:<url>`).
    pub source_label: Option<String>,
    /// sha256 of the downloaded archive, recorded in the lock file.
    pub archive_sha256: Option<String>,
    /// `signature: ...` line for the consent summary (registry installs).
    pub signature_line: Option<String>,
    /// Key id that verified the archive; recorded in the lock file.
    pub verified_by: Option<String>,
    /// Do not print the full consent summary (an update whose permissions did not change).
    pub quiet: bool,
}

pub struct InstallOptions<'a> {
    /// Symlink instead of copying (development only).
    pub link: bool,
    /// Overwrite an installed copy of the same version.
    pub force: bool,
    pub cli_version: String,
    pub reserved_commands: Vec<String>,
    pub consent: Consent<'a>,
    pub extra: InstallExtra,
}

#[derive(Debug, Clone)]
pub struct InstallReport {
    pub name: String,
    pub version: String,
    pub dir: PathBuf,
    pub sha256: String,
}

/// `Ok(None)`: the user answered no.
pub type InstallResult = Result<Option<InstallReport>>;

/// What the consent text is about; built from a manifest (after download) or from a registry
/// entry (before download, e.g. the TUI offer).
pub struct ConsentView<'a> {
    pub name: &'a str,
    pub version: &'a str,
    pub description: &'a str,
    pub source: String,
    pub skills: Vec<String>,
    /// Command names without the slash.
    pub commands: Vec<String>,
    /// One line per MCP server (each starts a background process). From a manifest this is
    /// command + args; from a registry entry only the names are known before the download.
    pub mcp: Vec<String>,
    /// Number of MCP servers (`mcp` has several lines per server).
    pub mcp_count: usize,
    /// One line per tool provider (each starts a background process): command, rights and
    /// declared tools from a manifest (`tool_provider::summary_lines`); from a registry entry
    /// the names and the advertised rights only.
    pub providers: Vec<String>,
    /// Number of tool providers (`providers` has several lines per provider).
    pub provider_count: usize,
    pub permissions: &'a crate::manifest::Permissions,
    /// Full `signature: ...` line (registry installs); omitted for local installs.
    pub signature: Option<String>,
}

fn plural(k: usize, w: &str) -> String {
    format!("{k} {w}{}", if k == 1 { "" } else { "s" })
}

pub fn consent_text(v: &ConsentView<'_>) -> String {
    let (provider_lines, provider_count) = (&v.providers, v.provider_count);
    let list = |v: &[String]| {
        if v.is_empty() {
            "none".to_string()
        } else {
            v.join(", ")
        }
    };
    let cmds: Vec<String> = v.commands.iter().map(|c| format!("/{c}")).collect();
    let p = v.permissions;
    let mut provides = Vec::new();
    if !v.skills.is_empty() {
        provides.push(plural(v.skills.len(), "skill"));
    }
    if !v.commands.is_empty() {
        provides.push(plural(v.commands.len(), "command"));
    }
    if v.mcp_count > 0 {
        provides.push(plural(v.mcp_count, "MCP server"));
    }
    if provider_count > 0 {
        provides.push(plural(provider_count, "tool provider"));
    }
    let mut s = format!("Install plugin \"{}\" {}\n", v.name, v.version);
    if !v.description.is_empty() {
        // one line: a newline in a manifest's description must not fake the lines below it
        s.push_str(&format!("  {}\n", v.description.replace(['\n', '\r'], " ")));
    }
    s.push_str(&format!("  source:     {}\n", v.source));
    if let Some(sig) = &v.signature {
        s.push_str(&format!("  {sig}\n"));
    }
    s.push_str(&format!("  provides:   {}\n", provides.join(", ")));
    if !v.skills.is_empty() {
        s.push_str(&format!("    skills:   {}\n", v.skills.join(", ")));
    }
    if !cmds.is_empty() {
        s.push_str(&format!("    commands: {}\n", cmds.join(", ")));
    }
    s.push_str(&crate::mcp::consent_block_lines(&v.mcp));
    s.push_str(&crate::tool_provider::consent_block_lines(provider_lines));
    s.push_str("  declared permissions (shown, not enforced in this version):\n");
    s.push_str(&format!("    read files:  {}\n", list(&p.fs_read)));
    s.push_str(&format!("    write files: {}\n", list(&p.fs_write)));
    s.push_str(&format!("    network:     {}\n", list(&p.network)));
    s.push_str(&format!(
        "    run commands: {}\n",
        if p.exec { "yes" } else { "no" }
    ));
    s.push_str(&format!("    environment: {}\n", list(&p.env)));
    if v.mcp.is_empty() && provider_lines.is_empty() {
        s.push_str(
            "  Skills and commands are prompt text only: nothing in the package is executed,\n\
             \x20 and no install script runs. Plugin text is added to the model's instructions, so install\n\
             \x20 only plugins you trust. Plugins run with your user permissions; permissions above are not sandboxed.\n",
        );
    } else {
        s.push_str(
            "  No install script runs; the MCP servers and tool providers above start only when a session first needs them.\n\
             \x20 They run with your user permissions and are NOT sandboxed: the permissions above are\n\
             \x20 declarations, not limits. Tool calls still go through the permission prompt. Plugin text is\n\
             \x20 added to the model's instructions, so install only plugins you trust.\n",
        );
    }
    s
}

/// The text shown before every install.
pub fn consent_summary(m: &Manifest, source: &Path, link: bool) -> String {
    consent_summary_labeled(
        m,
        format!(
            "{} ({})",
            source.display(),
            if link {
                "linked, development only"
            } else {
                "copied"
            }
        ),
    )
}

pub fn consent_summary_labeled(m: &Manifest, source: String) -> String {
    consent_summary_signed(m, source, None)
}

pub fn consent_summary_signed(m: &Manifest, source: String, signature: Option<String>) -> String {
    consent_text(&ConsentView {
        name: &m.plugin.name,
        version: &m.plugin.version,
        description: &m.plugin.description,
        source,
        skills: m.skills.iter().map(|s| s.path.clone()).collect(),
        commands: m.commands.iter().map(|c| c.name.clone()).collect(),
        mcp: crate::mcp::summary_lines(&m.mcp_servers),
        mcp_count: m.mcp_servers.len(),
        providers: crate::tool_provider::summary_lines(&m.tool_providers),
        provider_count: m.tool_providers.len(),
        permissions: &m.permissions,
        signature,
    })
}

pub fn install(
    paths: &Paths,
    src: &Path,
    opts: InstallOptions<'_>,
    out: &mut dyn Write,
) -> InstallResult {
    let canon_src = fs::canonicalize(src)
        .map_err(|e| anyhow!("cannot read plugin directory {}: {e}", src.display()))?;
    if !canon_src.is_dir() {
        bail!("{} is not a directory", src.display());
    }
    if opts.link && !cfg!(unix) {
        bail!("--link is only supported on Unix");
    }
    let manifest = Manifest::load(&canon_src)?;
    manifest.check_compat(&opts.cli_version)?;
    for c in &manifest.commands {
        if opts.reserved_commands.iter().any(|r| r == &c.name) {
            bail!(
                "command /{} is a built-in command and cannot be provided by a plugin",
                c.name
            );
        }
    }
    scan(&canon_src)?;
    manifest.validate_files(&canon_src)?;
    let sha = sha256_tree_without_junk(&canon_src)?;
    let (name, version) = (
        manifest.plugin.name.clone(),
        manifest.plugin.version.clone(),
    );
    debug_assert!(valid_plugin_name(&name));

    let target = paths.version_dir(&name, &version);
    let exists = fs::symlink_metadata(&target).is_ok();
    if exists && !opts.force {
        bail!(
            "{name} {version} is already installed; use --force to overwrite it (or bump the version)"
        );
    }

    if !opts.extra.quiet {
        let text = match &opts.extra.source_label {
            Some(label) => consent_summary_signed(
                &manifest,
                format!("{label} (downloaded, sha256 verified)"),
                opts.extra.signature_line.clone(),
            ),
            None => consent_summary(&manifest, &canon_src, opts.link),
        };
        let _ = write!(out, "{text}");
    }
    let yes = match opts.consent {
        Consent::Yes => true,
        Consent::NonInteractive => {
            bail!("refusing to install without confirmation: stdin is not a terminal; review the summary above and pass --yes")
        }
        Consent::Prompt(r) => {
            let _ = write!(out, "Install? [y/N] ");
            let _ = out.flush();
            let mut line = String::new();
            r.read_line(&mut line)
                .map_err(|e| anyhow!("cannot read answer: {e}"))?;
            matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
        }
    };
    if !yes {
        return Ok(None);
    }

    // A lock that cannot be read is not replaced by one with only this plugin (every other
    // plugin's checksum and source would be lost): stop before anything changes.
    let _state_lock = lock_state(paths)?;
    let mut lock = load_lock(paths)?;
    let mut state = load_state(paths)?;
    let plugin_dir = paths.plugin_dir(&name);
    fs::create_dir_all(&plugin_dir)?;
    // The new copy is made and checked next to the old one first; the installed version is
    // replaced only once it is ready (a failed copy used to leave no version at all).
    let tmp = plugin_dir.join(format!(".install-{version}-{}", std::process::id()));
    if fs::symlink_metadata(&tmp).is_ok() {
        remove_version_dir(&tmp)?;
    }
    let staged: Result<()> = if opts.link {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&canon_src, &tmp).map_err(Into::into)
        }
        #[cfg(not(unix))]
        {
            Err(anyhow!("--link needs a unix system"))
        }
    } else {
        copy_tree(&canon_src, &tmp).and_then(|_| {
            let copied = sha256_tree_without_junk(&tmp)?;
            if copied != sha {
                bail!("package changed while it was being copied; try again");
            }
            Ok(())
        })
    };
    // Swap: the old version is moved aside, the new one moved in, the old one deleted last; on a
    // failure the old one is put back, so the plugin is never left half there.
    let backup = plugin_dir.join(format!(".old-{version}-{}", std::process::id()));
    let res = staged.and_then(|_| {
        if fs::symlink_metadata(&backup).is_ok() {
            remove_version_dir(&backup)?;
        }
        let moved_aside = exists && fs::rename(&target, &backup).is_ok();
        if exists && !moved_aside {
            bail!("cannot replace the installed version {version}: it could not be moved aside");
        }
        match fs::rename(&tmp, &target) {
            Ok(()) => Ok(()),
            Err(e) => {
                if moved_aside {
                    let _ = fs::rename(&backup, &target);
                }
                Err(e.into())
            }
        }
    });
    if let Err(e) = res {
        let _ = remove_version_dir(&tmp);
        return Err(e);
    }
    if fs::symlink_metadata(&backup).is_ok() {
        let _ = remove_version_dir(&backup);
    }

    lock.plugins
        .retain(|e| !(e.name == name && e.version == version));
    lock.plugins.push(LockEntry {
        name: name.clone(),
        version: version.clone(),
        sha256: sha.clone(),
        source: opts
            .extra
            .source_label
            .clone()
            .unwrap_or_else(|| canon_src.display().to_string()),
        linked: opts.link,
        archive_sha256: opts.extra.archive_sha256.clone(),
        verified_by: opts.extra.verified_by.clone(),
    });
    // An update or reinstall keeps the user's `plugin env` settings.
    let env = state
        .plugins
        .get(&name)
        .map(|p| p.env.clone())
        .unwrap_or_default();
    state.plugins.insert(
        name.clone(),
        PluginState {
            enabled: true,
            version: version.clone(),
            env,
        },
    );
    save_lock(paths, &lock)?;
    save_state(paths, &state)?;
    Ok(Some(InstallReport {
        name,
        version,
        dir: target,
        sha256: sha,
    }))
}

pub(crate) fn remove_version_dir(p: &Path) -> Result<()> {
    let m = fs::symlink_metadata(p)?;
    if m.file_type().is_symlink() {
        fs::remove_file(p)?; // never touches the linked source
    } else {
        fs::remove_dir_all(p)?;
    }
    Ok(())
}

pub fn set_enabled(paths: &Paths, name: &str, enabled: bool) -> Result<()> {
    let _state_lock = lock_state(paths)?;
    let mut state = load_state(paths)?;
    let st = state
        .plugins
        .get_mut(name)
        .ok_or_else(|| anyhow!("plugin '{name}' is not installed"))?;
    st.enabled = enabled;
    save_state(paths, &state)
}

/// Set (`KEY=VALUE`) and unset variables for `name`'s processes; returns the settings after the
/// change. Only names the installed manifest lists in `permissions.env` can be set.
pub fn set_env(
    paths: &Paths,
    name: &str,
    set: &[(String, String)],
    unset: &[String],
) -> Result<std::collections::BTreeMap<String, String>> {
    let _state_lock = lock_state(paths)?;
    let mut state = load_state(paths)?;
    let st = state
        .plugins
        .get_mut(name)
        .ok_or_else(|| anyhow!("plugin '{name}' is not installed"))?;
    if !set.is_empty() {
        let m = Manifest::load(&paths.version_dir(name, &st.version))?;
        for (k, _) in set {
            if !m.permissions.env.iter().any(|e| e == k) {
                bail!(
                    "{name} does not read {k}; it reads: {}",
                    if m.permissions.env.is_empty() {
                        "(nothing)".to_string()
                    } else {
                        m.permissions.env.join(", ")
                    }
                );
            }
        }
    }
    for k in unset {
        st.env.remove(k);
    }
    for (k, v) in set {
        st.env.insert(k.clone(), v.clone());
    }
    let out = st.env.clone();
    save_state(paths, &state)?;
    Ok(out)
}

/// Delete the plugin's directory and its state/lock entries. Nothing else.
pub fn remove(paths: &Paths, name: &str) -> Result<()> {
    if !valid_plugin_name(name) {
        bail!("invalid plugin name '{name}'");
    }
    let _state_lock = lock_state(paths)?;
    let mut state = load_state(paths)?;
    if state.plugins.remove(name).is_none() {
        bail!("plugin '{name}' is not installed");
    }
    let mut lock = load_lock(paths)?;
    lock.plugins.retain(|e| e.name != name);
    save_state(paths, &state)?;
    save_lock(paths, &lock)?;
    let dir = paths.plugin_dir(name);
    // The plugin is already out of the list; say so if its files could not all be deleted
    // (a locked file on Windows, a read-only folder) instead of reporting a clean removal.
    let mut first_error: Option<String> = None;
    let mut note = |what: &Path, e: std::io::Error| {
        if first_error.is_none() {
            first_error = Some(format!("{}: {e}", what.display()));
        }
    };
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            let r = match fs::symlink_metadata(&p) {
                Ok(m) if m.file_type().is_dir() => fs::remove_dir_all(&p),
                Ok(_) => fs::remove_file(&p),
                Err(_) => Ok(()),
            };
            if let Err(err) = r {
                note(&p, err);
            }
        }
        if let Err(err) = fs::remove_dir(&dir) {
            if err.kind() != std::io::ErrorKind::NotFound {
                note(&dir, err);
            }
        }
    }
    match first_error {
        None => Ok(()),
        Some(e) => bail!(
            "'{name}' is removed from the plugin list, but its files could not all be deleted ({e}); delete {} by hand",
            dir.display()
        ),
    }
}

#[cfg(test)]
mod consent_view_tests {
    use super::*;

    /// Before a registry download only the server names are known: the summary must still say that
    /// the package starts background processes and count the servers (not the summary lines).
    #[test]
    fn registry_view_with_mcp_servers_warns_about_background_processes() {
        let perms = crate::manifest::Permissions::default();
        let text = consent_text(&ConsentView {
            name: "p",
            version: "1.0.0",
            description: "",
            source: "registry:x (will be downloaded)".into(),
            skills: vec![],
            commands: vec!["rev".into()],
            mcp: vec![
                "a (command and arguments are shown once the package is downloaded)".into(),
                "b (command and arguments are shown once the package is downloaded)".into(),
            ],
            mcp_count: 2,
            providers: vec![],
            provider_count: 0,
            permissions: &perms,
            signature: None,
        });
        assert!(
            text.contains("provides:   1 command, 2 MCP servers"),
            "{text}"
        );
        assert!(
            text.contains("starts a background process on your machine"),
            "{text}"
        );
        assert!(text.contains("NOT sandboxed"), "{text}");
    }

    #[test]
    fn view_without_mcp_servers_keeps_the_prompt_text_only_wording() {
        let perms = crate::manifest::Permissions::default();
        let text = consent_text(&ConsentView {
            name: "p",
            version: "1.0.0",
            description: "",
            source: "dir".into(),
            skills: vec!["skills/a".into()],
            commands: vec![],
            mcp: vec![],
            mcp_count: 0,
            providers: vec![],
            provider_count: 0,
            permissions: &perms,
            signature: None,
        });
        assert!(!text.contains("background process"), "{text}");
        assert!(text.contains("prompt text only"), "{text}");
    }

    /// A tool-provider plugin from a registry shows both the provider warning and the signature line.
    #[test]
    fn provider_consent_keeps_the_signature_line() {
        let perms = crate::manifest::Permissions::default();
        let text = consent_text(&ConsentView {
            name: "p",
            version: "1.0.0",
            description: "",
            source: "registry:x".into(),
            skills: vec![],
            commands: vec![],
            mcp: vec![],
            mcp_count: 0,
            providers: vec!["tools: ./bin/provider".to_string()],
            provider_count: 1,
            permissions: &perms,
            signature: Some("signature: verified (key team)".into()),
        });
        assert!(text.contains("signature: verified (key team)"), "{text}");
        assert!(text.contains("starts a background process"), "{text}");
        assert!(text.contains("1 tool provider"), "{text}");
    }
}
