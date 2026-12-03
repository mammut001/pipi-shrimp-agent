//! Install / enable / disable / remove. No install scripts, ever: installing
//! copies files and records state; nothing from the package runs.

use anyhow::{anyhow, bail, Result};
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use crate::manifest::{valid_plugin_name, Manifest};
use crate::package::{copy_tree, scan, sha256_tree};
use crate::state::{load_lock, load_state, save_lock, save_state, LockEntry, Paths, PluginState};

/// How the install question is answered. Always asked, also in turbo mode.
pub enum Consent<'a> {
    /// `--yes`: the summary is still printed.
    Yes,
    /// Interactive: read one line from the reader.
    Prompt(&'a mut dyn BufRead),
    /// stdin is not a terminal and no `--yes`: refuse.
    NonInteractive,
}

pub struct InstallOptions<'a> {
    /// Symlink instead of copying (development only).
    pub link: bool,
    /// Overwrite an installed copy of the same version.
    pub force: bool,
    pub cli_version: String,
    pub reserved_commands: Vec<String>,
    pub consent: Consent<'a>,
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

/// The text shown before every install.
pub fn consent_summary(m: &Manifest, source: &Path, link: bool) -> String {
    let list = |v: &[String]| {
        if v.is_empty() {
            "none".to_string()
        } else {
            v.join(", ")
        }
    };
    let skills: Vec<String> = m.skills.iter().map(|s| s.path.clone()).collect();
    let cmds: Vec<String> = m.commands.iter().map(|c| format!("/{}", c.name)).collect();
    let p = &m.permissions;
    let mut s = format!(
        "Install plugin \"{}\" {}\n",
        m.plugin.name, m.plugin.version
    );
    if !m.plugin.description.is_empty() {
        s.push_str(&format!("  {}\n", m.plugin.description));
    }
    s.push_str(&format!(
        "  source:     {} ({})\n",
        source.display(),
        if link {
            "linked, development only"
        } else {
            "copied"
        }
    ));
    s.push_str(&format!("  provides:   {}\n", m.provides()));
    if !skills.is_empty() {
        s.push_str(&format!("    skills:   {}\n", skills.join(", ")));
    }
    if !cmds.is_empty() {
        s.push_str(&format!("    commands: {}\n", cmds.join(", ")));
    }
    s.push_str(&crate::mcp::consent_block(&m.mcp_servers));
    s.push_str("  declared permissions (shown, not enforced in this version):\n");
    s.push_str(&format!("    read files:  {}\n", list(&p.fs_read)));
    s.push_str(&format!("    write files: {}\n", list(&p.fs_write)));
    s.push_str(&format!("    network:     {}\n", list(&p.network)));
    s.push_str(&format!(
        "    run commands: {}\n",
        if p.exec { "yes" } else { "no" }
    ));
    s.push_str(&format!("    environment: {}\n", list(&p.env)));
    if m.mcp_servers.is_empty() {
        s.push_str(
            "  Skills and commands are prompt text only: nothing in the package is executed,\n\
             \x20 and no install script runs. Plugin text is added to the model's instructions, so install\n\
             \x20 only plugins you trust. Plugins run with your user permissions; permissions above are not sandboxed.\n",
        );
    } else {
        s.push_str(
            "  No install script runs; the MCP servers above start only when a session first needs them.\n\
             \x20 They run with your user permissions and are NOT sandboxed: the permissions above are\n\
             \x20 declarations, not limits. Tool calls still go through the permission prompt. Plugin text is\n\
             \x20 added to the model's instructions, so install only plugins you trust.\n",
        );
    }
    s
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
    let sha = sha256_tree(&canon_src)?;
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

    let _ = write!(out, "{}", consent_summary(&manifest, &canon_src, opts.link));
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

    let plugin_dir = paths.plugin_dir(&name);
    fs::create_dir_all(&plugin_dir)?;
    if exists {
        remove_version_dir(&target)?;
    }
    if opts.link {
        #[cfg(unix)]
        std::os::unix::fs::symlink(&canon_src, &target)?;
    } else {
        let tmp = plugin_dir.join(format!(".install-{version}-{}", std::process::id()));
        if tmp.exists() {
            fs::remove_dir_all(&tmp)?;
        }
        let res = copy_tree(&canon_src, &tmp).and_then(|_| {
            let copied = sha256_tree(&tmp)?;
            if copied != sha {
                bail!("package changed while it was being copied; try again");
            }
            fs::rename(&tmp, &target).map_err(Into::into)
        });
        if let Err(e) = res {
            let _ = fs::remove_dir_all(&tmp);
            return Err(e);
        }
    }

    let mut lock = load_lock(paths).unwrap_or_default();
    lock.plugins
        .retain(|e| !(e.name == name && e.version == version));
    lock.plugins.push(LockEntry {
        name: name.clone(),
        version: version.clone(),
        sha256: sha.clone(),
        source: canon_src.display().to_string(),
        linked: opts.link,
    });
    let mut state = load_state(paths)?;
    state.plugins.insert(
        name.clone(),
        PluginState {
            enabled: true,
            version: version.clone(),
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

fn remove_version_dir(p: &Path) -> Result<()> {
    let m = fs::symlink_metadata(p)?;
    if m.file_type().is_symlink() {
        fs::remove_file(p)?; // never touches the linked source
    } else {
        fs::remove_dir_all(p)?;
    }
    Ok(())
}

pub fn set_enabled(paths: &Paths, name: &str, enabled: bool) -> Result<()> {
    let mut state = load_state(paths)?;
    let st = state
        .plugins
        .get_mut(name)
        .ok_or_else(|| anyhow!("plugin '{name}' is not installed"))?;
    st.enabled = enabled;
    save_state(paths, &state)
}

/// Delete the plugin's directory and its state/lock entries. Nothing else.
pub fn remove(paths: &Paths, name: &str) -> Result<()> {
    if !valid_plugin_name(name) {
        bail!("invalid plugin name '{name}'");
    }
    let mut state = load_state(paths)?;
    if state.plugins.remove(name).is_none() {
        bail!("plugin '{name}' is not installed");
    }
    let mut lock = load_lock(paths).unwrap_or_default();
    lock.plugins.retain(|e| e.name != name);
    save_state(paths, &state)?;
    save_lock(paths, &lock)?;
    let dir = paths.plugin_dir(name);
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            let _ = match fs::symlink_metadata(&p) {
                Ok(m) if m.file_type().is_dir() => fs::remove_dir_all(&p),
                Ok(_) => fs::remove_file(&p),
                Err(_) => Ok(()),
            };
        }
        let _ = fs::remove_dir(&dir);
    }
    Ok(())
}
