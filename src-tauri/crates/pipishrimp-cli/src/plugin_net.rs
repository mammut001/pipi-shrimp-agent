//! Registry-backed plugin commands: `search`, `info`, `install <name>`, `update`, `refresh`,
//! `pack`, plus the installer the TUI uses for accepted offers.
//!
//! Nothing here runs at startup or in the background: every function is reached from an explicit
//! command or an accepted offer. Exit codes as in phase 1: 0 ok, 1 failed or declined, 2 usage
//! (including refusing to ask on a non-interactive stdin).

use std::future::Future;
use std::io::{BufRead, Write};
use std::path::Path;
use std::pin::Pin;

use pipishrimp_plugins::client::{
    load_index, resolve, split_spec, IndexOrigin, LoadOpts, LoadedIndex, ResolvedEntry,
};
use pipishrimp_plugins::fetch::{
    offline_from_env, FetchConfig, RegistrySource, DEFAULT_REGISTRY, ENV_INDEX,
};
use pipishrimp_plugins::manifest::valid_plugin_name;
use pipishrimp_plugins::pack::{
    attach_signature, merge_into_index, pack, read_signature_file, utc_date,
};
use pipishrimp_plugins::registry_install::{
    apply_update, entry_consent_text, install_consented, install_from_registry, plan_updates, Ctx,
    UpdateOutcome, UpdateStatus,
};
use pipishrimp_plugins::{
    inspect_all, verify_file, Consent, Paths, SignatureConfig, SignatureError,
};

use crate::plugin_cmds::{reserved_commands, CLI_VERSION};

/// How this process reaches the registry.
#[derive(Debug, Clone)]
pub struct Net {
    pub offline: bool,
    pub fetch: FetchConfig,
    pub source: RegistrySource,
    /// Signature policy and trusted keys (built once from config.toml and the environment).
    pub signatures: SignatureConfig,
}

impl Net {
    /// `PIPISHRIMP_PLUGIN_INDEX`, else `[plugins] registry` in config.toml, else the default.
    /// Signature settings come from `[plugins] signatures` / `trusted_keys` and
    /// `PIPISHRIMP_PLUGIN_SIGNATURES`; an unreadable config or an invalid value is an error.
    pub fn from_process() -> Result<Net, String> {
        let cfg = crate::onboarding::config::load()
            .map_err(|e| format!("cannot read config.toml: {e}"))?;
        let settings = cfg.and_then(|c| c.plugins);
        let signatures = crate::plugin_trust::resolve(
            settings.as_ref(),
            std::env::var(crate::plugin_trust::ENV_SIGNATURES)
                .ok()
                .as_deref(),
        )?;
        let raw = std::env::var(ENV_INDEX)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                settings
                    .as_ref()
                    .and_then(|p| p.registry.clone())
                    .filter(|r| !r.trim().is_empty())
            })
            .unwrap_or_else(|| DEFAULT_REGISTRY.to_string());
        let source = RegistrySource::parse(&raw).map_err(|e| {
            format!("{e} (check {ENV_INDEX} or `[plugins] registry` in config.toml)")
        })?;
        Ok(Net {
            offline: offline_from_env(),
            fetch: FetchConfig::from_env(CLI_VERSION),
            source,
            signatures,
        })
    }

    pub fn ctx<'a>(&'a self, paths: &'a Paths, reserved: &'a [String]) -> Ctx<'a> {
        Ctx {
            paths,
            cli_version: CLI_VERSION,
            reserved_commands: reserved,
            fetch: &self.fetch,
            offline: self.offline,
            signatures: &self.signatures,
        }
    }

    pub async fn load(&self, paths: &Paths, force_refresh: bool) -> Result<LoadedIndex, String> {
        load_index(
            paths,
            &self.source,
            &self.fetch,
            &LoadOpts {
                offline: self.offline,
                force_refresh,
                ..Default::default()
            },
        )
        .await
        .map_err(|e| e.describe(&self.source))
    }
}

fn net_or_err(err: &mut dyn Write) -> Option<Net> {
    match Net::from_process() {
        Ok(n) => Some(n),
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            None
        }
    }
}

async fn load_or_err(
    net: &Net,
    paths: &Paths,
    force: bool,
    err: &mut dyn Write,
) -> Option<LoadedIndex> {
    match net.load(paths, force).await {
        Ok(l) => {
            if let Some(n) = l.notice() {
                let _ = writeln!(err, "note: {n}");
            }
            Some(l)
        }
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            None
        }
    }
}

fn table(out: &mut dyn Write, head: &[&str], rows: &[Vec<String>]) {
    let mut w: Vec<usize> = head.iter().map(|h| h.len()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        let mut s = String::new();
        for (i, c) in cells.iter().enumerate() {
            if i + 1 == cells.len() {
                s.push_str(c);
            } else {
                s.push_str(&format!("{:<w$}  ", c, w = w[i]));
            }
        }
        s
    };
    let _ = writeln!(out, "{}", line(head.to_vec()));
    for r in rows {
        let _ = writeln!(out, "{}", line(r.iter().map(String::as_str).collect()));
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!(
            "{}...",
            s.chars().take(n.saturating_sub(3)).collect::<String>()
        )
    }
}

fn installed_versions(paths: &Paths) -> std::collections::BTreeMap<String, String> {
    inspect_all(paths, CLI_VERSION)
        .unwrap_or_default()
        .into_iter()
        .map(|s| (s.name, s.version))
        .collect()
}

/// `plugin search [term]`
pub async fn search_cmd(
    paths: &Paths,
    term: Option<&str>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let Some(net) = net_or_err(err) else { return 1 };
    let Some(l) = load_or_err(&net, paths, false, err).await else {
        return 1;
    };
    let installed = installed_versions(paths);
    let t = term.map(|t| t.to_lowercase());
    let mut rows = Vec::new();
    for p in &l.index.plugins {
        if let Some(t) = &t {
            let hay = format!(
                "{} {} {}",
                p.name,
                p.description,
                p.suggest.keywords.join(" ")
            )
            .to_lowercase();
            if !hay.contains(t) {
                continue;
            }
        }
        let latest = match p.compatible_versions(CLI_VERSION).first() {
            Some(v) => v.version.clone(),
            None => "- (incompatible)".to_string(),
        };
        rows.push(vec![
            p.name.clone(),
            latest,
            installed
                .get(&p.name)
                .cloned()
                .unwrap_or_else(|| "-".into()),
            truncate(&p.description, 60),
        ]);
    }
    if rows.is_empty() {
        let _ = writeln!(
            out,
            "{}",
            match term {
                Some(t) => format!("no plugins match '{t}' in {}", l.source.label()),
                None => format!("the registry {} lists no plugins", l.source.label()),
            }
        );
        return 0;
    }
    table(out, &["NAME", "LATEST", "INSTALLED", "DESCRIPTION"], &rows);
    let _ = writeln!(
        out,
        "{} plugin(s) in {}; install with `pipishrimp plugin install <name>`",
        rows.len(),
        l.source.label()
    );
    0
}

/// Registry part of `plugin info`. Returns false when the plugin is not in the registry.
pub async fn info_registry_cmd(
    paths: &Paths,
    name: &str,
    installed: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let Some(net) = net_or_err(err) else {
        return 1;
    };
    let l = match net.load(paths, false).await {
        Ok(l) => l,
        Err(e) => {
            // An installed plugin can always be described from disk; say why the registry part is missing.
            let _ = writeln!(err, "{}: {e}", if installed { "note" } else { "error" });
            return if installed { 0 } else { 1 };
        }
    };
    if let Some(n) = l.notice() {
        let _ = writeln!(err, "note: {n}");
    }
    let Some(p) = l.index.find(name) else {
        if installed {
            let _ = writeln!(out, "  registry: not listed in {}", l.source.label());
            return 0;
        }
        let _ = writeln!(
            err,
            "error: plugin '{name}' is neither installed nor in the registry ({}); try `pipishrimp plugin search`",
            l.source.label()
        );
        return 1;
    };
    let _ = writeln!(
        out,
        "{}{} (registry {})",
        if installed { "" } else { name },
        if installed { "  registry:" } else { "" },
        l.source.label()
    );
    if !p.description.is_empty() {
        let _ = writeln!(out, "  about:    {}", p.description);
    }
    if let Some(x) = &p.license {
        let _ = writeln!(out, "  license:  {x}");
    }
    if let Some(x) = &p.homepage {
        let _ = writeln!(out, "  homepage: {x}");
    }
    let compat = p.compatible_versions(CLI_VERSION);
    let mut vs: Vec<_> = p.versions.iter().collect();
    vs.sort_by_key(|v| std::cmp::Reverse(semver::Version::parse(&v.version).ok()));
    let _ = writeln!(out, "  versions:");
    for v in &vs {
        let c = match v.check_compat(CLI_VERSION) {
            Ok(()) => "compatible".to_string(),
            Err(e) => format!("not compatible: {e:#}"),
        };
        let _ = writeln!(
            out,
            "    {}  ({} bytes; needs pipishrimp {} protocol {}; {c}; signature: {})",
            v.version,
            v.size,
            v.compat.pipishrimp.as_deref().unwrap_or("any"),
            v.compat
                .protocol
                .map(|p| p.to_string())
                .unwrap_or_else(|| "any".into()),
            match (&v.signature, &v.signature_url) {
                (Some(_), _) => "listed (inline)",
                (None, Some(_)) => "listed (signatureUrl)",
                (None, None) => "none listed (<url>.minisig is looked up at install)",
            }
        );
    }
    match compat.first().copied().or(p.newest()) {
        Some(v) => {
            let _ = writeln!(
                out,
                "  latest{}: {}",
                if compat.is_empty() {
                    " (not compatible)"
                } else {
                    ""
                },
                v.version
            );
            let _ = writeln!(
                out,
                "  provides: {} skill(s), {} command(s)",
                v.provides.skills.len(),
                v.provides.commands.len()
            );
            for s in &v.provides.skills {
                let _ = writeln!(out, "    skill:   {s}");
            }
            for c in &v.provides.commands {
                let _ = writeln!(out, "    command: /{c}");
            }
            for m in &v.provides.mcp_servers {
                let _ = writeln!(out, "    mcp server: {m} (starts a background process)");
            }
            for n in &v.provides.tool_providers {
                let rights = v
                    .provides
                    .provider_rights
                    .get(n)
                    .map(|r| r.describe())
                    .unwrap_or_default();
                let _ = writeln!(
                    out,
                    "    tool provider: {n} (starts a background process; {rights})"
                );
            }
            let _ = writeln!(
                out,
                "  declared permissions (not enforced in this version):"
            );
            let _ = writeln!(
                out,
                "    {}",
                pipishrimp_plugins::index::permissions_line(&v.permissions)
            );
        }
        None => {
            let _ = writeln!(out, "  no installable versions");
        }
    }
    let _ = writeln!(
        out,
        "  signature policy: {} ({} trusted key(s)); checked when a version is downloaded",
        crate::plugin_trust::policy_label(net.signatures.policy),
        net.signatures.store.keys().len()
    );
    let _ = writeln!(out, "  installed: {}", if installed { "yes" } else { "no" });
    0
}

pub fn is_registry_spec(spec: &str) -> bool {
    let (n, _) = split_spec(spec);
    valid_plugin_name(n)
}

/// `plugin install <name>[@version]`
pub async fn install_registry_cmd(
    paths: &Paths,
    spec: &str,
    (force, yes): (bool, bool),
    stdin_is_terminal: bool,
    stdin: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let Some(net) = net_or_err(err) else { return 1 };
    let Some(l) = load_or_err(&net, paths, false, err).await else {
        return 1;
    };
    let entry = match resolve(&l, spec, CLI_VERSION) {
        Ok(e) => e,
        Err(e) => {
            let _ = writeln!(err, "error: {e:#}");
            return 1;
        }
    };
    let consent = if yes {
        Consent::Yes
    } else if stdin_is_terminal {
        Consent::Prompt(stdin)
    } else {
        Consent::NonInteractive
    };
    let refused = matches!(consent, Consent::NonInteractive);
    let reserved = reserved_commands();
    match install_from_registry(&net.ctx(paths, &reserved), &entry, consent, force, out).await {
        Ok(Some(r)) => {
            let _ = writeln!(
                out,
                "installed {} {} -> {}",
                r.name,
                r.version,
                r.dir.display()
            );
            let _ = writeln!(out, "sha256 {}", r.sha256);
            let _ = writeln!(
                out,
                "enabled; the desktop app picks it up with your next message (restart a running TUI)"
            );
            0
        }
        Ok(None) => {
            let _ = writeln!(out, "cancelled; nothing was installed");
            1
        }
        Err(e) => {
            let _ = writeln!(err, "error: {e:#}");
            if refused
                && e.to_string()
                    .starts_with("refusing to install without confirmation")
            {
                2
            } else {
                1
            }
        }
    }
}

/// `plugin refresh`
pub async fn refresh_cmd(paths: &Paths, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let Some(net) = net_or_err(err) else { return 1 };
    if net.offline && net.source.is_remote() {
        let _ = writeln!(err, "error: offline: refusing to refresh the registry index (unset PIPISHRIMP_OFFLINE / --offline)");
        return 1;
    }
    let Some(l) = load_or_err(&net, paths, true, err).await else {
        return 1;
    };
    let how = match l.origin {
        IndexOrigin::Local => "local registry, read directly (not cached)",
        _ => "cached",
    };
    let _ = writeln!(
        out,
        "registry {}: {} plugin(s), updated {} ({how})",
        l.source.label(),
        l.index.plugins.len(),
        l.index.updated.as_deref().unwrap_or("unknown")
    );
    0
}

/// `plugin update [name] [--check] [--yes]`
pub async fn update_cmd(
    paths: &Paths,
    name: Option<&str>,
    (check, yes): (bool, bool),
    stdin_is_terminal: bool,
    stdin: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let Some(net) = net_or_err(err) else { return 1 };
    let Some(l) = load_or_err(&net, paths, false, err).await else {
        return 1;
    };
    let items = match plan_updates(paths, &l, CLI_VERSION, name) {
        Ok(i) => i,
        Err(e) => {
            let _ = writeln!(err, "error: {e:#}");
            return 1;
        }
    };
    if items.is_empty() {
        let _ = writeln!(out, "no plugins installed");
        return 0;
    }
    let mut code = 0;
    let mut pending = Vec::new();
    for it in &items {
        match &it.status {
            UpdateStatus::UpToDate => {
                let _ = writeln!(out, "{} {}: up to date", it.name, it.installed);
            }
            UpdateStatus::Available {
                entry,
                permissions_changed,
            } => {
                let _ = writeln!(
                    out,
                    "{} {} -> {}: update available ({})",
                    it.name,
                    it.installed,
                    entry.version.version,
                    if *permissions_changed {
                        "permissions CHANGED, will ask"
                    } else {
                        "permissions unchanged"
                    }
                );
                pending.push((**entry).clone());
            }
            UpdateStatus::NotInRegistry => {
                let _ = writeln!(
                    out,
                    "{} {}: not listed in the registry",
                    it.name, it.installed
                );
            }
            UpdateStatus::Skipped(why) => {
                let _ = writeln!(out, "{} {}: skipped, {why}", it.name, it.installed);
            }
            UpdateStatus::NoCompatible(why) => {
                let _ = writeln!(
                    out,
                    "{} {}: no compatible update ({why})",
                    it.name, it.installed
                );
            }
            UpdateStatus::Broken(why) => {
                let _ = writeln!(
                    out,
                    "{} {}: installed copy has a problem ({why}); reinstall it instead",
                    it.name, it.installed
                );
            }
        }
    }
    if check || pending.is_empty() {
        if check && !pending.is_empty() {
            let _ = writeln!(out, "run `pipishrimp plugin update` to apply");
        }
        return 0;
    }
    let reserved = reserved_commands();
    for entry in pending {
        let consent = if yes {
            Consent::Yes
        } else if stdin_is_terminal {
            Consent::Prompt(&mut *stdin)
        } else {
            Consent::NonInteractive
        };
        match apply_update(&net.ctx(paths, &reserved), &entry, consent, out).await {
            Ok(UpdateOutcome::Updated { from, to, .. }) => {
                let _ = writeln!(
                    out,
                    "updated {} {from} -> {to}; the desktop app picks it up with your next message (restart a running TUI)",
                    entry.name
                );
            }
            Ok(UpdateOutcome::Declined) => {
                let _ = writeln!(
                    out,
                    "{}: update declined; {} stays installed",
                    entry.name, entry.name
                );
                code = code.max(1);
            }
            Ok(UpdateOutcome::SignatureRefused(why)) => {
                let _ = writeln!(
                    err,
                    "error: refusing to update {}: {why}. Run `pipishrimp plugin update {}` in a terminal to confirm, or remove and reinstall it",
                    entry.name, entry.name
                );
                code = 2;
            }
            Ok(UpdateOutcome::NeedsConfirmation) => {
                let _ = writeln!(
                    err,
                    "error: refusing to update {} without confirmation: its permissions changed and stdin is not a terminal; review the diff above and pass --yes",
                    entry.name
                );
                code = 2;
            }
            Err(e) => {
                let _ = writeln!(err, "error: {}: {e:#}", entry.name);
                code = code.max(1);
            }
        }
    }
    code
}

/// `plugin pack <dir> [--out <dir>] [--base-url <url>] [--index <file>] [--signature <file>]`
pub fn pack_cmd(
    dir: &Path,
    out_dir: &Path,
    base_url: Option<&str>,
    index: Option<&Path>,
    signature: Option<&Path>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut p = match pack(dir, out_dir, base_url, &reserved_commands()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "error: {e:#}");
            return 1;
        }
    };
    let mut sig_note = None;
    if let Some(sigfile) = signature {
        let text = match read_signature_file(sigfile) {
            Ok(t) => t,
            Err(e) => {
                let _ = writeln!(err, "error: {e:#}");
                return 1;
            }
        };
        // Check it against the archive when a trusted key for it is configured; a signature that
        // belongs to other bytes (an old one after the plugin changed) is never embedded.
        sig_note = Some(match crate::plugin_trust::from_process() {
            Ok(cfg) => match verify_file(&p.file, &text, &cfg.store) {
                Ok(v) => format!("signature verified with trusted key '{}'", v.key_id),
                Err(SignatureError::BadSignature) => {
                    let _ = writeln!(
                        err,
                        "error: {} does not match {} (the archive changed after it was signed?); sign the new archive with `minisign -S -m {}`",
                        sigfile.display(),
                        p.file.display(),
                        p.file.display()
                    );
                    return 1;
                }
                Err(SignatureError::NoTrustedKeys | SignatureError::NoMatchingKey) => {
                    "signature is well-formed but was not checked against the archive: none of your trusted keys made it (`pipishrimp plugin trust add` your public key to check it here)".to_string()
                }
                Err(e) => {
                    let _ = writeln!(err, "error: {e}");
                    return 1;
                }
            },
            Err(e) => format!("signature is well-formed but was not checked: {e}"),
        });
        attach_signature(&mut p.entry, &text);
    }
    let v = &p.entry.versions[0];
    let _ = writeln!(
        out,
        "packed {} {} -> {} ({} bytes)",
        p.entry.name,
        v.version,
        p.file.display(),
        p.size
    );
    let _ = writeln!(out, "sha256 {}", p.sha256);
    match &sig_note {
        Some(n) => {
            let _ = writeln!(out, "{n}; embedded in the entry as `signature`");
        }
        None => {
            let _ = writeln!(
                out,
                "unsigned. To sign: minisign -S -m {}  then pack again with --signature {}.minisig",
                p.file.display(),
                p.file.display()
            );
        }
    }
    let _ = writeln!(
        out,
        "registry entry (merge into the index `plugins` array):"
    );
    match serde_json::to_string_pretty(&p.entry) {
        Ok(j) => {
            let _ = writeln!(out, "{j}");
        }
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            return 1;
        }
    }
    if let Some(ix) = index {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        match merge_into_index(ix, &p.entry, &utc_date(now)) {
            Ok(i) => {
                let _ = writeln!(
                    out,
                    "updated {} ({} plugin(s))",
                    ix.display(),
                    i.plugins.len()
                );
            }
            Err(e) => {
                let _ = writeln!(err, "error: {e:#}");
                return 1;
            }
        }
    }
    0
}

// ------------------------------------------------------------------ TUI installer

pub type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// What the TUI shows before the second confirmation.
#[derive(Debug, Clone, PartialEq)]
pub struct OfferPlan {
    pub plugin: String,
    pub version: String,
    /// The consent summary (multi-line).
    pub summary: String,
    /// Registry entry to install (absent in tests with a fake installer).
    pub entry: Option<Box<ResolvedEntry>>,
}

/// Network side of an accepted offer. A trait so the TUI state machine is testable without a
/// network.
pub trait PluginInstaller: Send + Sync {
    /// Fetch the index entry for `plugin` (network; only called after the first `y`).
    fn prepare(&self, plugin: &str) -> BoxFut<Result<OfferPlan, String>>;
    /// Download, verify and install (only called after the second `y`). `Ok` is a notice line.
    fn install(&self, plan: OfferPlan) -> BoxFut<Result<String, String>>;
}

pub struct RegistryInstaller {
    pub paths: Paths,
    pub net: Net,
}

impl RegistryInstaller {
    pub fn from_process() -> Option<Self> {
        let paths = Paths::from_env()?;
        Some(RegistryInstaller {
            paths,
            net: Net::from_process().ok()?,
        })
    }
}

/// Why a plugin may not be installed from the TUI offer: it starts MCP servers, whose command
/// lines the offer cannot show before the answer (a tool provider's rights, by contrast, are
/// stated exactly by the index and shown).
pub fn needs_terminal(provides: &pipishrimp_plugins::index::Provides) -> Option<String> {
    let n = provides.mcp_servers.len();
    (n > 0).then(|| {
        format!(
            "this plugin starts {n} MCP server(s) on your machine; their commands are shown only when you install it from a terminal: pipishrimp plugin install <name>"
        )
    })
}

impl PluginInstaller for RegistryInstaller {
    fn prepare(&self, plugin: &str) -> BoxFut<Result<OfferPlan, String>> {
        let (paths, net, plugin) = (self.paths.clone(), self.net.clone(), plugin.to_string());
        Box::pin(async move {
            let l = net.load(&paths, false).await?;
            let entry = resolve(&l, &plugin, CLI_VERSION).map_err(|e| format!("{e:#}"))?;
            // The summary here comes from the index: the commands of background programs are
            // only known once the package is downloaded. Those are installed from a terminal,
            // where the real summary is shown before the question.
            if let Some(why) = needs_terminal(&entry.version.provides) {
                return Err(why);
            }
            Ok(OfferPlan {
                plugin: entry.name.clone(),
                version: entry.version.version.clone(),
                summary: entry_consent_text(&entry, &net.signatures),
                entry: Some(Box::new(entry)),
            })
        })
    }

    fn install(&self, plan: OfferPlan) -> BoxFut<Result<String, String>> {
        let (paths, net) = (self.paths.clone(), self.net.clone());
        Box::pin(async move {
            let entry = plan.entry.ok_or("nothing to install")?;
            let reserved = reserved_commands();
            let (r, sig) = install_consented(&net.ctx(&paths, &reserved), &entry)
                .await
                .map_err(|e| format!("{e:#}"))?;
            Ok(format!(
                "installed {} {} ({})",
                r.name,
                r.version,
                sig.line()
            ))
        })
    }
}

#[cfg(test)]
mod offer_tests {
    use super::*;

    #[test]
    fn plugins_with_background_programs_are_installed_from_a_terminal() {
        let none = pipishrimp_plugins::index::Provides::default();
        assert!(needs_terminal(&none).is_none());
        let mcp = pipishrimp_plugins::index::Provides {
            mcp_servers: vec!["x".into()],
            ..Default::default()
        };
        assert!(needs_terminal(&mcp)
            .unwrap()
            .contains("pipishrimp plugin install"));
        // a tool provider's rights are in the index and shown by the offer, so it may be offered
        let prov = pipishrimp_plugins::index::Provides {
            tool_providers: vec!["p".into()],
            ..Default::default()
        };
        assert!(needs_terminal(&prov).is_none());
    }
}
