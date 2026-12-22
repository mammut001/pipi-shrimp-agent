//! Installing and updating from a registry entry: download, verify, extract into a temp dir,
//! cross-check the manifest against the index, then the phase-1 install pipeline (consent, state,
//! lock). Updates keep the old version until the new one is active and verified.

use anyhow::{anyhow, bail, Result};
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use crate::client::{LoadedIndex, ResolvedEntry};
use crate::extract::extract_tar_gz;
use crate::fetch::{download_verified, fetch_signature, FetchConfig};
use crate::index::{check_manifest_matches, permissions_equal, provider_diff, provider_rights_of};
use crate::install::{
    consent_text, install, remove_version_dir, Consent, ConsentView, InstallExtra, InstallOptions,
    InstallReport,
};
use crate::manifest::{Manifest, Permissions};
use crate::registry::inspect_all;
use crate::signature::{SignatureConfig, SignaturePolicy, SignatureReport};
use crate::state::{load_lock, load_state, lock_for_update, save_lock, Paths};

/// Everything the registry operations need besides the entry.
pub struct Ctx<'a> {
    pub paths: &'a Paths,
    pub cli_version: &'a str,
    pub reserved_commands: &'a [String],
    pub fetch: &'a FetchConfig,
    /// No network: only a local registry's packages can be installed.
    pub offline: bool,
    /// Signature policy and trusted keys, applied after the sha256 check of every download.
    pub signatures: &'a SignatureConfig,
}

/// `registry:<index location>`: the `source` recorded in `plugins.lock`.
pub fn source_label(entry: &ResolvedEntry) -> String {
    format!("registry:{}", entry.source.label())
}

/// What can be said about the signature before anything is downloaded (the TUI offer shows this
/// before its second question; the real check runs after the download).
pub fn entry_signature_hint(entry: &ResolvedEntry, cfg: &SignatureConfig) -> String {
    let v = &entry.version;
    let listed = v.signature.is_some() || v.signature_url.is_some();
    match (cfg.policy, listed) {
        (SignaturePolicy::Off, _) => "signature: not checked (signature checking is off)".into(),
        (SignaturePolicy::Required, false) => {
            "signature: none listed in the registry entry (signatures are required: the install is refused unless a .minisig is found next to the package)".into()
        }
        (SignaturePolicy::IfPresent, false) => {
            "signature: none listed in the registry entry (a .minisig next to the package is looked up when it is downloaded)".into()
        }
        (_, true) if cfg.store.is_empty() => {
            "signature: listed in the registry entry, but no trusted key is configured to verify it".into()
        }
        (_, true) => {
            "signature: listed in the registry entry; verified against your trusted keys when it is downloaded".into()
        }
    }
}

/// Provider lines of the pre-download consent: only the names and the advertised rights are
/// known, so say that, and say what provider plugins may do. The package is refused after the
/// download when its manifest says something else (`check_manifest_matches`).
fn entry_provider_lines(v: &crate::index::IndexVersion) -> Vec<String> {
    if v.provides.tool_providers.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for n in &v.provides.tool_providers {
        out.push(format!(
            "{n} (command and arguments are shown once the package is downloaded)"
        ));
        if let Some(r) = v.provides.provider_rights.get(n) {
            out.push(format!(
                "  {} (as advertised by the registry)",
                r.describe()
            ));
        }
    }
    out.push(
        "tool providers may start model sessions on your behalf; the exact limits are shown after download (`pipishrimp plugin info`) and the package is refused if they differ from the above"
            .to_string(),
    );
    out
}

/// Consent text built from the registry entry alone (before anything is downloaded).
pub fn entry_consent_text(entry: &ResolvedEntry, cfg: &SignatureConfig) -> String {
    let v = &entry.version;
    consent_text(&ConsentView {
        name: &entry.name,
        version: &v.version,
        description: &entry.description,
        source: format!(
            "{} (will be downloaded, sha256 verified)",
            source_label(entry)
        ),
        skills: v.provides.skills.clone(),
        commands: v.provides.commands.clone(),
        mcp: v
            .provides
            .mcp_servers
            .iter()
            .map(|n| {
                format!("{n} (command and arguments are shown once the package is downloaded)")
            })
            .collect(),
        mcp_count: v.provides.mcp_servers.len(),
        providers: entry_provider_lines(v),
        provider_count: v.provides.tool_providers.len(),
        permissions: &v.permissions,
        signature: Some(entry_signature_hint(entry, cfg)),
    })
}

struct TmpDir(PathBuf);

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
        if let Some(parent) = self.0.parent() {
            let _ = fs::remove_dir(parent); // only when empty
        }
    }
}

struct Prepared {
    _tmp: TmpDir,
    root: PathBuf,
    manifest: Manifest,
    archive_sha256: String,
    signature: SignatureReport,
}

/// Download, verify (sha256, size), extract and cross-check. Writes only to a temp dir that is
/// removed again when the result is dropped.
async fn prepare(ctx: &Ctx<'_>, entry: &ResolvedEntry) -> Result<Prepared> {
    let bytes = download_verified(&entry.source, &entry.version, ctx.fetch, ctx.offline)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    // After the sha256 check and before anything is unpacked: the signature, over the very bytes
    // that were downloaded (never re-packed ones).
    let signature = check_signature(ctx, entry, &bytes).await?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp = TmpDir(ctx.paths.tmp_dir().join(format!(
        "{}-{}-{}-{nanos}",
        entry.name,
        entry.version.version,
        std::process::id()
    )));
    let x = extract_tar_gz(&bytes, &tmp.0)?;
    let manifest = Manifest::load(&x.root)?;
    check_manifest_matches(&entry.name, &entry.version, &manifest)?;
    Ok(Prepared {
        root: x.root,
        _tmp: tmp,
        manifest,
        archive_sha256: entry.version.sha256.clone(),
        signature,
    })
}

/// Obtain the signature (inline, `signatureUrl`, or `<url>.minisig`) and apply the policy.
async fn check_signature(
    ctx: &Ctx<'_>,
    entry: &ResolvedEntry,
    bytes: &[u8],
) -> Result<SignatureReport> {
    let (name, version) = (&entry.name, &entry.version.version);
    let policy = ctx.signatures.policy;
    let sig = fetch_signature(
        &entry.source,
        &entry.version,
        ctx.fetch,
        ctx.offline,
        policy,
    )
    .await
    .map_err(|e| {
        anyhow!(
            "{name} {version}: could not obtain the package signature: {e}; nothing was installed \
                 (set `[plugins] signatures = \"off\"` to skip signature checks)"
        )
    })?;
    ctx.signatures.evaluate(sig.as_deref(), bytes).map_err(|e| {
        anyhow!("{name} {version}: signature check failed: {e}; nothing was installed")
    })
}

fn extra(
    entry: &ResolvedEntry,
    archive_sha256: &str,
    quiet: bool,
    sig: &SignatureReport,
) -> InstallExtra {
    InstallExtra {
        source_label: Some(source_label(entry)),
        archive_sha256: Some(archive_sha256.to_string()),
        signature_line: Some(sig.line()),
        verified_by: sig.verified_by().map(String::from),
        quiet,
    }
}

fn precheck(ctx: &Ctx<'_>, entry: &ResolvedEntry, force: bool) -> Result<()> {
    if let Some(st) = load_state(ctx.paths)?.plugins.get(&entry.name) {
        if !force {
            if st.version == entry.version.version {
                bail!(
                    "{} {} is already installed; use --force to reinstall it",
                    entry.name,
                    st.version
                );
            }
            bail!(
                "{} {} is already installed; use `pipishrimp plugin update {}` to move to {} (or --force to install it over)",
                entry.name,
                st.version,
                entry.name,
                entry.version.version
            );
        }
    }
    Ok(())
}

fn install_prepared(
    ctx: &Ctx<'_>,
    entry: &ResolvedEntry,
    p: &Prepared,
    consent: Consent<'_>,
    force: bool,
    out: &mut dyn Write,
) -> Result<Option<InstallReport>> {
    install(
        ctx.paths,
        &p.root,
        InstallOptions {
            link: false,
            force,
            cli_version: ctx.cli_version.to_string(),
            reserved_commands: ctx.reserved_commands.to_vec(),
            consent,
            extra: extra(entry, &p.archive_sha256, false, &p.signature),
        },
        out,
    )
}

/// `plugin install <name>[@version]` from the registry: shows the consent summary (from the
/// verified package) and asks, as for a local install.
pub async fn install_from_registry(
    ctx: &Ctx<'_>,
    entry: &ResolvedEntry,
    consent: Consent<'_>,
    force: bool,
    out: &mut dyn Write,
) -> Result<Option<InstallReport>> {
    precheck(ctx, entry, force)?;
    let p = prepare(ctx, entry).await?;
    install_prepared(ctx, entry, &p, consent, force, out)
}

/// TUI path: the user already saw [`entry_consent_text`] and said yes, so no question is asked.
/// The returned future is `Send` (no borrowed readers or writers cross an await).
pub async fn install_consented(
    ctx: &Ctx<'_>,
    entry: &ResolvedEntry,
) -> Result<(InstallReport, SignatureReport)> {
    precheck(ctx, entry, false)?;
    let p = prepare(ctx, entry).await?;
    let mut sink = Vec::new();
    let r = install_prepared(ctx, entry, &p, Consent::Yes, false, &mut sink)?
        .ok_or_else(|| anyhow!("install was not completed"))?;
    Ok((r, p.signature))
}

#[derive(Debug, Clone, PartialEq)]
pub enum UpdateStatus {
    UpToDate,
    /// `permissions_changed` compares the installed manifest with what the registry advertises.
    Available {
        entry: Box<ResolvedEntry>,
        permissions_changed: bool,
    },
    NotInRegistry,
    /// Not managed by this registry (local path, `--link`, another registry).
    Skipped(String),
    NoCompatible(String),
    Broken(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateItem {
    pub name: String,
    pub installed: String,
    pub status: UpdateStatus,
}

/// Compare installed plugins (or just `only`) against the loaded index.
pub fn plan_updates(
    paths: &Paths,
    loaded: &LoadedIndex,
    cli_version: &str,
    only: Option<&str>,
) -> Result<Vec<UpdateItem>> {
    let installed = inspect_all(paths, cli_version)?;
    if let Some(n) = only {
        if !installed.iter().any(|s| s.name == n) {
            bail!("plugin '{n}' is not installed");
        }
    }
    let want_source = format!("registry:{}", loaded.source.label());
    let mut items = Vec::new();
    for s in installed
        .iter()
        .filter(|s| only.is_none_or(|n| n == s.name))
    {
        let status = if s.linked {
            UpdateStatus::Skipped("linked for development".into())
        } else if !s.source.starts_with("registry:") {
            UpdateStatus::Skipped(format!("installed from a local path ({})", s.source))
        } else if s.source != want_source {
            UpdateStatus::Skipped(format!(
                "installed from another registry ({})",
                s.source.trim_start_matches("registry:")
            ))
        } else {
            // The registry first: a newer compatible version is the fix for a broken or
            // incompatible installed copy.
            let problem = s.problem.as_ref().map(|p| p.message.as_str());
            let reinstall = |why: &str| {
                UpdateStatus::Broken(format!(
                    "{why}; reinstall it with `pipishrimp plugin install {} --force`",
                    s.name
                ))
            };
            match loaded.index.find(&s.name) {
                None => match problem {
                    Some(why) => UpdateStatus::Broken(format!(
                        "{why}; it is not listed in the registry any more"
                    )),
                    None => UpdateStatus::NotInRegistry,
                },
                Some(p) => match p.select(None, cli_version) {
                    Err(e) => match problem {
                        Some(why) => UpdateStatus::Broken(format!(
                            "{why}; no compatible version exists in the registry: {e:#}"
                        )),
                        None => UpdateStatus::NoCompatible(format!("{e:#}")),
                    },
                    Ok(v) => {
                        let newer = match (
                            semver::Version::parse(&v.version),
                            semver::Version::parse(&s.version),
                        ) {
                            (Ok(a), Ok(b)) => a > b,
                            _ => v.version != s.version,
                        };
                        if newer {
                            let changed = s.manifest.as_ref().is_none_or(|m| {
                                let servers: std::collections::BTreeSet<&String> =
                                    m.mcp_servers.iter().map(|d| &d.name).collect();
                                !permissions_equal(&m.permissions, &v.permissions)
                                    || provider_rights_of(m) != v.provides.provider_rights
                                    || servers != v.provides.mcp_servers.iter().collect()
                            });
                            UpdateStatus::Available {
                                entry: Box::new(crate::client::resolve(
                                    loaded,
                                    &format!("{}@{}", s.name, v.version),
                                    cli_version,
                                )?),
                                permissions_changed: changed,
                            }
                        } else if let Some(why) = problem {
                            reinstall(why)
                        } else {
                            UpdateStatus::UpToDate
                        }
                    }
                },
            }
        };
        items.push(UpdateItem {
            name: s.name.clone(),
            installed: s.version.clone(),
            status,
        });
    }
    Ok(items)
}

/// Human-readable difference between two permission sets (`+` added, `-` removed).
pub fn permission_diff(old: &Permissions, new: &Permissions) -> Vec<String> {
    let mut out = Vec::new();
    let mut lists = |what: &str, a: &[String], b: &[String]| {
        for x in b.iter().filter(|x| !a.contains(x)) {
            out.push(format!("  + {what}: {x}"));
        }
        for x in a.iter().filter(|x| !b.contains(x)) {
            out.push(format!("  - {what}: {x}"));
        }
    };
    lists("read files", &old.fs_read, &new.fs_read);
    lists("write files", &old.fs_write, &new.fs_write);
    lists("network", &old.network, &new.network);
    lists("environment", &old.env, &new.env);
    if old.exec != new.exec {
        out.push(format!(
            "  {} run commands",
            if new.exec { "+" } else { "-" }
        ));
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
pub enum UpdateOutcome {
    Updated {
        from: String,
        to: String,
        permissions_changed: bool,
    },
    Declined,
    /// Permissions changed and no way to ask (non-interactive without `--yes`).
    NeedsConfirmation,
    /// The installed version was signature-verified and this one is not (or by another key). Only
    /// an interactive "yes" accepts that: `--yes` and non-interactive runs get this refusal.
    SignatureRefused(String),
}

/// Update one plugin to `entry`. The old version directory stays until the new version is
/// installed, active and verified; any failure restores state and lock and removes the new
/// directory. Identical permissions proceed after a one-line notice; changed permissions show a
/// diff and ask (`consent`), also in turbo mode.
pub async fn apply_update(
    ctx: &Ctx<'_>,
    entry: &ResolvedEntry,
    consent: Consent<'_>,
    out: &mut dyn Write,
) -> Result<UpdateOutcome> {
    let name = &entry.name;
    let state = load_state(ctx.paths)?;
    let old = state
        .plugins
        .get(name)
        .ok_or_else(|| anyhow!("plugin '{name}' is not installed"))?
        .clone();
    if old.version == entry.version.version {
        bail!("{name} {} is already installed", old.version);
    }
    let old_manifest = Manifest::load(&ctx.paths.version_dir(name, &old.version)).ok();
    let p = prepare(ctx, entry).await?;

    let old_verified = load_lock(ctx.paths).ok().and_then(|l| {
        l.find(name, &old.version)
            .and_then(|e| e.verified_by.clone())
    });
    let sig_problem = match (&old_verified, p.signature.verified_by()) {
        (Some(o), Some(n)) if o != n => Some(format!("the signing key changed ({o} -> {n})")),
        (Some(o), None) if ctx.signatures.policy != SignaturePolicy::Off => Some(format!(
            "{} was verified with key {o} but {} has no verified signature",
            old.version, entry.version.version
        )),
        _ => None,
    };
    let mut consent = consent;
    if let Some(why) = sig_problem {
        let _ = writeln!(
            out,
            "{name} {} -> {}: WARNING, {why}",
            old.version, entry.version.version
        );
        let _ = writeln!(out, "  {}", p.signature.line());
        match &mut consent {
            Consent::Prompt(r) => {
                let _ = write!(
                    out,
                    "Update {name} to {} without its previous signature guarantee? [y/N] ",
                    entry.version.version
                );
                let _ = out.flush();
                let mut line = String::new();
                r.read_line(&mut line)
                    .map_err(|e| anyhow!("cannot read answer: {e}"))?;
                if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    return Ok(UpdateOutcome::Declined);
                }
            }
            _ => return Ok(UpdateOutcome::SignatureRefused(why)),
        }
    }

    let old_perms = old_manifest.as_ref().map(|m| &m.permissions);
    // Tool providers count as permissions: a new provider, or changed rights (may start
    // sessions, permission ceiling), is asked about even when the permission lists are equal.
    let new_rights = provider_rights_of(&p.manifest);
    let old_rights = old_manifest.as_ref().map(provider_rights_of);
    // MCP servers too: each runs a command in the background, unsandboxed.
    let new_mcp = crate::index::mcp_launch_of(&p.manifest);
    let old_mcp = old_manifest.as_ref().map(crate::index::mcp_launch_of);
    let changed = old_perms.is_none_or(|o| !permissions_equal(o, &p.manifest.permissions))
        || old_rights.as_ref().is_none_or(|o| *o != new_rights)
        || old_mcp.as_ref().is_none_or(|o| *o != new_mcp);
    let from = old.version.clone();
    let to = entry.version.version.clone();
    if changed {
        let _ = writeln!(
            out,
            "{name} {from} -> {to}: the permissions this plugin declares changed:"
        );
        match old_perms {
            Some(o) => {
                for l in permission_diff(o, &p.manifest.permissions) {
                    let _ = writeln!(out, "{l}");
                }
                if let Some(or) = &old_rights {
                    for l in provider_diff(or, &new_rights) {
                        let _ = writeln!(out, "{l}");
                    }
                }
                if let Some(om) = &old_mcp {
                    for l in crate::index::mcp_diff(om, &new_mcp) {
                        let _ = writeln!(out, "{l}");
                    }
                }
            }
            None => {
                let _ = writeln!(
                    out,
                    "  (the installed manifest could not be read; showing the new permissions in full)"
                );
            }
        }
        let _ = write!(
            out,
            "{}",
            crate::install::consent_summary_signed(
                &p.manifest,
                format!("{} (downloaded, sha256 verified)", source_label(entry)),
                Some(p.signature.line())
            )
        );
        match consent {
            Consent::Yes => {}
            Consent::NonInteractive => return Ok(UpdateOutcome::NeedsConfirmation),
            Consent::Prompt(r) => {
                let _ = write!(out, "Update {name} to {to} with these permissions? [y/N] ");
                let _ = out.flush();
                let mut line = String::new();
                r.read_line(&mut line)
                    .map_err(|e| anyhow!("cannot read answer: {e}"))?;
                if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    return Ok(UpdateOutcome::Declined);
                }
            }
        }
    } else {
        let mut note = format!("updating {name} {from} -> {to} (permissions unchanged)");
        if let Some(om) = &old_manifest {
            let (a, b) = (om.provides(), p.manifest.provides());
            if a != b {
                note.push_str(&format!("; provides now: {b} (was: {a})"));
            }
        }
        let _ = writeln!(out, "{note}");
        let _ = writeln!(out, "  {}", p.signature.line());
    }

    // Snapshot only after the lock. A copy taken while the package was downloading is stale:
    // restoring it would wipe a plugin another command installed in that time. install() and
    // set_enabled() lock again on this thread; that must not wait on the lock held here.
    let (_state_lock, snap) = lock_for_update(ctx.paths)?;
    let new_dir = ctx.paths.version_dir(name, &to);
    let new_dir_existed = fs::symlink_metadata(&new_dir).is_ok();
    let rollback = |why: String| -> anyhow::Error {
        snap.restore(ctx.paths);
        if !new_dir_existed {
            let _ = remove_version_dir(&new_dir);
        }
        anyhow!("update failed, {name} {from} is still installed and active: {why}")
    };
    let mut sink = Vec::new();
    let res = install(
        ctx.paths,
        &p.root,
        InstallOptions {
            link: false,
            force: true,
            cli_version: ctx.cli_version.to_string(),
            reserved_commands: ctx.reserved_commands.to_vec(),
            consent: Consent::Yes,
            extra: extra(entry, &p.archive_sha256, true, &p.signature),
        },
        &mut sink,
    );
    if let Err(e) = res {
        return Err(rollback(format!("{e:#}")));
    }
    // Verify the activated version through the same checks every start performs.
    let ok = inspect_all(ctx.paths, ctx.cli_version).ok().and_then(|l| {
        l.into_iter().find(|s| &s.name == name).map(|s| {
            if s.version != to {
                Some(format!("active version is {} instead of {to}", s.version))
            } else {
                s.problem.map(|p| p.message)
            }
        })
    });
    match ok {
        Some(None) => {}
        Some(Some(why)) => return Err(rollback(format!("verification failed: {why}"))),
        None => {
            return Err(rollback(
                "verification failed: plugin not found after install".into(),
            ))
        }
    }
    // Keep the enabled flag the user had.
    if !old.enabled {
        let _ = crate::install::set_enabled(ctx.paths, name, false);
    }
    // The new version is verified and active: drop the old one.
    let _ = remove_version_dir(&ctx.paths.version_dir(name, &from));
    if let Ok(mut lock) = load_lock(ctx.paths) {
        lock.plugins
            .retain(|e| !(e.name == *name && e.version != to));
        let _ = save_lock(ctx.paths, &lock);
    }
    Ok(UpdateOutcome::Updated {
        from,
        to,
        permissions_changed: changed,
    })
}
